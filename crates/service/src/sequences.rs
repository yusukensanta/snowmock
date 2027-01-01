//! Sequences in statements: which names are sequences, and where their
//! values come from.
//!
//! `snowmock-sql` finds every `<name>.NEXTVAL` of a statement but can't know
//! whether `<name>` is a sequence or a table with a column `NEXTVAL`. Here
//! the name is resolved against the session, like a table's, and looked up
//! in the catalog. A sequence's reference becomes a call of the engine's
//! function for it; any other stays a column reference. The engine takes the
//! values from [`CatalogSequences`], which moves the sequence in the catalog.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use snowmock_catalog::sequence::{self, Before};
use snowmock_catalog::{ColumnDef, MetadataStore, ObjectKey, Table};
use snowmock_core::stack::{ORDINARY, on_stack};
use snowmock_core::{SfError, SfResult, SfType, Timestamp};
use snowmock_exec::variant::json::{self, Duplicates, Json};
use snowmock_exec::{Handed, Sequences, TableInput, Taken};
use snowmock_sql::{
    EngineExpr, ObjName, Relation, SequenceName, SqlQuery, default_reference,
    default_session_calls, default_with_results, default_with_session, engine_expr,
    engine_expr_with_sequences, expr_sequences, is_large, is_untyped_null, nextval_call,
    stack_size, string_constant,
};

use crate::catalog_exec::CatalogExec;
use crate::streams::On;
use crate::temporary::Sessions;

fn key(name: &SequenceName) -> ObjectKey {
    let [database, schema, name] = name.clone();
    ObjectKey {
        kind: sequence::KIND.to_string(),
        database: Some(database),
        schema: Some(schema),
        name,
        signature: String::new(),
    }
}

/// The catalog as the engine's source of sequence values.
#[derive(Debug)]
pub(crate) struct CatalogSequences {
    pub catalog: Arc<dyn MetadataStore>,
    pub temporary: Arc<Sessions>,
    pub turns: Turns,
}

/// The number of the latest take from each name, in memory only: it tells a
/// sequence that others took from, one that was replaced too, from one that
/// stands where a statement left it.
#[derive(Debug, Default)]
pub(crate) struct Turns(Mutex<(u64, BTreeMap<Vec<String>, u64>)>);

/// `002262`: a DEFAULT of a type that the column doesn't take.
fn default_type_error(column: &str) -> SfError {
    SfError::new(
        "002262",
        "22000",
        format!(
            "SQL compilation error:\nDefault value data type does not match data type for column {column}"
        ),
    )
}

/// Which of the three timestamp types `ty` is, and its scale.
fn timestamp(ty: SfType) -> Option<(u8, u8)> {
    match ty {
        SfType::TimestampNtz { scale } => Some((0, scale)),
        SfType::TimestampLtz { scale } => Some((1, scale)),
        SfType::TimestampTz { scale } => Some((2, scale)),
        _ => None,
    }
}

/// Whether a column of type `column` refuses a DEFAULT of type `default`, also
/// of a `NULL` of that type (recorded 2026-12-27).
fn refuses_type(column: SfType, default: SfType) -> bool {
    let number = matches!(default, SfType::Number { .. } | SfType::Float);
    match column {
        SfType::Variant | SfType::Boolean => number,
        SfType::Number { .. } | SfType::Float => matches!(default, SfType::Varchar { .. }),
        // A `UUID` too (recorded 2026-12-31).
        SfType::Varchar { .. } => number || temporal(default) || default == SfType::Uuid,
        _ => temporal(column) && !takes_type(column, default),
    }
}

/// Whether `column` is of a date, a time or a timestamp type.
fn temporal(column: SfType) -> bool {
    matches!(column, SfType::Date | SfType::Time { .. }) || timestamp(column).is_some()
}

/// Whether a [`temporal`] column of the type `column` takes a DEFAULT of the
/// type `default` (recorded 2026-12-27, #918 and #971). A string is taken by
/// none; an untyped `NULL` is described as one of length 0. A date is taken by
/// all. A time is taken by a date, by a time that is no coarser and by a
/// timestamp of its scale. A timestamp is taken by a timestamp only: of the
/// column's own type one that is no finer, a `TIMESTAMP_TZ` in a column without
/// a zone at any scale, and another timestamp type at the column's scale only.
fn takes_type(column: SfType, default: SfType) -> bool {
    match (default, column) {
        (SfType::Varchar { length }, _) => length == 0,
        (SfType::Time { scale }, SfType::Time { scale: of_column }) => scale <= of_column,
        (SfType::Time { scale }, _) => timestamp(column).is_none_or(|(_, of)| scale == of),
        _ => {
            let Some((default, of_default)) = timestamp(default) else {
                return true;
            };
            let Some((column, scale)) = timestamp(column) else {
                return false;
            };
            if column == default {
                of_default <= scale
            } else {
                // `TIMESTAMP_TZ` is 2.
                default == 2 || of_default == scale
            }
        }
    }
}

impl Sequences for CatalogSequences {
    fn take(&self, name: &[String], count: u64) -> SfResult<Handed> {
        // The sequence or column was there when the statement was compiled.
        // One that is gone by now was dropped in between.
        let gone = |kind: &str, name: String| {
            SfError::new(
                "002003",
                "02000",
                format!(
                    "SQL compilation error:\n{kind} '{name}' does not exist or not authorized."
                ),
            )
        };
        let store = self.catalog.as_ref();
        // Held over the take, so that the turns are in the order of the takes.
        let mut turns = self.turns.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (block, before) = match name {
            [database, schema, sequence] => {
                let key = key(&[database.clone(), schema.clone(), sequence.clone()]);
                sequence::hand_out(store, &key, count)?
                    .ok_or_else(|| gone("Sequence", key.qualified()))?
            }
            // A column of a table, and its session when that is temporary.
            [database, schema, table, column, created_on, session @ ..] => {
                #[cfg(test)]
                crate::data_exec::replaced_tests::meanwhile(table);
                let at = (database.as_str(), schema.as_str(), table.as_str());
                let created_on = created_on
                    .parse()
                    .map(Timestamp::from_micros)
                    .map_err(|_| SfError::internal("a table without a creation time"))?;
                let own = match session {
                    [] => None,
                    [session, ..] => Some(
                        self.temporary
                            .store(session)?
                            .ok_or_else(|| gone("Column", name[..4].join(".")))?,
                    ),
                };
                let store = own
                    .as_deref()
                    .map_or(store, |own| own as &dyn MetadataStore);
                let block = sequence::next_identity_values(store, at, created_on, column, count)?
                    .ok_or_else(|| gone("Column", name[..4].join(".")))?;
                (block, Before::default())
            }
            _ => return Err(SfError::internal("a sequence name of the wrong length")),
        };
        turns.0 += 1;
        let turn = turns.0;
        let previous = turns.1.insert(name.to_vec(), turn);
        Ok(Handed {
            first: block.first,
            increment: block.increment,
            before: (before.next, before.reserved),
            turns: (turn, previous),
        })
    }

    /// Snowflake takes nothing for a `COPY` that fails (recorded 2026-12-28,
    /// #1186).
    fn give_back(&self, taken: &Taken) -> SfResult<()> {
        let Taken {
            name,
            count,
            handed,
        } = taken;
        let mut turns = self.turns.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (turn, previous) = handed.turns;
        if turns.1.get(name) != Some(&turn) {
            return Ok(());
        }
        let block = sequence::Block {
            first: handed.first,
            increment: handed.increment,
        };
        match name.as_slice() {
            [database, schema, sequence] => {
                let key = key(&[database.clone(), schema.clone(), sequence.clone()]);
                let before = Before {
                    next: handed.before.0,
                    reserved: handed.before.1,
                };
                sequence::give_back(self.catalog.as_ref(), &key, block, *count, before)?;
            }
            [database, schema, table, column, created_on, session @ ..] => {
                let created_on = created_on
                    .parse()
                    .map(Timestamp::from_micros)
                    .map_err(|_| SfError::internal("a table without a creation time"))?;
                let own = match session {
                    [] => None,
                    [session, ..] => self.temporary.store(session)?,
                };
                // A session that ended took its temporary tables with it.
                if own.is_none() && !session.is_empty() {
                    return Ok(());
                }
                let store = own
                    .as_deref()
                    .map_or(self.catalog.as_ref(), |own| own as &dyn MetadataStore);
                let table = (database.as_str(), schema.as_str(), table.as_str());
                sequence::give_back_identity_values(
                    store, table, created_on, column, block, *count,
                )?;
            }
            _ => return Err(SfError::internal("a sequence name of the wrong length")),
        }
        match previous {
            Some(previous) => turns.1.insert(name.clone(), previous),
            None => turns.1.remove(name),
        };
        Ok(())
    }
}

/// Whether a column of the type `ty` can have the string constant `text` as its
/// DEFAULT. Snowflake checks it when the table is used (recorded 2026-12-25).
fn check_json(ty: SfType, text: &str) -> SfResult<()> {
    if text.trim().is_empty() {
        return Err(SfError::new(
            "100069",
            "22P02",
            "Error parsing JSON: no JSON document, pos 0",
        ));
    }
    let value = json::parse(text, Duplicates::Reject)?;
    let (code, what) = match (ty, value) {
        (SfType::Object, Some(Json::Object(_)))
        | (SfType::Array, Some(Json::Array(_)))
        | (SfType::Variant, _) => return Ok(()),
        (SfType::Object, _) => ("100106", "object"),
        _ => ("100107", "array"),
    };
    Err(SfError::new(
        code,
        "22000",
        format!("Not an {what}: '{text}'"),
    ))
}

impl CatalogExec<'_> {
    /// The engine's SQL for the next value of the `AUTOINCREMENT` / `IDENTITY`
    /// column `column` of `table`: what a row gets that doesn't name the column.
    fn identity_expr(&self, table: &Table, column: &str) -> SfResult<EngineExpr> {
        let Table {
            database,
            schema,
            name,
            created_on,
            ..
        } = table;
        let created_on = created_on.as_micros().to_string();
        let mut names = vec![database.as_str(), schema, name, column, &created_on];
        let session = self.temporary.session((database, schema, name))?;
        names.extend(session.as_deref());
        Ok(nextval_call(&names))
    }

    /// The sequence that `name` means, if it is one. A name of one or two
    /// parts is completed with `home` (a database and schema) or, without
    /// one, with the session's.
    pub(crate) fn sequence(
        &self,
        name: &ObjName,
        home: Option<(&str, &str)>,
    ) -> Option<SequenceName> {
        let full: SequenceName = match (name.0.as_slice(), home) {
            ([d, s, n], _) => [d.clone(), s.clone(), n.clone()],
            ([s, n], Some((d, _))) => [d.to_string(), s.clone(), n.clone()],
            ([n], Some((d, s))) => [d.to_string(), s.to_string(), n.clone()],
            (_, None) => {
                // Without a current database or schema the name is no sequence.
                let (d, s, n) = self.resolve_table(name, "SELECT").ok()?;
                [d, s, n]
            }
            _ => return None,
        };
        // A store that fails here fails the statement when it reads tables.
        self.store.object(&key(&full)).ok().flatten().map(|_| full)
    }

    /// What `query` calls the table that `name`, with a schema or a database,
    /// means in its statement, if that is another name.
    fn short_name(&self, query: &SqlQuery, name: &ObjName) -> Option<String> {
        let tables = query.short_names();
        if name.0.len() < 2 || tables.is_empty() {
            return None;
        }
        let full = |name: &ObjName| self.resolve_table(name, "SELECT").ok();
        let own = full(name)?;
        let (_, short) = tables
            .iter()
            .find(|(table, _)| full(table).as_ref() == Some(&own))?;
        Some(short.clone())
    }

    /// Whether `<name>.NEXTVAL` is a column of one of `relations`, those of `query`: it wins
    /// over a sequence of the same name, and only a relation that has the
    /// column does (recorded 2026-12-25).
    fn names_a_column(&self, query: &SqlQuery, relations: &[Relation], name: &ObjName) -> bool {
        let full = |name: &ObjName| self.resolve_table(name, "SELECT").ok();
        let own = full(name);
        let short = self.short_name(query, name);
        relations.iter().filter(|r| r.has_nextval).any(|relation| {
            if let Some(short) = &short {
                return relation.alias.as_ref() == Some(short);
            }
            match (&relation.alias, name.0.as_slice(), &relation.table) {
                (Some(alias), [one], _) => alias == one,
                (None, [one], Some(table)) => table.last() == one,
                (None, _, Some(table)) => own.is_some() && own == full(table),
                _ => false,
            }
        })
    }

    /// `query` with the sequences of its `TABLE(GETNEXTVAL(…))`; `None` when
    /// it has none. A name that is no sequence is `000904` (recorded
    /// 2026-12-25 and 26).
    pub(crate) fn with_getnextval(&self, query: &SqlQuery) -> SfResult<Option<SqlQuery>> {
        let required = query.required_sequences();
        if required.is_empty() {
            return Ok(None);
        }
        let mut sequences: Vec<(ObjName, SequenceName)> = Vec::with_capacity(required.len());
        for (name, at) in required {
            let Some(full) = self.sequence(&name, None) else {
                let written = match self.resolve_table(&name, "SELECT") {
                    Ok((d, s, n)) => format!("{d}.{s}.{n}"),
                    Err(_) => name.0.join("."),
                };
                return Err(SfError::new(
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line {} at position {}\ninvalid identifier \
                         '{written}'",
                        at.line,
                        at.column.saturating_sub(1)
                    ),
                ));
            };
            sequences.push((name, full));
        }
        Ok(Some(query.with_required_sequences(&|name| {
            let found = sequences.iter().find(|(written, _)| written == name);
            found.map(|(_, full)| full.clone())
        })))
    }

    /// `query` with its references to sequences as calls of the engine's
    /// function; `None` when it has none. `target` is the table that the
    /// query reads as [`snowmock_sql::TARGET`].
    pub(crate) fn with_sequences(
        &self,
        query: &SqlQuery,
        target: Option<&TableInput>,
    ) -> Option<SqlQuery> {
        // A query as written needs no other thread, so this can't fail.
        self.with_sequences_on(query, target, 0).ok().flatten()
    }

    /// [`with_sequences`](Self::with_sequences) for a query whose trees are
    /// walked on a stack of `depth` bytes: one that views were put into.
    pub(crate) fn with_sequences_on(
        &self,
        query: &SqlQuery,
        target: Option<&TableInput>,
        depth: usize,
    ) -> SfResult<Option<SqlQuery>> {
        let candidates = on_stack(depth, || query.sequence_candidates())?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let has_column = |t: &TableInput| t.columns.iter().any(|c| c.name == "NEXTVAL");
        let target = target.is_some_and(has_column);
        // A statement can read a table many times.
        let with_nextval: BTreeSet<Vec<String>> = on_stack(depth, || query.tables())?
            .into_iter()
            .filter(|table| {
                if table.0.as_slice() == [snowmock_sql::TARGET] {
                    return target;
                }
                self.resolve_table(table, "SELECT")
                    .ok()
                    .and_then(|(d, s, t)| self.store.table(&d, &s, &t).ok().flatten())
                    .is_some_and(|t| t.columns.iter().any(|c| c.name == "NEXTVAL"))
            })
            .map(|table| table.0)
            .collect();
        let relations = on_stack(depth, || {
            query.relations(&|table| with_nextval.contains(&table.0))
        })?;
        let short: Vec<(ObjName, String)> = candidates
            .iter()
            .filter_map(|name| Some((name.clone(), self.short_name(query, name)?)))
            .collect();
        let sequences: Vec<(ObjName, SequenceName)> = candidates
            .into_iter()
            .filter(|name| !self.names_a_column(query, &relations, name))
            .filter_map(|name| self.sequence(&name, None).map(|full| (name, full)))
            .collect();
        if sequences.is_empty() && short.is_empty() {
            return Ok(None);
        }
        on_stack(depth, || {
            Some(query.with_sequences(
                &|name| {
                    let found = sequences.iter().find(|(written, _)| written == name);
                    found.map(|(_, full)| full.clone())
                },
                &|name| {
                    let found = short.iter().find(|(written, _)| written == name);
                    found.map(|(_, short)| short.clone())
                },
            ))
        })
    }

    /// `002262` for a DEFAULT of a type that `column` doesn't take
    /// ([`refuses_type`]). One that the engine can't type here is left to fail
    /// where it is used.
    pub(crate) fn check_default_type(&self, table: &Table, column: &ColumnDef) -> SfResult<()> {
        let Some(default) = &column.default else {
            return Ok(());
        };
        let checked = temporal(column.ty)
            || matches!(
                column.ty,
                SfType::Variant
                    | SfType::Number { .. }
                    | SfType::Float
                    | SfType::Boolean
                    | SfType::Varchar { .. }
            );
        if !checked || on_stack(stack_size(default), || is_untyped_null(default))? {
            return Ok(());
        }
        // Whether a stream has rows is asked when the default is used, also
        // whether there is one of that name (recorded 2026-12-31).
        let mut asked = column.clone();
        if default.to_ascii_uppercase().contains("STREAM_HAS_DATA") {
            let checks = on_stack(stack_size(default), || {
                let checks = snowmock_sql::default_stream_checks(default)?;
                let answers: Vec<_> = checks.into_iter().map(|check| (check, false)).collect();
                snowmock_sql::default_with_stream_checks(default, &answers)
            })?;
            let Ok(answered) = checks else {
                return Ok(());
            };
            asked.default = Some(answered);
        }
        // A call inside another's argument is still there, and is answered here.
        let value = self.value_as(table, &asked, EngineExpr::sql, On::ThisThread)?;
        let sql = format!("SELECT {value}");
        // The caller holds the lock of sequence values, which the engine's
        // threads can all be waiting for.
        let described = self.engine.describe_here(&sql, self.statement_time())?;
        if described.is_some_and(|columns| {
            columns
                .first()
                .is_some_and(|c| refuses_type(column.ty, c.ty))
        }) {
            return Err(default_type_error(&column.name));
        }
        Ok(())
    }

    /// Gives the DEFAULT of a new column its sequence's full name, as
    /// Snowflake does when it creates the column. Any other DEFAULT stays as
    /// it is. The errors are recorded (2026-12-25).
    ///
    /// # Errors
    /// `000904` when there is no such sequence, `002263` when the DEFAULT is
    /// more than the sequence's next value, `002262` when the column is not
    /// numeric.
    pub(crate) fn bind_default(&self, column: &mut ColumnDef) -> SfResult<()> {
        self.expand_default(column)?;
        let Some(default) = &column.default else {
            return Ok(());
        };
        if !default.to_ascii_uppercase().contains("NEXTVAL") {
            return Ok(());
        }
        let stack = stack_size(default);
        let names = on_stack(stack, || expr_sequences(default))??;
        for name in &names {
            if self.sequence(name, None).is_none() {
                return Err(SfError::new(
                    "000904",
                    "42000",
                    format!("SQL compilation error:\ninvalid identifier '{name}.NEXTVAL'"),
                ));
            }
        }
        if names.is_empty() {
            return Ok(());
        }
        let only = on_stack(stack, || default_reference(default))??;
        let Some([database, schema, name]) = only.and_then(|name| self.sequence(&name, None))
        else {
            return Err(SfError::new(
                "002263",
                "22000",
                format!("SQL compilation error:\nInvalid column default expression [{default}]"),
            ));
        };
        if !matches!(column.ty, SfType::Number { .. } | SfType::Float) {
            return Err(default_type_error(&column.name));
        }
        column.default = Some(sequence::default_text([&database, &schema, &name]));
        Ok(())
    }

    /// The DEFAULT that reads the sequence `name`, if it is there.
    pub(crate) fn sequence_default(&self, name: &ObjName) -> Option<String> {
        let [database, schema, name] = self.sequence(name, None)?;
        Some(sequence::default_text([&database, &schema, &name]))
    }

    /// What a row of `table` gets in `column` when it has no value for it: the
    /// DEFAULT, the next value of an identity column, or NULL. As the engine's
    /// SQL.
    ///
    /// A semi-structured column reads a string constant as JSON; `'x'::VARIANT`
    /// is a value already. The keyword `DEFAULT` in a `VALUES` list is only the
    /// text, which fails as a string does (both recorded 2026-12-25).
    ///
    /// # Errors
    /// As for [`Self::default_as`].
    pub(crate) fn value_without_one(&self, table: &Table, column: &ColumnDef) -> SfResult<String> {
        if column.default.as_deref().is_some_and(is_large) {
            self.take_turn()?;
        }
        let value = self.value_as(table, column, EngineExpr::sql, On::Engine)?;
        let semi = matches!(column.ty, SfType::Variant | SfType::Object | SfType::Array);
        let Some(default) = column.default.as_deref().filter(|_| semi) else {
            return Ok(value);
        };
        let Some(text) = on_stack(stack_size(default), || string_constant(default))? else {
            return Ok(value);
        };
        check_json(column.ty, &text)?;
        Ok(format!("parse_json({value})"))
    }

    fn value_as<T: Send>(
        &self,
        table: &Table,
        column: &ColumnDef,
        form: fn(EngineExpr) -> T,
        on: On,
    ) -> SfResult<T> {
        match &column.default {
            Some(default) => self.default_as(table, &column.name, default, form, on),
            None if column.identity.is_some() => Ok(form(self.identity_expr(table, &column.name)?)),
            None => Ok(form(EngineExpr::null())),
        }
    }

    /// The source of an `INSERT` with the values that it wrote as `DEFAULT`;
    /// `None` when it has none. `positions` are the columns of `table` that
    /// the values of a row are for.
    ///
    /// # Errors
    /// As for [`Self::default_as`]; `SNOWMOCK-0001` for a DEFAULT that takes
    /// more than an ordinary stack: the query would hold its tree, which any
    /// later step can walk.
    pub(crate) fn with_defaults(
        &self,
        query: &SqlQuery,
        table: &Table,
        positions: &[usize],
    ) -> SfResult<Option<SqlQuery>> {
        // Each column's once: a VALUES list can have many rows.
        let known: RefCell<BTreeMap<usize, EngineExpr>> = RefCell::default();
        query.with_defaults(&|at| {
            let place = positions.get(at).copied();
            // Too many values fail elsewhere.
            let Some((place, column)) = place.and_then(|p| Some((p, table.columns.get(p)?))) else {
                return Ok(EngineExpr::null());
            };
            if let Some(value) = known.borrow().get(&place) {
                return Ok(value.clone());
            }
            let deep = |default: &str| stack_size(default) > ORDINARY;
            if column.default.as_deref().is_some_and(deep) {
                return Err(SfError::not_supported(format!(
                    "The keyword DEFAULT for column '{}', whose DEFAULT is very long",
                    column.name
                )));
            }
            let value = self.value_as(table, column, |value| value, On::Engine)?;
            known.borrow_mut().insert(place, value.clone());
            Ok(value)
        })
    }

    /// The DEFAULT of `column`, a column of `table`, for the engine, in the
    /// `form` that is wanted.
    ///
    /// The text is parsed on a stack of its own: the statement can be shorter
    /// than the DEFAULT. `form` runs there too, as the tree can be deep.
    ///
    /// # Errors
    /// `002073` when the DEFAULT reads a sequence that is gone (recorded
    /// 2026-12-25); `001003` when the text is not an expression.
    fn default_as<T: Send>(
        &self,
        table: &Table,
        column: &str,
        default: &str,
        form: fn(EngineExpr) -> T,
        on: On,
    ) -> SfResult<T> {
        let gone = || {
            SfError::new(
                "002073",
                "02000",
                format!(
                    "SQL compilation error:\nSequence used as a default value in table \
                     '{}.{}.{}' column '{column}' was not found or could not be accessed.",
                    table.database, table.schema, table.name
                ),
            )
        };
        if let Some(key) = sequence::default_sequence(default) {
            self.store.object(&key)?.ok_or_else(gone)?;
            let part = |p: &Option<String>| p.clone().unwrap_or_default();
            return Ok(form(nextval_call(&[
                &part(&key.database),
                &part(&key.schema),
                &key.name,
            ])));
        }
        let stack = stack_size(default);
        // The context functions of a default read the session that writes.
        let answered = match on_stack(stack, || default_session_calls(default))? {
            Some(calls) => {
                let (values, roles) = self.answers(&calls)?;
                Some(on_stack(stack, || {
                    default_with_session(default, &values, &roles)
                })??)
            }
            None => None,
        };
        let default = answered.as_deref().unwrap_or(default);
        // `LAST_QUERY_ID` is the writing session's too.
        let identified = if default.to_ascii_uppercase().contains("LAST_QUERY_ID") {
            let results = self.results_reader();
            Some(on_stack(stack, || {
                default_with_results(default, &results)
            })??)
        } else {
            None
        };
        let default = identified.as_deref().unwrap_or(default);
        // So is the schema of a stream's name (recorded 2026-12-31).
        let checked = if default.to_ascii_uppercase().contains("STREAM_HAS_DATA") {
            let asked = on_stack(stack, || snowmock_sql::default_stream_checks(default))??;
            let answers = self.answer_stream_checks(asked, on)?;
            Some(on_stack(stack, || {
                snowmock_sql::default_with_stream_checks(default, &answers)
            })??)
        } else {
            None
        };
        let default = checked.as_deref().unwrap_or(default);
        if !default.to_ascii_uppercase().contains("NEXTVAL") {
            return on_stack(stack, || engine_expr(default).map(form))?;
        }
        // A catalog of an older version keeps the text as written; a short
        // name was looked for in the table's schema.
        let home = Some((table.database.as_str(), table.schema.as_str()));
        let sequences: Vec<(ObjName, SequenceName)> = on_stack(stack, || expr_sequences(default))??
            .into_iter()
            .map(|name| {
                let full = self.sequence(&name, home).ok_or_else(gone)?;
                Ok((name, full))
            })
            .collect::<SfResult<_>>()?;
        on_stack(stack, || {
            engine_expr_with_sequences(default, &|name| {
                sequences
                    .iter()
                    .find(|(written, _)| written == name)
                    .map(|(_, full)| full.clone())
            })
            .map(form)
        })?
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use snowmock_core::{SfType, Timestamp, Value, VirtualClock};

    use crate::{Credentials, QueryOutcome, RequestedContext, Service};

    fn login(svc: &Service) -> String {
        let credentials = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let context = RequestedContext {
            database: Some("shop".into()),
            schema: Some("public".into()),
            ..RequestedContext::default()
        };
        svc.login(&credentials, &context).unwrap().session_token
    }

    fn session() -> (Service, String) {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let svc = Service::new(Arc::new(clock));
        let token = login(&svc);
        run(&svc, &token, "create database shop");
        (svc, token)
    }

    fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
        svc.execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn failure(svc: &Service, token: &str, sql: &str) -> String {
        svc.execute(token, sql).map(|_| ()).unwrap_err().error.code
    }

    /// Every value of a result, as integers.
    fn numbers(out: &QueryOutcome) -> Vec<Vec<i128>> {
        out.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| match v {
                        Value::Number { unscaled, scale: 0 } => *unscaled,
                        other => panic!("{other:?}"),
                    })
                    .collect()
            })
            .collect()
    }

    fn values(svc: &Service, token: &str, sql: &str) -> Vec<Vec<i128>> {
        numbers(&run(svc, token, sql))
    }

    #[test]
    fn nextval_starts_steps_and_never_repeats() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence plain");
        run(
            &svc,
            &token,
            "create sequence by_two start = 5 increment = 2",
        );
        run(
            &svc,
            &token,
            "create sequence down start with 10 increment by -3 order",
        );

        let out = run(&svc, &token, "select plain.nextval");
        assert_eq!(numbers(&out), [[1]]);
        assert_eq!(out.columns[0].name, "NEXTVAL");
        assert_eq!(
            out.columns[0].ty,
            SfType::Number {
                precision: 19,
                scale: 0
            }
        );
        assert_eq!(values(&svc, &token, "select plain.nextval"), [[2]]);
        assert_eq!(
            values(
                &svc,
                &token,
                "select by_two.nextval, shop.public.down.nextval, public.down.nextval"
            ),
            [[5, 10, 7]]
        );

        // Each occurrence and each row has a value of its own. Which row gets
        // which is the engine's business, so only the set is checked.
        let rows = values(
            &svc,
            &token,
            "select by_two.nextval a, by_two.nextval b from (values (1), (2), (3)) v(x)",
        );
        let all: BTreeSet<i128> = rows.iter().flatten().copied().collect();
        assert_eq!(all, BTreeSet::from([7, 9, 11, 13, 15, 17]));
        assert_eq!(values(&svc, &token, "select by_two.nextval"), [[19]]);

        // DECODE reads its subject once for each row.
        run(&svc, &token, "create sequence once");
        let out = run(
            &svc,
            &token,
            "select decode(once.nextval, -1, 'x', 1, 'one', 2, 'two', 3, 'three', 'other') \
             from (values (1), (2), (3), (4)) v(x)",
        );
        let texts: BTreeSet<String> = out.rows.iter().map(|r| format!("{:?}", r[0])).collect();
        assert_eq!(texts.len(), 4, "{texts:?}");
        assert_eq!(values(&svc, &token, "select once.nextval"), [[5]]);
        // Also with a search value that is NULL or no literal.
        let out = run(
            &svc,
            &token,
            "select decode(once.nextval, null, 'none', v.x + 100, 'far', 'other') \
             from (values (1), (2)) v(x)",
        );
        assert_eq!(out.rows.len(), 2);
        assert_eq!(values(&svc, &token, "select once.nextval"), [[8]]);

        // Describing a statement takes no value.
        let binds = std::collections::BTreeMap::new();
        let described = svc
            .describe(&token, "select plain.nextval", &binds)
            .unwrap();
        assert_eq!(described.columns[0].name, "NEXTVAL");
        assert_eq!(values(&svc, &token, "select plain.nextval"), [[3]]);
    }

    #[test]
    fn a_sequence_feeds_inserts_and_defaults() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence ids start 100");
        run(
            &svc,
            &token,
            "create table t (id int default ids.nextval, v int)",
        );
        run(&svc, &token, "insert into t (v) values (1)");
        run(&svc, &token, "insert into t (v) values (2), (3)");
        run(&svc, &token, "insert into t (v) select v from t");
        run(
            &svc,
            &token,
            "insert into t values (ids.nextval, 7), (ids.nextval, ids.nextval)",
        );
        let ids: Vec<i128> = values(&svc, &token, "select id from t order by id")
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(ids, (100..108).collect::<Vec<_>>());
        assert_eq!(
            values(&svc, &token, "select v from t where id = 107"),
            [[108]]
        );

        // The default keeps the sequence it was created with.
        run(&svc, &token, "create schema other");
        run(&svc, &token, "create sequence ids start 5000");
        run(&svc, &token, "insert into shop.public.t (v) values (9)");
        assert_eq!(
            values(&svc, &token, "select max(id) from shop.public.t"),
            [[109]]
        );
        assert_eq!(values(&svc, &token, "select ids.nextval"), [[5000]]);
        run(&svc, &token, "use schema public");

        // An UPDATE and a filter read it too.
        run(&svc, &token, "update t set v = ids.nextval where id = 100");
        assert_eq!(
            values(&svc, &token, "select v from t where id = 100"),
            [[110]]
        );

        // The default follows a renamed sequence and fails without one.
        run(&svc, &token, "alter sequence ids rename to ids2");
        run(&svc, &token, "insert into t (v) values (11)");
        assert_eq!(
            values(&svc, &token, "select id from t where v = 11"),
            [[111]]
        );
        let shown = |sql: &str| run(&svc, &token, sql).rows[0].clone();
        assert_eq!(
            shown("describe table t")[4],
            Value::text("SHOP.PUBLIC.IDS2.NEXTVAL")
        );
        assert_eq!(failure(&svc, &token, "select ids.nextval"), "000904");
        assert_eq!(values(&svc, &token, "select ids2.nextval"), [[112]]);
        run(&svc, &token, "drop sequence ids2");
        assert_eq!(
            failure(&svc, &token, "insert into t (v) values (1)"),
            "002073"
        );
        let lost = Value::text("[sequence cannot be found or accessed]");
        assert_eq!(shown("describe table t")[4], lost);
        assert_eq!(
            shown("select column_default from information_schema.columns where column_name = 'ID'")
                [0],
            lost
        );
    }

    #[test]
    fn a_column_of_the_name_wins_over_a_sequence() {
        let (svc, token) = session();
        run(&svc, &token, "create table nextvals (nextval int)");
        run(&svc, &token, "insert into nextvals values (42)");
        assert_eq!(
            values(&svc, &token, "select nextvals.nextval from nextvals"),
            [[42]]
        );
        // A column of that name wins over a sequence, by the table's name or
        // its alias; a relation without one hides nothing.
        run(&svc, &token, "create sequence nextvals");
        for sql in [
            "select nextvals.nextval from nextvals",
            "select public.nextvals.nextval from nextvals",
            "select shop.public.nextvals.nextval from shop.public.nextvals",
            "with nextvals as (select 42 nextval) select nextvals.nextval from nextvals",
        ] {
            assert_eq!(values(&svc, &token, sql), [[42]], "{sql}");
        }
        run(&svc, &token, "create sequence x start 7");
        assert_eq!(
            values(&svc, &token, "select x.nextval from nextvals as x"),
            [[42]]
        );
        run(&svc, &token, "create table one (a int)");
        run(&svc, &token, "insert into one values (1)");
        assert_eq!(
            values(&svc, &token, "select x.nextval from one as x"),
            [[7]]
        );
        assert_eq!(failure(&svc, &token, "select x.currval"), "000904");
        // Nor does a table or a subquery without the column.
        run(&svc, &token, "create sequence one start 20");
        run(&svc, &token, "update one set a = one.nextval");
        run(&svc, &token, "update one y set a = one.nextval + y.a");
        assert_eq!(values(&svc, &token, "select a from one"), [[41]]);
        run(
            &svc,
            &token,
            "merge into one using (select 41 k) x on one.a = x.k \
             when matched then update set a = one.nextval",
        );
        assert_eq!(values(&svc, &token, "select a from one"), [[22]]);
        assert_eq!(
            values(
                &svc,
                &token,
                "select one.nextval from (select a from one) one"
            ),
            [[23]]
        );
        assert_eq!(
            values(
                &svc,
                &token,
                "select x.nextval from (select * from nextvals) as x"
            ),
            [[42]]
        );
        // Not a table of the same name in another schema.
        run(&svc, &token, "create schema apart");
        run(&svc, &token, "create sequence apart.nextvals start 70");
        run(&svc, &token, "use schema public");
        assert_eq!(
            values(&svc, &token, "select apart.nextvals.nextval from nextvals"),
            [[70]]
        );
        // The table is there, so its default isn't looked at.
        let again = "create table if not exists one (a int default gone.nextval)";
        run(&svc, &token, again);
    }

    /// Recorded 2026-12-25.
    #[test]
    fn a_column_of_the_changed_table_wins_too() {
        let (svc, token) = session();
        run(&svc, &token, "create schema apart");
        for name in ["public.t", "apart.t"] {
            let columns = "(nextval int, a int, b int)";
            run(&svc, &token, &format!("create table {name} {columns}"));
            run(&svc, &token, &format!("create sequence {name} start 1000"));
            run(
                &svc,
                &token,
                &format!("insert into {name} values (42, 0, 0)"),
            );
        }
        for name in ["public.one", "apart.one"] {
            run(&svc, &token, &format!("create table {name} (a int)"));
            run(&svc, &token, &format!("insert into {name} values (0)"));
        }
        run(&svc, &token, "create sequence public.one start 1");
        run(&svc, &token, "create sequence apart.one start 2000");
        run(&svc, &token, "use schema public");
        for (n, sql) in [
            "update t set a = t.nextval + 0",
            "update public.t set a = public.t.nextval + 1",
            "update t set a = shop.public.t.nextval + 2 from one where t.nextval = 42",
            "update t x set a = x.nextval + 3",
            "merge into t using (select 42 k) s on t.nextval = s.k \
             when matched then update set a = t.nextval + 4",
            "merge into shop.public.t using (select 42 k) s on shop.public.t.nextval = s.k \
             when matched then update set a = shop.public.t.nextval + 5",
        ]
        .into_iter()
        .enumerate()
        {
            run(&svc, &token, sql);
            let a = i128::try_from(n).unwrap() + 42;
            assert_eq!(values(&svc, &token, "select a from t"), [[a]], "{sql}");
        }
        run(&svc, &token, "update apart.t set a = apart.t.nextval");
        assert_eq!(values(&svc, &token, "select a from apart.t"), [[42]]);
        run(
            &svc,
            &token,
            "merge into one using apart.t on one.a = apart.t.b \
             when matched then update set a = apart.t.nextval",
        );
        assert_eq!(values(&svc, &token, "select a from one"), [[42]]);
        run(&svc, &token, "delete from t where t.nextval = 42");
        assert_eq!(values(&svc, &token, "select count(*) from t"), [[0]]);
        run(
            &svc,
            &token,
            "delete from apart.t where apart.t.nextval = 42",
        );
        assert_eq!(values(&svc, &token, "select count(*) from apart.t"), [[0]]);
        // The sequence of the name as written, not of the short one.
        run(&svc, &token, "update apart.one set a = apart.one.nextval");
        assert_eq!(values(&svc, &token, "select a from apart.one"), [[2000]]);
        run(
            &svc,
            &token,
            "update apart.one set a = shop.apart.one.nextval",
        );
        assert_eq!(values(&svc, &token, "select a from apart.one"), [[2001]]);
        run(&svc, &token, "update apart.one set a = one.nextval");
        assert_eq!(values(&svc, &token, "select a from apart.one"), [[1]]);
        assert_eq!(
            failure(&svc, &token, "update apart.one set a = apart.gone.nextval"),
            "000904"
        );
    }

    #[test]
    fn a_relation_hides_a_sequence_only_with_the_column() {
        let (svc, token) = session();
        run(&svc, &token, "create table nextvals (nextval int, b int)");
        run(&svc, &token, "insert into nextvals values (42, 1)");
        run(&svc, &token, "create table one (a int)");
        run(&svc, &token, "insert into one values (42)");
        run(&svc, &token, "create sequence x start 1000");
        // All recorded on 2026-12-25.
        for sql in [
            "select x.nextval from (select * from (select 42 nextval)) x",
            "with c as (select 42 nextval) select x.nextval from (select * from c) x",
            "select x.nextval from (select 42) x(nextval)",
            "with x(nextval) as (select 42 a) select x.nextval from x",
            "select x.nextval from (values (42)) x(nextval)",
            "select max(nextval) from (select x.nextval from \
             (select 1 a union all by name select 42 nextval) x)",
            "select x.nextval from (select y.* from one join nextvals y on true) x",
            "select x.nextval from (select * from (one cross join nextvals)) x",
            "select x.nextval from (select * rename (a as nextval) from one) x",
            "select x.nextval from (select * ilike 'n%' from nextvals) x",
        ] {
            assert_eq!(values(&svc, &token, sql), [[42]], "{sql}");
        }
        for (at, sql) in [
            "select x.nextval from (select 42 a) x",
            "select x.nextval from (select * from (select 42 a)) x",
            "select x.nextval from (select * from values (42)) x",
            "with c as (select 42 a) select x.nextval from c x",
            "with x as (select 42 a) select x.nextval from x",
            "select x.nextval from (values (42)) x(a)",
            "select x.nextval from table(flatten(input => parse_json('[1]'))) x",
            "select x.nextval from (select * from one where a in (select nextval from nextvals)) x",
            "select x.nextval from (select one.* from one join nextvals y on true) x",
            "select x.nextval from (select * exclude nextval from nextvals) x",
            "select x.nextval from (select * rename nextval as n from nextvals) x",
            "select x.nextval from (select * ilike 'b%' from nextvals) x",
        ]
        .into_iter()
        .enumerate()
        {
            let next = i128::try_from(at).unwrap() + 1000;
            assert_eq!(values(&svc, &token, sql), [[next]], "{sql}");
        }
        // The source of a MERGE and of an UPDATE.
        run(
            &svc,
            &token,
            "merge into one using (select 42 k, 5 nextval) x on one.a = x.k \
             when matched then update set a = x.nextval",
        );
        assert_eq!(values(&svc, &token, "select a from one"), [[5]]);
        run(
            &svc,
            &token,
            "update one set a = x.nextval from (select * from (select 6 nextval)) x",
        );
        assert_eq!(values(&svc, &token, "select a from one"), [[6]]);
    }

    #[test]
    fn options_show_and_alter() {
        let (svc, token) = session();
        run(
            &svc,
            &token,
            "create sequence a with start 7 increment 3 comment = 'seven'",
        );
        run(&svc, &token, "create sequence b order");
        run(&svc, &token, "select a.nextval");
        let shown = run(&svc, &token, "show sequences");
        let names: Vec<&str> = shown.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "name",
                "database_name",
                "schema_name",
                "next_value",
                "interval",
                "created_on",
                "owner",
                "comment",
                "owner_role_type",
                "ordered"
            ]
        );
        let t = Value::text;
        let n = |v: i128| Value::Number {
            unscaled: v,
            scale: 0,
        };
        assert_eq!(
            shown.rows[0],
            [
                t("A"),
                t("SHOP"),
                t("PUBLIC"),
                // Without ORDER a block of 100 values is set aside.
                n(307),
                n(3),
                Value::timestamp_ltz(Timestamp::from_micros(0)),
                t("PUBLIC"),
                t("seven"),
                t("ROLE"),
                t("N")
            ]
        );
        assert_eq!(shown.rows[1][3..5], [n(1), n(1)]);
        assert_eq!(shown.rows[1][9], t("Y"));
        let described = run(&svc, &token, "describe sequence a");
        assert_eq!(described.rows, vec![shown.rows[0].clone()]);

        // A new increment counts from the end of what was set aside.
        run(&svc, &token, "alter sequence a set increment = 10");
        assert_eq!(
            values(&svc, &token, "select a.nextval, a.nextval"),
            [[307, 317]]
        );
        run(&svc, &token, "alter sequence a increment by -1");
        assert_eq!(values(&svc, &token, "select a.nextval"), [[1307]]);
        run(
            &svc,
            &token,
            "alter sequence b set noorder comment = 'free'",
        );
        let shown = run(&svc, &token, "show sequences like 'b'");
        assert_eq!(shown.rows[0][7], t("free"));
        assert_eq!(shown.rows[0][9], t("N"));
        run(&svc, &token, "alter sequence b unset comment");
        // Replacing a sequence starts it again.
        run(&svc, &token, "create or replace sequence a");
        assert_eq!(values(&svc, &token, "select a.nextval"), [[1]]);

        // CREATE OR ALTER: a new one, then one that exists.
        run(
            &svc,
            &token,
            "create or alter sequence c start 5 comment = 'x'",
        );
        run(&svc, &token, "create or alter sequence c increment 3");
        let shown = run(&svc, &token, "show sequences like 'c'");
        assert_eq!(shown.rows[0][3..5], [n(5), n(3)]);
        assert_eq!(shown.rows[0][7], t(""));
        run(&svc, &token, "create or alter sequence c start 5");
        let shown = run(&svc, &token, "show sequences like 'c'");
        assert_eq!(shown.rows[0][3..5], [n(5), n(1)]);
    }

    #[test]
    fn what_snowflake_refuses_fails() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence a");
        run(&svc, &token, "create sequence b");
        run(&svc, &token, "create table filled (x int)");
        run(&svc, &token, "insert into filled values (1)");
        run(&svc, &token, "create sequence \"Mixed\" start 3");
        assert_eq!(
            values(
                &svc,
                &token,
                "select \"Mixed\".nextval, public.\"Mixed\".\"NEXTVAL\""
            ),
            [[3, 4]]
        );
        assert_eq!(
            failure(&svc, &token, "select \"Mixed\".\"nextval\""),
            "000904"
        );
        for (sql, code) in [
            ("create sequence bad increment 0", "001422"),
            ("create sequence bad start 1.5", "001003"),
            ("create sequence bad start 9223372036854775808", "001008"),
            ("create sequence bad start 1 start 2", "001424"),
            ("create sequence bad order noorder", "001424"),
            ("create or alter sequence a start 2", "001521"),
            ("create or alter sequence a order", "002008"),
            ("alter sequence a set cycle = 1", "001420"),
            ("create sequence bad cycle", "001003"),
            ("create sequence bad start", "001003"),
            ("alter sequence a set start = 5", "001420"),
            ("alter sequence a set increment = 0", "001422"),
            ("alter sequence a set", "001003"),
            ("alter sequence a unset start", "001003"),
            ("alter sequence a unset comment, increment", "001003"),
            ("create sequence bad start 1, increment 2", "001003"),
            ("create sequence bad start - -1", "001003"),
            // A default that reads a sequence can't fill the rows a table has.
            (
                "alter table filled add column c int default a.nextval",
                "002201",
            ),
            ("create table bad (c int default nope.nextval)", "000904"),
            ("create table bad (c int default a.nextval + 1)", "002263"),
            ("create table bad (c varchar default a.nextval)", "002262"),
            ("alter sequence b set order", "002008"),
        ] {
            assert_eq!(failure(&svc, &token, sql), code, "{sql}");
        }
        let shown = run(&svc, &token, "show sequences");
        assert_eq!(shown.rows.len(), 3);

        // The last value of the range can't be handed out: the value after it has no room.
        run(
            &svc,
            &token,
            "create sequence last start 9223372036854775807",
        );
        assert_eq!(failure(&svc, &token, "select last.nextval"), "090151");
    }

    #[test]
    fn statements_at_the_same_time_get_different_values() {
        let (svc, token) = session();
        run(&svc, &token, "create sequence shared");
        run(
            &svc,
            &token,
            "create table t (id int default shared.nextval, v int)",
        );
        let svc = Arc::new(svc);
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let svc = Arc::clone(&svc);
                std::thread::spawn(move || {
                    let token = login(&svc);
                    let mut seen = Vec::new();
                    for _ in 0..10 {
                        seen.extend(values(&svc, &token, "select shared.nextval").concat());
                        run(&svc, &token, "insert into t (v) values (1), (2)");
                    }
                    seen
                })
            })
            .collect();
        let mut all: Vec<i128> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        all.extend(values(&svc, &token, "select id from t").concat());
        let distinct: BTreeSet<i128> = all.iter().copied().collect();
        assert_eq!(all.len(), 120);
        assert_eq!(distinct.len(), 120);
        assert_eq!(distinct, (1..=120).collect());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod give_back_tests {
    use std::sync::Arc;

    use snowmock_catalog::{
        CatalogObject, CreateMode, Database, MemoryStore, MetadataStore, ObjectKey, Schema,
        sequence,
    };
    use snowmock_core::Timestamp;
    use snowmock_exec::{Sequences, Taken};

    use super::{CatalogSequences, Turns};

    /// A sequence that was replaced stands where the old one did after as many
    /// values, under the same name and creation time.
    #[test]
    fn a_replaced_sequence_is_not_put_back() {
        let store = Arc::new(MemoryStore::default());
        let created_on = Timestamp::from_micros(1);
        let database = Database {
            name: "D".into(),
            created_on,
            owner: "R".into(),
            comment: None,
            transient: false,
            retention_days: None,
        };
        store.create_database(database, CreateMode::Fail).unwrap();
        let schema = Schema {
            database: "D".into(),
            name: "S".into(),
            created_on,
            owner: "R".into(),
            comment: None,
            transient: false,
            retention_days: None,
        };
        store.create_schema(schema, CreateMode::Fail).unwrap();
        let key = ObjectKey {
            kind: sequence::KIND.into(),
            database: Some("D".into()),
            schema: Some("S".into()),
            name: "SQ".into(),
            signature: String::new(),
        };
        let object = CatalogObject {
            key: key.clone(),
            subtype: None,
            created_on: Timestamp::from_micros(1),
            owner: "R".into(),
            comment: None,
            properties: std::collections::BTreeMap::default(),
            definition: None,
        };
        store
            .create_object(object.clone(), CreateMode::Fail)
            .unwrap();
        let sequences = CatalogSequences {
            catalog: store.clone(),
            temporary: Arc::default(),
            turns: Turns::default(),
        };
        let name = ["D", "S", "SQ"].map(String::from).to_vec();
        let take = || Taken {
            name: name.clone(),
            count: 10,
            handed: sequences.take(&name, 10).unwrap(),
        };
        let next = || {
            let block = sequence::next_values(store.as_ref(), &key, 0);
            block.unwrap().unwrap().first
        };
        let old = take();
        store.drop_object(&key, Timestamp::from_micros(2)).unwrap();
        store.create_object(object, CreateMode::Fail).unwrap();
        let new = take();
        sequences.give_back(&old).unwrap();
        assert_eq!(next(), 11);
        sequences.give_back(&new).unwrap();
        assert_eq!(next(), 1);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod identity_tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use snowmock_core::{Timestamp, Value, VirtualClock};

    use crate::{Credentials, RequestedContext, Service};

    fn login(svc: &Service) -> String {
        let credentials = Credentials {
            account: None,
            user: Some("alice".into()),
        };
        let context = RequestedContext {
            database: Some("shop".into()),
            schema: Some("public".into()),
            ..RequestedContext::default()
        };
        svc.login(&credentials, &context).unwrap().session_token
    }

    fn session() -> (Service, String) {
        let clock = VirtualClock::starting_at(Timestamp::from_micros(0));
        let svc = Service::new(Arc::new(clock));
        let token = login(&svc);
        svc.execute(&token, "create database shop").unwrap();
        (svc, token)
    }

    fn run(svc: &Service, token: &str, sql: &str) {
        svc.execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
    }

    fn failure(svc: &Service, token: &str, sql: &str) -> String {
        svc.execute(token, sql).map(|_| ()).unwrap_err().error.code
    }

    /// The first column of a result, as integers.
    fn column(svc: &Service, token: &str, sql: &str) -> Vec<i128> {
        let out = svc
            .execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        out.rows
            .iter()
            .map(|row| match &row[0] {
                Value::Number { unscaled, scale: 0 } => *unscaled,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn rows_without_the_column_get_the_next_values() {
        let (svc, token) = session();
        run(&svc, &token, "create table t (id int autoincrement, v int)");
        run(
            &svc,
            &token,
            "create table s (id int identity(5, 2), f float identity start 1 increment -1, v int)",
        );
        run(&svc, &token, "insert into t (v) values (1)");
        run(&svc, &token, "insert into t (v) values (2), (3)");
        run(&svc, &token, "insert into t (v) select v from t");
        assert_eq!(
            column(&svc, &token, "select id from t order by id"),
            [1, 2, 3, 4, 5, 6]
        );
        // A value that is given is kept, and the column's sequence stays where it is.
        run(&svc, &token, "insert into t values (100, 0)");
        run(&svc, &token, "insert into t (v) values (9)");
        assert_eq!(column(&svc, &token, "select id from t where v = 9"), [7]);

        run(&svc, &token, "insert into s (v) values (1), (2), (3)");
        assert_eq!(
            column(&svc, &token, "select id from s order by id"),
            [5, 7, 9]
        );
        assert_eq!(
            column(&svc, &token, "select f::int from s order by 1"),
            [-1, 0, 1]
        );

        // Any name reaches the engine as it is.
        run(
            &svc,
            &token,
            r#"create table "a\b's" ("i\d" int autoincrement, v int)"#,
        );
        run(&svc, &token, r#"insert into "a\b's" (v) values (1), (2)"#);
        assert_eq!(
            column(&svc, &token, r#"select "i\d" from "a\b's" order by 1"#),
            [1, 2]
        );

        // The sequence follows the table through ALTER, and starts again when
        // the table is replaced.
        run(&svc, &token, "alter table t add column note varchar");
        run(&svc, &token, "alter table t rename to t2");
        run(&svc, &token, "insert into t2 (v) values (10)");
        assert_eq!(column(&svc, &token, "select id from t2 where v = 10"), [8]);
        run(
            &svc,
            &token,
            "create or replace table t2 (id int autoincrement, v int)",
        );
        run(&svc, &token, "insert into t2 (v) values (1)");
        assert_eq!(column(&svc, &token, "select id from t2"), [1]);
        // An UPDATE leaves the column alone.
        run(&svc, &token, "update t2 set v = 2");
        assert_eq!(column(&svc, &token, "select id from t2"), [1]);
    }

    #[test]
    fn what_snowflake_refuses_fails() {
        let (svc, token) = session();
        run(&svc, &token, "create table t (v int)");
        run(&svc, &token, "create sequence s start 50");
        // Both can be added while the table is empty (recorded 2026-12-25).
        run(
            &svc,
            &token,
            "alter table t add column a int identity(3, 3)",
        );
        run(
            &svc,
            &token,
            "alter table t add column b int default s.nextval",
        );
        run(&svc, &token, "insert into t (v) values (1)");
        assert_eq!(column(&svc, &token, "select a from t"), [3]);
        assert_eq!(column(&svc, &token, "select b from t"), [50]);
        for (sql, code) in [
            ("create table bad (id varchar autoincrement)", "002261"),
            (
                "create table bad (id int autoincrement default 5)",
                "002092",
            ),
            ("create table bad (id int default 5 identity)", "002092"),
            ("create table bad (id int autoincrement identity)", "002092"),
            ("create table bad (id int identity(1, 0))", "001422"),
            ("create table bad (id int identity(1.5, 1))", "001003"),
            (
                "create table bad (id int identity start 9223372036854775808 increment 1)",
                "001008",
            ),
            ("alter table t add column id int autoincrement", "002201"),
        ] {
            assert_eq!(failure(&svc, &token, sql), code, "{sql}");
        }
        // The last value of the range has no next value to store.
        run(
            &svc,
            &token,
            "create table last (id int identity(9223372036854775807, 1), v int)",
        );
        assert_eq!(
            failure(&svc, &token, "insert into last (v) values (1)"),
            "090151"
        );
    }

    #[test]
    fn inserts_at_the_same_time_get_different_values() {
        let (svc, token) = session();
        run(&svc, &token, "create table t (id int autoincrement, v int)");
        let svc = Arc::new(svc);
        let workers: Vec<_> = (0..4)
            .map(|worker| {
                let svc = Arc::clone(&svc);
                std::thread::spawn(move || {
                    let token = login(&svc);
                    for _ in 0..10 {
                        run(&svc, &token, "insert into t (v) values (1), (2), (3)");
                    }
                    // An ALTER in between must not move the column back.
                    run(
                        &svc,
                        &token,
                        &format!("alter table t add column c{worker} int"),
                    );
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let ids = column(&svc, &token, "select id from t");
        let distinct: BTreeSet<i128> = ids.iter().copied().collect();
        assert_eq!(ids.len(), 120);
        assert_eq!(distinct, (1..=120).collect());
    }
}
