//! Data statements (issue #61): `SELECT ... FROM`, `INSERT`, `DELETE`, `UPDATE`,
//! `MERGE` (in `merge.rs`), `TRUNCATE TABLE` and `CREATE TABLE ... AS SELECT`.
//!
//! The service resolves table names against the session (cloud services),
//! picks the partitions of each table's current version from the catalog, and
//! hands the normalised SQL to the engine (compute). For `INSERT` the engine
//! writes new partitions and the catalog appends them to the table: a new
//! table version, as in Snowflake. `DELETE` and `UPDATE` are copy-on-write:
//! the engine writes the rows of the next version into new partitions, and the
//! catalog swaps the table's list for them. `TRUNCATE` swaps it for an empty one.
//! A view in a query is replaced by its own query before the engine sees the
//! statement (`views.rs`).

use std::borrow::Cow;
use std::collections::BTreeSet;

use snowmock_catalog::show;
use snowmock_catalog::{
    Added, CatalogObject, ColumnDef, ColumnStats, CreateMode, Created, History, LoadedFile,
    PartitionMeta, Partitions, StreamRead, Table, TableKind, already_exists, model::does_not_exist,
    sequence, typed,
};
use snowmock_core::stack::{self, on_own_stack, on_stack};
use snowmock_core::types::{MAX_BINARY_LENGTH, MAX_VARCHAR_LENGTH};
use snowmock_core::{Ident, SfError, SfResult, SfType, Value};
use snowmock_exec::{
    ColumnSpec, HeldColumn, HeldTable, Inserted, Planning, Refused, ResultColumn, ScanStats,
    StatementTime, TableInput, Target, is_far_timestamp, stack_for,
};
use snowmock_sql::{
    BindLiteral, Compiled, Constant, ContextFunction, ObjName, RelationPlace, SessionCalls,
    SqlQuery, Stars, VariableRef, is_large, view_comments,
};
use snowmock_storage::PartitionInfo;

use crate::catalog_exec::{CatalogExec, Output};
use crate::info_schema::{missing, no_privileges};
use crate::stage_exec::{RECORDS, Unseen, records_from};
use crate::streams;
use crate::table_writes::TableWrites;
use crate::txn::Writes;
use crate::view_memo;
use crate::views::{self, Expanded, Full, Starred, Views};
use crate::{Bind, Column};
use versions::Versions;
pub(crate) use versions::{Cut, OfThen, OldVersion};

#[cfg(test)]
mod consuming_tests;
mod insert_multi;
mod merge;
mod versions;
pub(crate) use merge::actions;
#[cfg(test)]
pub(crate) mod replaced_tests;

/// Snowflake's error for a single-row subquery that returns several rows.
fn single_row_error() -> SfError {
    SfError::new(
        "090150",
        "22000",
        "Single-row subquery returns more than one row.",
    )
}

/// A converted bind value as a SQL literal (rendered and quoted by the parser).
fn literal(value: Value) -> SfResult<BindLiteral> {
    Ok(match value {
        Value::Null => BindLiteral::Null,
        Value::Boolean(b) => BindLiteral::Boolean(b),
        Value::Text(t) => BindLiteral::Text(t),
        Value::Float(f) if f.is_finite() => BindLiteral::Number(format!("{f:?}")),
        Value::Number { unscaled, scale } => {
            let digits = unscaled.unsigned_abs().to_string();
            let scale = usize::from(scale);
            let padded = format!("{digits:0>width$}", width = scale + 1);
            let (int, frac) = padded.split_at(padded.len() - scale);
            let sign = if unscaled < 0 { "-" } else { "" };
            BindLiteral::Number(if frac.is_empty() {
                format!("{sign}{int}")
            } else {
                format!("{sign}{int}.{frac}")
            })
        }
        other => return Err(SfError::not_supported(format!("bind value {other:?}"))),
    })
}

/// Makes every `FLOAT` zero in `values` the first of them, sign and all.
fn first_zero_for_all(values: &mut [Value]) {
    let is_zero = |value: &Value| matches!(value, Value::Float(f) if f.abs() <= 0.0);
    let Some(first) = values.iter().find(|v| is_zero(v)).cloned() else {
        return;
    };
    for value in values.iter_mut().filter(|v| is_zero(v)) {
        value.clone_from(&first);
    }
}

/// Whether two values of the data give one column: equal ones, `NaN` and `NaN`,
/// the two zeros, and timestamps of one instant.
fn one_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => {
            a.is_nan() && b.is_nan() || a.partial_cmp(b) == Some(std::cmp::Ordering::Equal)
        }
        (Value::TimestampTz { nanos: a, .. }, Value::TimestampTz { nanos: b, .. }) => a == b,
        _ => a == b,
    }
}

/// The order of the values of a `PIVOT` over a subquery without `ORDER BY`:
/// ascending, NULL last.
// One arm for each type reads better than one for the types that happen to
// hold the same integer.
#[allow(clippy::match_same_arms)]
fn pivot_order(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Number { unscaled: a, .. }, Value::Number { unscaled: b, .. }) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) => a.cmp(b),
        (Value::Date(a), Value::Date(b)) => a.cmp(b),
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        // `NaN` is the largest.
        (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
        (Value::Time(a), Value::Time(b)) => a.cmp(b),
        (Value::TimestampNtz(a), Value::TimestampNtz(b))
        | (Value::TimestampLtz(a), Value::TimestampLtz(b)) => a.cmp(b),
        // Of one instant the smallest offset first, which `ANY` keeps too.
        (
            Value::TimestampTz {
                nanos: a,
                offset_minutes: first,
            },
            Value::TimestampTz {
                nanos: b,
                offset_minutes: second,
            },
        ) => (a, first).cmp(&(b, second)),
        (Value::Binary(a), Value::Binary(b)) => a.cmp(b),
        _ => Ordering::Equal,
    }
}

/// The digits before the point, without zeros in front, and after it.
fn lengths(digits: &str) -> (usize, usize) {
    let (whole, places) = digits.split_once('.').unwrap_or((digits, ""));
    (whole.trim_start_matches('0').len(), places.len())
}

/// Whether a number with `whole` digits before the point goes into a column of
/// type `ty` whatever its rounding. One that may not is left to the engine,
/// whose error has the type that the whole list gets.
fn fits(whole: usize, ty: SfType) -> bool {
    match ty {
        SfType::Number { precision, scale } => whole < usize::from(precision.saturating_sub(scale)),
        SfType::Float => true,
        _ => false,
    }
}

/// The values of one column of a `VALUES` list as texts, if its constants are
/// of one kind that the column of type `ty` takes one by one: strings,
/// numbers into a number column, or booleans into a boolean one, with any
/// `NULL`s. A list of several kinds gets one type from all its cells, which
/// only the engine works out.
fn one_kind<'a>(
    cells: impl Iterator<Item = Constant<'a>>,
    ty: SfType,
) -> Option<Vec<Option<String>>> {
    let booleans = matches!(ty, SfType::Boolean);
    // Which kind the column has, once a cell that isn't NULL was seen.
    let mut kind = None;
    // The longest of the numbers on each side of the point: the list's type of
    // them has both, and no number type has more than 38 digits.
    let (mut longest, mut most_places) = (0, 0);
    cells
        .map(|cell| {
            let (text, this) = match cell {
                Constant::Null => return Some(None),
                Constant::Text(text) => (text.to_string(), 0),
                Constant::Number { digits, negative } => {
                    let (whole, places) = lengths(digits);
                    (longest, most_places) = (longest.max(whole), most_places.max(places));
                    if !fits(whole, ty) || longest + most_places > 38 {
                        return None;
                    }
                    // There is no -0.
                    let zero = digits.bytes().all(|b| matches!(b, b'0' | b'.'));
                    let sign = if negative && !zero { "-" } else { "" };
                    (format!("{sign}{digits}"), 1)
                }
                Constant::Boolean(b) if booleans => (b.to_string(), 2),
                // Bytes go to a binary column as they are ([`bytes`]).
                Constant::Boolean(_) | Constant::Hex(_) => return None,
            };
            (*kind.get_or_insert(this) == this).then_some(Some(text))
        })
        .collect()
}

/// The values of one column of a `VALUES` list as bytes, if each is `NULL` or
/// `X'..'` with two digits a byte. The engine reads the rest: an odd number of
/// digits, which it takes too, and bytes beside another kind.
fn bytes<'a>(cells: impl Iterator<Item = Constant<'a>>) -> Option<Vec<Value>> {
    let digit = |d: u8| char::from(d).to_digit(16);
    cells
        .map(|cell| match cell {
            Constant::Null => Some(Value::Null),
            Constant::Hex(digits) if digits.len() % 2 == 0 => digits
                .as_bytes()
                .chunks(2)
                .map(|pair| u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).ok())
                .collect::<Option<Vec<u8>>>()
                .map(Value::Binary),
            _ => None,
        })
        .collect()
}

/// The values of one column of the table that [`CatalogExec::held_values`]
/// holds.
enum ColumnValues<'a> {
    Texts(Cow<'a, [Option<String>]>),
    Bytes(Vec<Value>),
}

impl ColumnValues<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Texts(texts) => texts.len(),
            Self::Bytes(values) => values.len(),
        }
    }
}

/// A table of the statement's own that is listed while this lives: the
/// context can run another statement, which must not read it.
struct Listed<'a> {
    held: &'a std::cell::RefCell<Vec<HeldTable>>,
    name: [String; 3],
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        let mut held = self.held.borrow_mut();
        if let Some(at) = held.iter().rposition(|h| h.input.name == self.name) {
            held.remove(at);
        }
    }
}

/// The literal for one bind (scalar binds) or one row of it (array binds).
fn bind_literal(bind: &Bind, row: Option<usize>) -> SfResult<BindLiteral> {
    if let Some((ty, value)) = &bind.typed {
        return crate::variables::typed_literal(*ty, value);
    }
    let value = match (row, &bind.array) {
        (Some(r), Some(values)) => values.get(r).cloned().flatten(),
        _ => bind.value.clone(),
    };
    let (ty, v) = bind.convert(value.as_deref())?;
    match ty {
        // The cast of a value (see `literal`): with a length, the engine refuses the rows
        // of an array that has both.
        SfType::Binary { .. } if v == Value::Null => Ok(BindLiteral::Cast {
            text: None,
            ty: "BINARY".to_string(),
        }),
        SfType::Object
        | SfType::Array
        | SfType::Date
        | SfType::Time { .. }
        | SfType::Binary { .. }
        | SfType::TimestampNtz { .. }
        | SfType::TimestampLtz { .. }
        | SfType::TimestampTz { .. } => {
            Ok(match crate::variables::typed_literal(ty, &v)? {
                // A single value has its length (#1362); the rows of an array have
                // one type.
                BindLiteral::Cast { text, .. }
                    if row.is_none() && matches!(ty, SfType::Binary { .. }) =>
                {
                    BindLiteral::Cast {
                        text,
                        ty: ty.to_string(),
                    }
                }
                literal => literal,
            })
        }
        _ => literal(v),
    }
}

/// [`bind_literal`] for a query that is a `VALUES` list when `in_values`: a list takes no
/// cast to a semi-structured type, and Snowflake takes the NULL of such a bind in an
/// `INSERT`'s (#1361).
fn cell_literal(bind: &Bind, row: Option<usize>, in_values: bool) -> SfResult<BindLiteral> {
    Ok(match bind_literal(bind, row)? {
        BindLiteral::Cast { text: None, ty }
            if in_values && bind.typed.is_none() && matches!(&*ty, "OBJECT" | "ARRAY") =>
        {
            BindLiteral::Null
        }
        literal => literal,
    })
}

/// `literal` of `bind` where it is inserted into a semi-structured column: a
/// `VARIANT` holds a `REAL` bind as a `DOUBLE`, so the number is cast (#1362).
/// Elsewhere it stays a plain number: what Snowflake stores there isn't recorded,
/// and `LIMIT`, `SAMPLE` and others need one.
fn kept_float(bind: &Bind, literal: BindLiteral) -> BindLiteral {
    match literal {
        BindLiteral::Number(text) if bind.typed.is_none() && bind.bind_type == "REAL" => {
            BindLiteral::Cast {
                text: Some(text),
                ty: "FLOAT".to_string(),
            }
        }
        literal => literal,
    }
}

/// `100080` for staged records of `fields` values in a statement that takes `listed`.
/// Snowflake's message goes on with the place in the file.
fn too_few_staged(fields: usize, listed: usize) -> SfError {
    SfError::new(
        "100080",
        "22000",
        format!(
            "Number of columns in file ({fields}) does not match that of the corresponding \
             table ({listed}), use file format option error_on_column_count_mismatch=false \
             to ignore this error"
        ),
    )
}

/// What a session answers to context functions: their values, and the roles in
/// use.
pub(crate) type Answers = (Vec<(ContextFunction, BindLiteral)>, Vec<String>);

/// The engine's view of a table's columns. A column's DEFAULT is also what
/// partitions written before the column was added hold in it.
pub(crate) fn spec(t: &Table) -> Vec<ColumnSpec> {
    t.columns
        .iter()
        .map(|c| ColumnSpec {
            id: c.id,
            name: c.name.clone(),
            ty: c.ty,
            nullable: c.nullable,
            // A sequence has no value for rows from before the column. There are
            // such rows only when a statement that ran at the same time as the
            // ALTER TABLE added them: they have NULL.
            fill: c
                .default
                .clone()
                .filter(|d| snowmock_catalog::sequence::default_sequence(d).is_none()),
        })
        .collect()
}

/// `002003` as `INSERT`, `TRUNCATE` and `ALTER TABLE` have it: other statements say `Object`.
pub(crate) fn no_such_table(name: &ObjName) -> SfError {
    SfError::new(
        "002003",
        "42S02",
        format!("SQL compilation error:\nTable '{name}' does not exist or not authorized."),
    )
}

/// Whether a value didn't convert to the type of the column it was written to.
fn is_conversion(error: &SfError) -> bool {
    matches!(
        error.code.as_str(),
        "100035" | "100037" | "100038" | "100039" | "100040" | "100046" | "100108"
    ) && error.message.starts_with("DML operation to table ")
}

/// `table` as [`snowmock_sql::TARGET`]: its last column is the number of the row.
fn numbered(table: &TableInput) -> TableInput {
    let mut table = table.clone();
    table.name[2] = snowmock_sql::TARGET.to_string();
    table.columns.push(ColumnSpec {
        id: u32::MAX,
        name: snowmock_sql::ROW_NUMBER.to_string(),
        ty: SfType::INTEGER,
        nullable: false,
        fill: None,
    });
    table
}

impl CatalogExec<'_> {
    /// Loads a table and its current partitions for the engine.
    fn table_input(&self, name: &ObjName, action: &str) -> SfResult<(Table, TableInput)> {
        let (d, s, t) = self.resolve_table(name, action)?;
        // A statement that writes: `prepare` finds the views that a query reads.
        if self.is_information_schema(&d, &s)?
            && snowmock_catalog::information_schema::view(&t).is_some()
        {
            return Err(no_privileges("view", &t));
        }
        let read = || self.store.table(&d, &s, &t)?.ok_or_else(|| missing(name));
        // The columns and the partitions are two reads, and another statement
        // can change or replace the table in between: they have to belong together.
        let mut table = read()?;
        let partitions = loop {
            let partitions = self.store.partitions((&d, &s, &t))?;
            let now = read()?;
            if now == table {
                break partitions;
            }
            table = now;
        };
        let input = TableInput {
            name: [d, s, t],
            columns: spec(&table),
            partitions,
        };
        Ok((table, input))
    }

    /// Whether `name` is a view, and no temporary table that hides one.
    pub(crate) fn is_view(&self, name: &ObjName, statement: &str) -> SfResult<bool> {
        let (database, schema, name) = self.resolve_table(name, statement)?;
        // Looked up first: one whose schema is gone counts no more.
        let table = self.store.table(&database, &schema, &name)?;
        if table.is_some()
            && self
                .temporary
                .session((&database, &schema, &name))?
                .is_some()
        {
            return Ok(false);
        }
        Ok(views::object(self.store, &[database, schema, name])?.is_some())
    }

    /// Fails when `name`, the table that `statement` writes to, is a view.
    fn check_is_table(&self, name: &ObjName, statement: &str) -> SfResult<()> {
        if self.is_view(name, statement)? {
            return Err(SfError::new(
                "001759",
                "42601",
                format!("SQL compilation error:\n{statement} statement's target must be a table"),
            ));
        }
        Ok(())
    }

    /// `query` with each view that it names replaced by the view's query and
    /// every other name in full; `None` when it names no view. A table wins
    /// over a view of its name. `target` is a table that is loaded already, and
    /// that can have another name by now.
    ///
    /// # Errors
    /// Those of [`Views::expand`]; `002003` for a name of the statement that
    /// is neither a table nor a view.
    fn with_views(
        &self,
        query: &SqlQuery,
        action: &str,
        target: Option<&Full>,
    ) -> SfResult<Option<Expanded>> {
        let mut names: Vec<(ObjName, Full)> = Vec::new();
        let (mut any, mut gone) = (false, None);
        for name in Self::catalog_tables(query) {
            // Names that stand for the changed table and for staged records are
            // no names of the catalog.
            let made_up = matches!(name.0.as_slice(), [one] if one == snowmock_sql::TARGET)
                || self.held.borrow().iter().any(|h| name.0 == h.input.name)
                || self
                    .versions
                    .borrow()
                    .iter()
                    .any(|v| name.0 == v.input.name);
            if made_up {
                continue;
            }
            let (d, s, t) = self.resolve_table(&name, action)?;
            let full = [d, s, t];
            let [d, s, t] = &full;
            if target != Some(&full)
                && self.store.table(d, s, t)?.is_none()
                && !self.is_information_schema(d, s)?
            {
                match views::object(self.store, &full)? {
                    Some(view) => {
                        any = true;
                        if view.definition.as_deref().is_some_and(is_large) {
                            self.take_turn()?;
                        }
                    }
                    None if streams::find(self.store, &full)?.is_some() => {}
                    None => gone = gone.or_else(|| Some(name.clone())),
                }
            }
            names.push((name, full));
        }
        if !any {
            return Ok(None);
        }
        if let Some(name) = gone {
            return Err(missing(&name));
        }
        let (store, variables) = (self.store, self.variables);
        // What a view adds to the statement, its text didn't tell.
        let reader = self.results_reader();
        let results = &reader;
        let expanded = on_stack(stack::STATEMENT, move || {
            let full = |written: &ObjName| -> Option<Full> {
                let known = names.iter().find(|(name, _)| name == written);
                known.map(|(_, full)| full.clone())
            };
            let mut reader = Views {
                store,
                target,
                count: 0,
                variables,
                depth: 0,
                starred: Vec::new(),
            };
            let expanded = reader.expand(query, &full, &mut Vec::new())?;
            // Those of the views; the statement's own are in it already.
            let expanded = expanded.with_results(results)?;
            let starred = std::mem::take(&mut reader.starred);
            Ok::<_, SfError>((Some(Expanded::new(expanded, stack::STATEMENT)), starred))
        })?;
        self.hold_results(reader)?;
        let (expanded, starred) = expanded?;
        self.check_starred(starred)?;
        Ok(expanded)
    }

    /// [`Self::check_columns`] of the views that [`Views`] found, each once.
    pub(crate) fn check_starred(&self, starred: Starred) -> SfResult<()> {
        let mut checked = BTreeSet::new();
        for (name, view, stars) in starred {
            if checked.insert(name.clone()) {
                self.check_columns(&view, &name, stars)?;
            }
        }
        Ok(())
    }

    /// `002057` for a view whose query gives another number of columns than it
    /// had when the view was made, and `002334` for a `SELECT *` view whose
    /// columns have other names now (recorded). Their types may change.
    fn check_columns(&self, view: &CatalogObject, name: &Full, stars: Stars) -> SfResult<()> {
        let Some(declared) = typed::listed_view_columns(view)? else {
            return Ok(());
        };
        // Found to be so before, and nothing it reads has changed since.
        let key = view_memo::shape(self.store, view, name).map(|shape| memo_key(&declared, &shape));
        if key.as_deref().is_some_and(view_memo::contains) {
            return Ok(());
        }
        // A query that doesn't plan now fails with its own error.
        let Ok((now, _)) = self.plan_view(view, name.clone()) else {
            return Ok(());
        };
        let error = |code: &str, message: String| {
            SfError::new(code, "42601", format!("SQL compilation error:{message}"))
        };
        if now.len() != declared.len() {
            return Err(error(
                "002057",
                format!(
                    "\nView definition for '{}' declared {} column(s), but view query produces {} column(s).",
                    name.join("."),
                    declared.len(),
                    now.len()
                ),
            ));
        }
        if stars == Stars::Only && declared.iter().zip(&now).any(|(was, is)| was.name != *is) {
            return Err(error(
                "002334",
                format!(
                    " View columns mismatch with view definition for view '{}', please re-create the view",
                    name[2]
                ),
            ));
        }
        // Only if nothing changed while it was planned.
        if let Some(key) = key {
            let now = view_memo::shape(self.store, view, name);
            if now.is_some_and(|shape| memo_key(&declared, &shape) == key) {
                view_memo::insert(key);
            }
        }
        Ok(())
    }

    /// Resolves every table a query reads; returns them and the engine SQL.
    /// Views are put in first ([`Self::with_views`]), so that what follows
    /// finds their tables like the statement's own. A table is loaded once,
    /// however often and under whatever names the query reads it. `target` is
    /// the table that the statement changes, if it is loaded already: the
    /// query reads that version of it, also as [`snowmock_sql::TARGET`].
    pub(crate) fn prepare(
        &self,
        query: &SqlQuery,
        action: &str,
        target: Option<&TableInput>,
    ) -> SfResult<(String, Vec<TableInput>)> {
        self.prepare_in(query, action, target, Versions::Read)
    }

    /// [`Self::prepare`], with what an `AT` or a `BEFORE` in the query does.
    fn prepare_in(
        &self,
        query: &SqlQuery,
        action: &str,
        target: Option<&TableInput>,
        versions: Versions,
    ) -> SfResult<(String, Vec<TableInput>)> {
        let statement = query;
        let answered = self.with_answers(query, 0)?;
        let query = answered.as_ref().unwrap_or(query);
        let per_row = self.with_getnextval(query)?;
        let query = per_row.as_ref().unwrap_or(query);
        let sequenced = self.with_sequences(query, target);
        let query = sequenced.as_ref().unwrap_or(query);
        let expanded = self.with_views(query, action, target.map(|t| &t.name))?;
        // The trees of an expanded query can be deeper than this thread's stack holds.
        let depth = if expanded.is_some() {
            stack::STATEMENT
        } else {
            0
        };
        let query = expanded.as_ref().and_then(Expanded::query).unwrap_or(query);
        let mut asked = versions::Asked::new(versions);
        let current = self.with_versions(query, depth, action, &mut asked)?;
        let query = current.as_ref().and_then(Expanded::query).unwrap_or(query);
        let placed = self.with_argument_places(query, depth, action, target)?;
        let query = placed.as_ref().and_then(Expanded::query).unwrap_or(query);
        let called = self.with_functions(query, depth, action, target)?;
        let depth = if called.is_some() {
            stack::STATEMENT
        } else {
            depth
        };
        let query = called.as_ref().and_then(Expanded::query).unwrap_or(query);
        // Those of the views that functions read.
        let current = self.with_versions(query, depth, action, &mut asked)?;
        let query = current.as_ref().and_then(Expanded::query).unwrap_or(query);
        // Those that views and functions brought; the statement's own are answered.
        let brought = if expanded.is_some() || called.is_some() {
            self.with_answers(query, depth)?
        } else {
            None
        };
        let query = brought.as_ref().unwrap_or(query);
        // Sequences that views and functions read, by the session's names.
        let brought_calls = if expanded.is_some() || called.is_some() {
            self.with_sequences_on(query, target, depth)?
        } else {
            None
        };
        // A MERGE that inserts can read its source twice (`snowmock_sql`).
        if brought_calls.is_some() && action == "MERGE" {
            return Err(SfError::not_supported(
                "a MERGE with a sequence read by a view or a function",
            ));
        }
        let query = brought_calls.as_ref().unwrap_or(query);
        let mut names: Vec<(ObjName, [String; 3])> = Vec::new();
        let mut inputs: Vec<TableInput> = Vec::new();
        let mut streams: Vec<Full> = Vec::new();
        for name in Self::catalog_tables(query) {
            let input = if let Some(made_up) = self.made_up_input(&name, target) {
                made_up
            } else {
                let (d, s, t) = self.resolve_table(&name, action)?;
                let full = [d, s, t];
                if inputs.iter().any(|t| t.name == full) {
                    names.push((name, full));
                    continue;
                }
                if let Some(view) = self.metadata_view(&name, action)? {
                    view
                } else if let Some(target) = target.filter(|t| t.name == full) {
                    target.clone()
                } else {
                    match self.stream_input(statement, &full, action)? {
                        Some(stream) => {
                            streams.push(full);
                            stream
                        }
                        None => self.table_input(&name, action)?.1,
                    }
                }
            };
            names.push((name, input.name.clone()));
            if inputs.iter().all(|t| t.name != input.name) {
                inputs.push(input);
            }
        }
        if !streams.is_empty() {
            let is = |name: &ObjName| {
                let mut read = names.iter().filter(|(_, full)| streams.contains(full));
                read.any(|(written, _)| written == name)
            };
            let sample = on_stack(depth, || query.sample_of(&is))?;
            let place = || self.place_in(statement, &streams, action, true);
            sample.map_or(Ok(()), |what| Err(streams::sampled(what, place())))?;
        }
        let staged = self.with_staged(query, depth, &mut names, &mut inputs)?;
        let query = staged.as_ref().and_then(Expanded::query).unwrap_or(query);
        let pivoted = self.with_pivot_values(query, &names, &inputs, depth)?;
        let query = pivoted.as_ref().unwrap_or(query);
        let sql = self.engine_sql(query, &names, &inputs, depth)?;
        if let Some(error) = asked.failed {
            // What is wrong with the query itself comes first (recorded 2027-01-01).
            self.planned(&sql, inputs)?;
            return Err(error);
        }
        Ok((sql, inputs))
    }

    /// The table of a name that is none of the catalog's: the one that the statement
    /// changes as [`snowmock_sql::TARGET`], and the records of staged files, for the
    /// `INSERT` of a `COPY`.
    fn made_up_input(&self, name: &ObjName, target: Option<&TableInput>) -> Option<TableInput> {
        let is_target = matches!(name.0.as_slice(), [one] if one == snowmock_sql::TARGET);
        if let Some(target) = target.filter(|_| is_target) {
            return Some(numbered(target));
        }
        let versions = self.versions.borrow();
        if let Some(old) = versions.iter().find(|old| name.0 == old.input.name) {
            return Some(old.input.clone());
        }
        let held = self.held.borrow();
        let held = held.iter().find(|held| name.0 == held.input.name);
        held.map(|held| held.input.clone())
    }

    /// Where `statement` names one of `streams`, if it is known: with a
    /// `SAMPLE` behind it when `sampled`.
    fn place_in(
        &self,
        statement: &SqlQuery,
        streams: &[Full],
        action: &str,
        sampled: bool,
    ) -> Option<RelationPlace> {
        if !matches!(
            self.streams.reads.get(),
            streams::Reads::Yes | streams::Reads::Consumes
        ) {
            return None;
        }
        let is = |name: &ObjName| {
            let named = self.resolve_table(name, action);
            named.is_ok_and(|(d, s, t)| streams.contains(&[d, s, t]))
        };
        statement.place_of(&is, sampled)
    }

    /// The stream `full` for the engine, if no table has the name and a stream
    /// does. `statement` is the query as it was written.
    ///
    /// # Errors
    /// Those of [`streams::given`] and [`streams::input`]; `SNOWMOCK-0001` in a
    /// statement that writes and can't consume it. One that has to wait for
    /// another that consumes it fails too, and starts over
    /// ([`crate::consuming::Use::start_over`]).
    fn stream_input(
        &self,
        statement: &SqlQuery,
        full: &Full,
        action: &str,
    ) -> SfResult<Option<TableInput>> {
        let [d, s, t] = full;
        if self.store.table(d, s, t)?.is_some() {
            return Ok(None);
        }
        let Some(stream) = streams::find(self.store, full)? else {
            return Ok(None);
        };
        let place = self.place_in(statement, std::slice::from_ref(full), action, false);
        let given = match self.streams.reads.get() {
            streams::Reads::Yes | streams::Reads::Within => {
                streams::given(self.store, &stream, None, place)?
            }
            streams::Reads::No => {
                streams::given(self.store, &stream, None, place)?;
                return Err(SfError::not_supported(format!(
                    "reading stream {} in a statement that writes",
                    full.join(".")
                )));
            }
            streams::Reads::Consumes => {
                let id = self.take_stream(&stream)?;
                let until = self.streams.read_to(&id);
                let given = streams::given(self.store, &stream, until, place)?;
                self.streams.note(StreamRead {
                    stream: id,
                    from: given.from,
                    to: given.to,
                });
                given
            }
        };
        streams::input(full.clone(), given).map(Some)
    }

    /// The engine's SQL of `query`, whose tables `names` resolves to `inputs`.
    fn engine_sql(
        &self,
        query: &SqlQuery,
        names: &[(ObjName, [String; 3])],
        inputs: &[TableInput],
        depth: usize,
    ) -> SfResult<String> {
        // Also what a data change calls the tables it changes and merges, which
        // the engine knows by other names: their full names are theirs still.
        let mut names = names.to_vec();
        for (written, _) in query.short_names() {
            if let Ok((d, s, t)) = self.resolve_table(written, "SELECT") {
                names.push((written.clone(), [d, s, t]));
            }
        }
        let resolve = |name: &ObjName| {
            names
                .iter()
                .find(|(n, _)| n == name)
                .map_or_else(|| name.clone(), |(_, full)| ObjName(full.to_vec()))
        };
        let columns = |full: &[String]| {
            inputs
                .iter()
                .find(|t| t.name.as_slice() == full)
                .map(|t| t.columns.iter().map(|c| c.name.clone()).collect())
        };
        let widest = inputs.iter().map(|t| t.columns.len()).max();
        let short = on_stack(depth, || {
            query.render_short(&resolve, &columns, widest.unwrap_or(0))
        })??;
        let sql = if let Some(sql) = short {
            sql
        } else {
            // A short text becomes a large one, whose trees need a turn and a stack that the
            // text didn't tell. Nothing large is held while this waits.
            self.take_turn()?;
            on_own_stack(stack::STATEMENT, || {
                query.render_checked(&resolve, &columns)
            })??
        };
        Ok(sql)
    }

    /// `query` with the values of its `PIVOT`s over `ANY` and over a subquery,
    /// read from the data now: from the tables that the statement itself reads,
    /// in the versions that it reads.
    #[inline(never)]
    fn with_pivot_values(
        &self,
        query: &SqlQuery,
        names: &[(ObjName, [String; 3])],
        inputs: &[TableInput],
        depth: usize,
    ) -> SfResult<Option<SqlQuery>> {
        let mut filled: Option<SqlQuery> = None;
        loop {
            let current = filled.as_ref().unwrap_or(query);
            let Some(values) = on_stack(depth, || current.pivot_values())?? else {
                return Ok(filled);
            };
            if values.probes {
                // The types of a function's arguments are asked for, which the
                // values don't change. What reads their columns is asked again.
                filled = Some(on_stack(depth, || {
                    current.with_pivot_values(&[Value::Null])
                })??);
                continue;
            }
            let sql = self.engine_sql(&values.query, names, inputs, depth)?;
            let planning = self.planning(stack_for(&sql, inputs));
            let time = self.statement_time();
            let result = self
                .engine
                .query_as(&sql, inputs.to_vec(), time, planning)?;
            if result.columns.len() != 1 {
                return Err(snowmock_sql::pivot_columns_error(result.columns.len()));
            }
            // A semi-structured value is a string here, which wouldn't be named so.
            let plain = |column: &ResultColumn| {
                !matches!(column.ty, SfType::Variant | SfType::Object | SfType::Array)
            };
            if !result.columns.iter().all(plain) {
                return Err(SfError::not_supported(
                    "PIVOT over ANY or a subquery of semi-structured values",
                ));
            }
            let mut found: Vec<Value> = result
                .rows
                .into_iter()
                .filter_map(|mut r| r.pop())
                .collect();
            if !values.ordered {
                // The column of a zero is named by the first one (recorded
                // 2026-12-27), which the sort would put behind a -0.0.
                first_zero_for_all(&mut found);
                found.sort_by(pivot_order);
                found.dedup_by(|a, b| one_value(a, b));
            }
            filled = Some(on_stack(depth, || current.with_pivot_values(&found))??);
        }
    }

    /// What the session answers to the context functions `query` calls.
    pub(crate) fn answers(&self, calls: &SessionCalls) -> SfResult<Answers> {
        let mut values = Vec::new();
        for f in &calls.functions {
            let value = crate::context::value(self.facts, self.context, self.store, *f)?;
            let text = match value {
                Value::Text(t) => Some(t),
                _ => None,
            };
            let ty = "VARCHAR(134217728)".to_string();
            values.push((*f, BindLiteral::Cast { text, ty }));
        }
        let roles = if calls.roles {
            let roles = crate::context::roles_in_use(self.context, self.store)?;
            roles.into_iter().collect()
        } else {
            Vec::new()
        };
        Ok((values, roles))
    }

    /// `query` with the context functions answered, `None` if it calls none.
    /// A view's are in it only when the view has been put in, so this is done
    /// after [`Self::with_views`]. `depth`: the stack its trees need.
    fn with_session(&self, query: &SqlQuery, depth: usize) -> SfResult<Option<SqlQuery>> {
        let Some(calls) = on_stack(depth, || query.session_calls())? else {
            return Ok(None);
        };
        let (values, roles) = self.answers(&calls)?;
        on_stack(depth, || query.with_session(&values, Some(&roles)))?.map(Some)
    }

    /// [`Self::with_session`] and [`Self::with_stream_checks`].
    fn with_answers(&self, query: &SqlQuery, depth: usize) -> SfResult<Option<SqlQuery>> {
        let answered = self.with_session(query, depth)?;
        let checked = self.with_stream_checks(answered.as_ref().unwrap_or(query), depth)?;
        Ok(checked.or(answered))
    }

    /// The query with `$name` and `GETVARIABLE('name')` replaced by the
    /// session's variables.
    fn with_variables(&self, query: &SqlQuery) -> SfResult<SqlQuery> {
        let query = query.with_variables(&|reference, at| match reference {
            VariableRef::GetComputed(arg) => {
                let name = self.constant_text(arg)?;
                Ok(crate::variables::get_literal(
                    self.variables,
                    name.as_deref(),
                ))
            }
            other => crate::variables::reference(self.variables, other, at),
        })?;
        // And the context functions, which the engine doesn't have either.
        Ok(self.with_session(&query, 0)?.unwrap_or(query))
    }

    /// The text `arg`, the argument of `GETVARIABLE`, computes: the engine
    /// evaluates it. `None` for NULL.
    fn constant_text(&self, arg: &str) -> SfResult<Option<String>> {
        let not_constant = |found: &str| {
            SfError::new(
                "001015",
                "22023",
                format!(
                    "SQL compilation error:\nargument 0 to function GETVARIABLE needs to be constant, found '{found}'"
                ),
            )
        };
        let result = self
            .engine
            .query(&format!("SELECT {arg}"), Vec::new(), self.statement_time())
            .map_err(|_| not_constant(arg))?;
        match result.rows.first().and_then(|row| row.first()) {
            Some(Value::Text(name)) => Ok(Some(name.clone())),
            Some(Value::Null) => Ok(None),
            _ => Err(not_constant(&format!("CAST({arg} AS VARCHAR(134217728))"))),
        }
    }

    /// Fills in placeholders from scalar binds.
    fn bound(&self, query: &SqlQuery) -> SfResult<SqlQuery> {
        self.bound_by(query, &|_, bind| bind_literal(bind, None))
    }

    /// [`Self::bound`] with `literal` for each bind.
    fn bound_by(
        &self,
        query: &SqlQuery,
        literal: &dyn Fn(usize, &Bind) -> SfResult<BindLiteral>,
    ) -> SfResult<SqlQuery> {
        let query = &self.with_variables(query)?;
        let bound = query.bind(&|pos, placeholder| {
            let bind = self
                .binds
                .get(&pos)
                .ok_or_else(|| placeholder.missing_bind())?;
            if bind.array.is_some() {
                return Err(SfError::not_supported(
                    "array binding outside INSERT ... VALUES",
                ));
            }
            literal(pos, bind)
        })?;
        self.with_results(bound)
    }

    /// A bulk `INSERT` as a query over its values (#1184, #1192): they are a
    /// table that lives as long as the returned guard. `None` where the list is
    /// anything else than one row of placeholders, each bound to an array of
    /// `TEXT`, or constants of which each column's are of one kind
    /// ([`one_kind`]), for columns that aren't semi-structured: then the engine
    /// gets the `VALUES` list.
    fn held_values(
        &self,
        table: &Table,
        positions: &[usize],
        source: &SqlQuery,
    ) -> SfResult<Option<(SqlQuery, Listed<'_>)>> {
        let semi_structured = positions.iter().any(|&p| {
            matches!(
                table.columns[p].ty,
                SfType::Variant | SfType::Object | SfType::Array
            )
        });
        if semi_structured {
            return Ok(None);
        }
        let mut columns: Vec<ColumnValues<'_>> = if let Some(binds) = source.placeholder_row() {
            let Some(columns) = self.text_arrays(&binds) else {
                return Ok(None);
            };
            columns
                .into_iter()
                .map(|values| ColumnValues::Texts(Cow::Borrowed(values)))
                .collect()
        } else {
            // Arrays that no placeholder uses still decide what the list
            // inserts, or that it is refused.
            if self.binds.values().any(|b| b.array.is_some()) {
                return Ok(None);
            }
            let Some(rows) = source.constant_rows() else {
                return Ok(None);
            };
            // What fails for these is left to the path that says how.
            if rows.iter().any(|row| row.len() != positions.len()) {
                return Ok(None);
            }
            let mut columns = Vec::with_capacity(positions.len());
            for (i, &p) in positions.iter().enumerate() {
                let cells = rows.iter().map(|row| row[i]);
                let ty = table.columns[p].ty;
                let hex = |cell: Constant<'_>| matches!(cell, Constant::Hex(_));
                let column = if matches!(ty, SfType::Binary { .. }) && cells.clone().any(hex) {
                    bytes(cells).map(ColumnValues::Bytes)
                } else {
                    one_kind(cells, ty).map(|t| ColumnValues::Texts(Cow::Owned(t)))
                };
                let Some(column) = column else {
                    return Ok(None);
                };
                columns.push(column);
            }
            columns
        };
        let count = columns.len();
        let rows = columns.first().map_or(0, ColumnValues::len);
        if rows == 0 {
            return Ok(None);
        }
        let held = columns.iter_mut().enumerate().map(|(i, values)| {
            let (ty, values) = match values {
                ColumnValues::Texts(texts) => (SfType::TEXT, HeldColumn::Texts(texts)),
                ColumnValues::Bytes(bytes) => {
                    let ty = SfType::Binary {
                        length: MAX_BINARY_LENGTH,
                    };
                    (ty, HeldColumn::Values(std::mem::take(bytes)))
                }
            };
            let column = ColumnSpec {
                id: 0,
                name: format!("$c{i}"),
                ty,
                nullable: true,
                fill: None,
            };
            (column, values)
        });
        let held = held.collect();
        let items: Vec<String> = (0..count).map(|i| format!("\"$c{i}\"")).collect();
        let sql = format!("SELECT {} FROM {}", items.join(", "), records_from(None));
        let Compiled::Query(query) = snowmock_sql::compile(&sql)? else {
            return Err(SfError::internal("the values of an INSERT are no query"));
        };
        let name = RECORDS.map(str::to_string);
        let held = self.engine.hold_columns(name, held, rows, self.now)?;
        let name = held.input.name.clone();
        self.held.borrow_mut().push(held);
        Ok(Some((
            query,
            Listed {
                held: &self.held,
                name,
            },
        )))
    }

    /// The arrays that the placeholders at `binds` stand for, if all are
    /// arrays of `TEXT`, and every array of the statement is as long as they
    /// are.
    fn text_arrays(&self, binds: &[usize]) -> Option<Vec<&[Option<String>]>> {
        let arrays = self.binds.values().filter_map(|b| b.array.as_ref());
        let mut lengths = arrays.map(Vec::len);
        let rows = lengths.next()?;
        if lengths.any(|n| n != rows) {
            return None;
        }
        binds
            .iter()
            .map(|position| {
                let bind = self.binds.get(position).filter(|b| b.is_text())?;
                bind.array.as_deref()
            })
            .collect()
    }

    /// Fills in an INSERT's placeholders: one row per element when the binds
    /// are arrays (bulk INSERT), otherwise as scalars.
    fn bound_rows(
        &self,
        source: &SqlQuery,
        semi_structured: &dyn Fn(usize) -> bool,
    ) -> SfResult<SqlQuery> {
        let source = &self.with_variables(source)?;
        let lengths: Vec<usize> = self
            .binds
            .values()
            .filter_map(|b| b.array.as_ref().map(Vec::len))
            .collect();
        let in_values = source.is_values();
        let real = self
            .binds
            .values()
            .any(|b| b.bind_type == "REAL" && b.typed.is_none());
        let kept = if real {
            source.placeholders_only_in(semi_structured)
        } else {
            BTreeSet::new()
        };
        let inserted = |pos, bind: &Bind, row, in_values| {
            let literal = cell_literal(bind, row, in_values)?;
            Ok(if kept.contains(&pos) {
                kept_float(bind, literal)
            } else {
                literal
            })
        };
        let Some(&rows) = lengths.first() else {
            return self.bound_by(source, &|pos, bind| inserted(pos, bind, None, in_values));
        };
        if lengths.iter().any(|&n| n != rows) {
            return Err(SfError::new(
                "002049",
                "42601",
                "SQL compilation error:\nArray bind variables must all have the same length.",
            ));
        }
        // As recorded (#1363): a query takes no array, and Snowflake says that its
        // first placeholder is not set.
        if !in_values {
            source.bind(&|_, placeholder| Err(placeholder.missing_bind()))?;
        }
        let bound = source.bind_rows(rows, &|row, pos, placeholder| {
            let bind = self.binds.get(&pos).ok_or_else(|| {
                // Staged records with fewer fields than the list has placeholders
                // are a file with too few columns (#1363). Only for a list of one
                // placeholder for each column is it known what the two counts are.
                let row = source.placeholder_row().unwrap_or_default();
                let in_turn = row.iter().copied().eq(1..=row.len());
                if in_turn && !row.is_empty() && self.binds.values().any(|b| b.staged) {
                    too_few_staged(self.binds.len(), row.len())
                } else {
                    placeholder.missing_bind()
                }
            })?;
            inserted(pos, bind, Some(row), true)
        })?;
        self.with_results(bound)
    }

    /// Fills in placeholders for a describe request: the binds that were
    /// sent (an array's first element), NULL for the rest. Only the result's
    /// shape is wanted, and drivers describe before they have values.
    pub(crate) fn described(&self, query: &SqlQuery) -> SfResult<SqlQuery> {
        let query = &self.with_variables(query)?;
        let in_values = query.is_values();
        let bound = query.bind(&|pos, _| {
            if let Some(bind) = self.binds.get(&pos) {
                return cell_literal(bind, bind.array.as_ref().map(|_| 0), in_values);
            }
            self.streams.lacks_bind.set(true);
            Ok(BindLiteral::Null)
        })?;
        self.with_results(bound)
    }

    /// When and where the statement runs, for the engine's current-time
    /// functions: its start time and the session's time zone and week parameters.
    pub(crate) fn statement_time(&self) -> StatementTime {
        StatementTime {
            start: self.now,
            time_zone: crate::time_zone(self.session_parameters),
            week_start: crate::week_start(self.session_parameters),
            week_of_year_policy: crate::week_of_year_policy(self.session_parameters),
            formats: crate::formats(self.session_parameters).for_texts(self.texts),
            numbers: self.numbers.clone(),
        }
    }

    /// Waits for a turn if the statement has none. For one whose text didn't tell that it is
    /// large, for example because it reads a long DEFAULT.
    pub(crate) fn take_turn(&self) -> SfResult<()> {
        let turn = match self.turn.take() {
            Some(turn) => turn,
            None => self.large.enter()?,
        };
        self.turn.set(Some(turn));
        Ok(())
    }

    /// How the engine is to run its SQL, which is all that is left of the statement by now:
    /// a large one is planned apart, and its turn ends when it takes long. `stack` is what
    /// it can need.
    pub(crate) fn planning(&self, stack: usize) -> Planning<impl FnOnce()> {
        if stack > stack::WORKER {
            // It fails only for a cancelled statement, which the engine stops too.
            let _ = self.take_turn();
        }
        let turn = self.turn.take();
        let apart = turn.is_some();
        self.turn.set(turn);
        Planning {
            stack,
            apart,
            if_long: || drop(self.turn.take()),
        }
    }

    /// The engine's SQL of a query and its tables.
    fn prepared(&self, query: &SqlQuery) -> SfResult<(String, Vec<TableInput>)> {
        self.prepare(&self.bound(query)?, "SELECT", None)
    }

    pub(crate) fn run_query(&self, query: SqlQuery) -> SfResult<Output> {
        let (sql, tables) = self.prepared(&query)?;
        drop(query);
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let result = self.engine.query_as(&sql, tables, time, planning)?;
        Ok(select_output(
            result.columns,
            result.rows,
            Some(result.scan),
        ))
    }

    /// `DESCRIBE TABLE` and `DESCRIBE VIEW`, which each take a table and a view
    /// (recorded 2026-12-26). `named` is what the statement calls it, for the
    /// error.
    pub(crate) fn describe_relation(&self, name: &ObjName, named: &str) -> SfResult<Output> {
        let action = format!("DESCRIBE {}", named.to_ascii_uppercase());
        if let Some(view) = self.own_view(name, &action)? {
            return Ok(Output::show(show::describe_own_view(view)));
        }
        let (d, s, t) = self.resolve_table(name, &action)?;
        if let Some(table) = self.store.table(&d, &s, &t)? {
            return Ok(Output::show(show::describe_table(self.store, &table)?));
        }
        let full = [d, s, t];
        let Some(view) = views::object(self.store, &full)? else {
            self.require_schema(&full[0], &full[1])?;
            return Err(SfError::new(
                "002003",
                "42S02",
                format!(
                    "SQL compilation error:\n{named} '{name}' does not exist or not authorized."
                ),
            ));
        };
        // Those of the `CREATE VIEW`, as Snowflake shows them also when the
        // query gives others now.
        let columns = match typed::view_columns(&view)? {
            Some(columns) => columns,
            None => self.view_columns(&view, &full)?,
        };
        Ok(Output::show(show::describe_columns(&columns)))
    }

    /// `DESCRIBE TABLE | VIEW … TYPE = STAGE`: the properties of a table's
    /// stage, which only a table has beside its location.
    pub(crate) fn describe_table_stage(&self, name: &ObjName, named: &str) -> SfResult<Output> {
        let action = format!("DESCRIBE {}", named.to_ascii_uppercase());
        if self.own_view(name, &action)?.is_some() {
            return Ok(Output::show(show::describe_table_stage(false)));
        }
        let (d, s, t) = self.resolve_table(name, &action)?;
        if self.store.table(&d, &s, &t)?.is_some() {
            return Ok(Output::show(show::describe_table_stage(true)));
        }
        let full = [d, s, t];
        if views::object(self.store, &full)?.is_some() {
            return Ok(Output::show(show::describe_table_stage(false)));
        }
        self.require_schema(&full[0], &full[1])?;
        Err(SfError::new(
            "002003",
            "42S02",
            format!("SQL compilation error:\n{named} '{name}' does not exist or not authorized."),
        ))
    }

    /// The names of the columns that the query of `view` gives, and the views
    /// with a `*` that it reads. `view` needs not be stored.
    ///
    /// # Errors
    /// What compiling and planning its query fails with.
    pub(crate) fn plan_view(
        &self,
        view: &CatalogObject,
        name: Full,
    ) -> SfResult<(Vec<String>, Starred)> {
        let (store, variables) = (self.store, self.variables);
        let expanded = on_stack(stack::STATEMENT, move || {
            let mut reader = Views {
                store,
                target: None,
                count: 0,
                variables,
                depth: 0,
                starred: Vec::new(),
            };
            let definition = reader.definition(view, &mut vec![name])?;
            let starred = std::mem::take(&mut reader.starred);
            Ok::<_, SfError>((Expanded::new(definition.query, stack::STATEMENT), starred))
        })??;
        let (expanded, starred) = expanded;
        let Some(query) = expanded.query() else {
            return Err(SfError::internal("a view without a query"));
        };
        let (sql, tables) = self.prepare_in(&self.bound(query)?, "SELECT", None, Versions::Now)?;
        let planning = self.planning(stack_for(&sql, &tables));
        let described = self
            .engine
            .describe_view(&sql, tables, self.statement_time(), planning)?;
        let names = described.into_iter().map(|column| column.name).collect();
        Ok((names, starred))
    }

    /// The columns of a view as its query gives them now.
    pub(crate) fn view_columns(
        &self,
        view: &CatalogObject,
        name: &Full,
    ) -> SfResult<Vec<ColumnDef>> {
        let quoted = name.each_ref().map(|part| part.replace('"', "\"\""));
        let Compiled::Query(query) =
            snowmock_sql::compile(&format!("SELECT * FROM \"{}\"", quoted.join("\".\"")))?
        else {
            return Err(SfError::internal("a view that is no query"));
        };
        let (sql, tables) = self.prepare_in(&self.bound(&query)?, "SELECT", None, Versions::Now)?;
        let planning = self.planning(stack_for(&sql, &tables));
        let described = self
            .engine
            .describe_view(&sql, tables, self.statement_time(), planning)?;
        let definition = view.definition.as_deref().unwrap_or_default();
        let mut comments = view_comments(definition)?.into_iter();
        Ok(described
            .into_iter()
            .map(|column| ColumnDef {
                nullable: column.nullable,
                comment: comments.next().flatten(),
                ..ColumnDef::new(column.name, stored_type(column.ty))
            })
            .collect())
    }

    /// `SET` from a query: the one row of `query` as `count` variables' types
    /// and values. Describing only plans the query and returns `None`.
    ///
    /// # Errors
    /// `002123` when the query has another number of columns, `090150` when
    /// it returns more than one row.
    pub(crate) fn set_values(
        &self,
        query: SqlQuery,
        count: usize,
        mode: crate::Mode,
    ) -> SfResult<Option<Vec<(Value, SfType)>>> {
        if mode == crate::Mode::Describe {
            let described = self.describe_query(&query)?;
            if described.columns.len() != count {
                return Err(snowmock_sql::variable_count_mismatch(
                    count,
                    described.columns.len(),
                ));
            }
            return Ok(None);
        }
        let (sql, tables) = self.prepared(&query)?;
        drop(query);
        let planning = self.planning(stack_for(&sql, &tables));
        let result = self
            .engine
            .query_as(&sql, tables, self.statement_time(), planning)?;
        if result.columns.len() != count {
            return Err(snowmock_sql::variable_count_mismatch(
                count,
                result.columns.len(),
            ));
        }
        let mut rows = result.rows.into_iter();
        let row = match (rows.next(), rows.next()) {
            (_, Some(_)) => return Err(single_row_error()),
            (Some(row), None) => row,
            // No rows make every variable NULL (recorded 2026-12-27).
            (None, None) => vec![Value::Null; count],
        };
        Ok(Some(
            row.into_iter()
                .zip(result.columns)
                .map(|(value, column)| crate::variables::stored(value, column.ty))
                .collect(),
        ))
    }

    /// The columns `query` would return, planned but not run.
    pub(crate) fn describe_query(&self, query: &SqlQuery) -> SfResult<Output> {
        self.describe_with(query, None)
    }

    /// [`Self::describe_query`] for a statement that changes `target`, which is
    /// loaded already.
    /// The columns of a query and the tables it reads, from planning alone.
    pub(crate) fn described_with_tables(
        &self,
        query: &SqlQuery,
    ) -> SfResult<(Vec<snowmock_exec::ResultColumn>, Vec<TableInput>)> {
        let query = self.described(query)?;
        let (sql, tables) = self.prepare(&query, "SELECT", None)?;
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let columns = self
            .engine
            .describe_as(&sql, tables.clone(), time, planning)?;
        Ok((
            columns,
            tables.into_iter().map(|t| self.by_its_name(t)).collect(),
        ))
    }

    /// Has the engine plan `sql` without running it.
    pub(crate) fn planned(&self, sql: &str, tables: Vec<TableInput>) -> SfResult<()> {
        let planning = self.planning(stack_for(sql, &tables));
        let time = self.statement_time();
        self.engine.describe_as(sql, tables, time, planning)?;
        Ok(())
    }

    fn describe_with(&self, query: &SqlQuery, target: Option<&TableInput>) -> SfResult<Output> {
        let query = self.described(query)?;
        let (sql, tables) = self.prepare(&query, "SELECT", target)?;
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let columns = self.engine.describe_as(&sql, tables, time, planning)?;
        Ok(select_output(columns, Vec::new(), None))
    }

    /// The table an INSERT writes to.
    pub(crate) fn insert_target(&self, name: &ObjName) -> SfResult<(Table, TableInput)> {
        self.check_is_table(name, "INSERT")?;
        self.table_input(name, "INSERT").map_err(|e| {
            if e.code == "002003" {
                no_such_table(name)
            } else {
                e
            }
        })
    }

    /// An INSERT's result shape, after the checks compiling it does (the
    /// table and the named columns exist). Nothing is written.
    pub(crate) fn describe_insert(&self, table: &ObjName, columns: &[String]) -> SfResult<Output> {
        let (target, _) = self.insert_target(table)?;
        column_positions(&target, columns)?;
        Ok(Output {
            columns: vec![rows_inserted_column()],
            rows: Vec::new(),
            scan: None,
        })
    }

    /// `CREATE TABLE ... AS <query>`: the table gets the query's rows. Its
    /// columns are those of its list when that has types. Else they have the
    /// names and types that the query's result would report, and every one
    /// takes NULL, also where a `NOT NULL` column gives the values (recorded
    /// 2026-12-26).
    ///
    /// The query runs and its partitions are written before the catalog
    /// changes, so a query that fails leaves no table behind, and one that
    /// reads the table it replaces still finds the rows.
    ///
    /// # Errors
    /// `002002` when the table exists, `002026` when `names` are not as many
    /// as the query's columns, `002025` for a column name that repeats,
    /// `003001` in `INFORMATION_SCHEMA`, `001010` for a type that a column of
    /// the list doesn't take, those of [`Self::define`]; whatever the query
    /// fails with.
    #[allow(clippy::too_many_lines)] // one step after another, in Snowflake's order
    pub(crate) fn create_table_as(&self, ctas: Compiled, check_only: bool) -> SfResult<Output> {
        let Compiled::CreateTableAs {
            name,
            mode,
            kind,
            columns: names,
            definitions,
            untyped,
            constraints,
            comment,
            query,
        } = ctas
        else {
            return Err(SfError::internal("not a CREATE TABLE ... AS SELECT"));
        };
        let has_types = !definitions.is_empty();
        let (database, schema, name) = self.resolve_table(&name, "CREATE TABLE")?;
        if self.is_information_schema(&database, &schema)? {
            return Err(no_privileges("schema", &schema));
        }
        self.require_database(&database)?;
        self.require_stored_schema(&database, &schema)?;
        // Before the query is looked at.
        self.check_no_view(kind, [&database, &schema, &name])?;
        if self.has_table_of(kind, (&database, &schema, &name))? {
            match mode {
                CreateMode::Fail => return Err(already_exists(&name)),
                CreateMode::IfNotExists => {
                    return Ok(Self::created(Created::AlreadyExisted, "Table", &name));
                }
                CreateMode::Replace => {}
            }
        }
        let mut table = Table {
            database,
            schema,
            name,
            kind,
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            columns: definitions,
            constraints: Vec::new(),
            changed: Some(self.changed()),
            settings: snowmock_catalog::TableSettings::default(),
        };
        // A wrong default or key is found before the query is even read
        // (recorded 2026-12-26). What they refer to can change meanwhile, so
        // they are resolved again below.
        // Not while a name still waits for its type from the query.
        if has_types && untyped.is_empty() {
            let _alone = sequence::hold();
            self.define(&mut table.clone(), constraints.clone())?;
        }
        // A description has no values for its binds, as that of a query.
        let (sql, tables) = if check_only {
            let query = self.described(&query)?;
            self.prepare(&query, "SELECT", None)?
        } else {
            self.prepared(&query)?
        };
        let constants = query.string_constants();
        drop(query);
        let planning = self.planning(stack_for(&sql, &tables));
        let described =
            self.engine
                .describe_as(&sql, tables.clone(), self.statement_time(), planning)?;
        if !names.is_empty() && names.len() != described.len() {
            return Err(SfError::new(
                "002026",
                "42601",
                "SQL compilation error:\nInvalid column definition list",
            ));
        }
        if has_types {
            type_untyped(&mut table.columns, described, &untyped);
        } else {
            table.columns = named_columns(described, &names)?;
        }
        // Against the new columns, before the query runs.
        self.set_options(&mut table)?;
        // Now, not when the catalog stores it: the partitions carry the ids.
        table.assign_column_ids();
        let full = [&table.database, &table.schema, &table.name].map(Clone::clone);
        let target = TableInput {
            name: full.clone(),
            columns: spec(&table),
            partitions: Vec::new(),
        };
        let positions = (0..table.columns.len()).collect();
        let target = Target {
            defines: has_types,
            lengths_of_query: !has_types,
            constants: if has_types { constants } else { Vec::new() },
            plan_only: check_only,
            ..written_table(&target)
        };
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let inserted = self
            .engine
            .insert_as(target, positions, &sql, tables, time, planning)?;
        if check_only {
            let _alone = sequence::hold();
            self.define(&mut table, constraints)?;
            return Ok(Self::created(Created::AlreadyExisted, "Table", &full[2]));
        }
        let parts = self.catalog_partitions(inserted.partitions);
        #[cfg(test)]
        replaced_tests::meanwhile(&table.name);
        // Not while the query runs, which can take values of a sequence. No
        // other DDL may write back what it has read of the replaced table.
        let _alone = sequence::hold();
        // Something else can have taken the name in between.
        self.check_no_view(kind, [&full[0], &full[1], &full[2]])?;
        self.define(&mut table, constraints)?;
        // What a temporary table can fail with, before the offset of a stream
        // moves; nobody changes that in between.
        let _writes = Writes::hold()?;
        self.require_database(&full[0])?;
        self.require_stored_schema(&full[0], &full[1])?;
        // When another session made the table in between, nothing changes.
        let mut created = Created::AlreadyExisted;
        let first = table.kind == TableKind::Temporary;
        self.consuming(&[table.created_on], first, || {
            created = self.store.create_filled_table(table, mode, parts)?;
            Ok(created != Created::AlreadyExisted)
        })?;
        Ok(Self::created(created, "Table", &full[2]))
    }

    pub(crate) fn run_insert(
        &self,
        table: &ObjName,
        columns: &[String],
        source: SqlQuery,
    ) -> SfResult<Output> {
        self.insert(
            self.insert_target(table)?,
            columns,
            source,
            &Rows::Add(Vec::new(), None),
        )
    }

    /// The `INSERT` of a `COPY`, which has read `table` before its files. The
    /// table remembers `loads`.
    pub(crate) fn insert_copied(
        &self,
        table: &Table,
        columns: &[String],
        source: SqlQuery,
        (loads, unseen): (Vec<LoadedFile>, Option<&Unseen>),
    ) -> SfResult<()> {
        let name = [&table.database, &table.schema, &table.name].map(Clone::clone);
        if let Some(found) = self.read_again(table, &name, |name| self.insert_target(name))? {
            self.insert(found, columns, source, &Rows::Add(loads, unseen))?;
        }
        Ok(())
    }

    /// Reads `table` anew for a statement that has read it before. `None` when
    /// it is gone. For the engine it keeps `called`, the name that the
    /// statement's text has, also when it was renamed.
    fn read_again(
        &self,
        table: &Table,
        called: &[String; 3],
        read: impl FnOnce(&ObjName) -> SfResult<(Table, TableInput)>,
    ) -> SfResult<Option<(Table, TableInput)>> {
        self.if_still_there(table, |(d, s, t)| {
            let (table, mut input) = read(&ObjName([d, s, t].map(String::from).to_vec()))?;
            input.name.clone_from(called);
            Ok((table, input))
        })
    }

    /// The name that `table`, which the statement has read, has now. `None`
    /// when it is gone, also when another one has its name.
    pub(crate) fn name_now(&self, table: &Table) -> SfResult<Option<[String; 3]>> {
        let name = (&*table.database, &*table.schema, &*table.name);
        if let Some(now) = sequence::table_now(self.store, name, table.created_on)? {
            return Ok(Some([now.database, now.schema, now.name]));
        }
        // It can have got the name of a temporary table of this session.
        for database in self.store.databases()? {
            let hidden = self.store.hidden_tables(&database.name)?;
            if hidden.iter().any(|(t, _)| t.created_on == table.created_on) {
                return Err(SfError::not_supported(
                    "writing to a table that was renamed to the name of a temporary table meanwhile",
                ));
            }
        }
        Ok(None)
    }

    /// Lets this statement alone change `found`, until the guard is dropped,
    /// and reads the table anew if another one had it meanwhile. The
    /// statement's turn as a large one ends while it waits: the statement it
    /// waits for can need one.
    fn hold_table(
        &self,
        found: (Table, TableInput),
        read: impl FnOnce(&ObjName) -> SfResult<(Table, TableInput)>,
    ) -> SfResult<((Table, TableInput), TableWrites)> {
        let turn = self.turn.take();
        let had_turn = turn.is_some();
        drop(turn);
        let (held, waited) = TableWrites::hold(self.large, found.0.created_on)?;
        if had_turn {
            self.take_turn()?;
        }
        // It can also have changed between the read and now.
        let name = &found.0;
        let current = self
            .store
            .partitions((&name.database, &name.schema, &name.name))?;
        let stale = waited
            || !current
                .iter()
                .map(|p| &p.path)
                .eq(found.1.partitions.iter().map(|p| &p.path));
        // One that is gone by now is written to nowhere.
        let now = if stale {
            self.read_again(&found.0, &found.1.name, read)?
        } else {
            None
        };
        Ok((now.unwrap_or(found), held))
    }

    /// Writes `parts`, of which `added` hold new rows only, in place of the
    /// partitions with the paths `read`, and with `history` what that does to
    /// the load history, in one step; false
    /// when the table has others by now, and nothing is written. On the `last`
    /// attempt rows that were added meanwhile don't count: they stay, behind
    /// `parts`, as if the statement had run before they were added. Call it
    /// while no other session can write.
    fn replace_read(
        &self,
        name: (&str, &str, &str),
        read: Option<&[String]>,
        (mut parts, added): (Vec<PartitionMeta>, Added),
        last: bool,
        history: History,
    ) -> SfResult<bool> {
        let write = |expected, parts| {
            let partitions = Partitions::Replace {
                expected,
                parts,
                added,
            };
            self.store.write_table(name, partitions, history)
        };
        let Some(read) = read.filter(|_| last) else {
            return write(read, parts);
        };
        let current = self.store.partitions(name)?;
        let paths: Vec<String> = current.iter().map(|p| p.path.clone()).collect();
        if !read.iter().all(|path| paths.contains(path)) {
            return Ok(false);
        }
        parts.extend(current.into_iter().filter(|p| !read.contains(&p.path)));
        write(Some(&paths), parts)
    }

    /// Runs `write` for `table`, which the statement has read, by the name that
    /// it has now, while no other session changes a table. `None`, and nothing
    /// is written, when the table is gone. On Snowflake the statement succeeds
    /// then, and what it wrote is in the table that was dropped or replaced
    /// (recorded 2026-12-26, #515).
    pub(crate) fn if_still_there<T>(
        &self,
        table: &Table,
        write: impl FnOnce((&str, &str, &str)) -> SfResult<T>,
    ) -> SfResult<Option<T>> {
        #[cfg(test)]
        replaced_tests::meanwhile(&table.name);
        let _writes = Writes::hold()?;
        let name = self.name_now(table)?;
        name.map(|[d, s, t]| write((&d, &s, &t))).transpose()
    }

    /// `INSERT`: the engine writes the source's rows into new partitions,
    /// which the catalog appends to the table. With [`Rows::Replace`] they become
    /// the table's only ones instead, and its load history is emptied as by a
    /// `TRUNCATE`: the next version has the new rows alone. The source reads
    /// the version before it, and nothing changes when the engine can't write
    /// the new rows.
    ///
    /// An overwrite whose source reads the table itself starts again when
    /// another statement changed the table meanwhile, as an `UPDATE` does:
    /// its rows would else replace a change that they don't have.
    pub(crate) fn insert(
        &self,
        found: (Table, TableInput),
        columns: &[String],
        source: SqlQuery,
        how: &Rows,
    ) -> SfResult<Output> {
        let positions = column_positions(&found.0, columns)?;
        let (bound, held_rows) =
            if let Some((query, held)) = self.held_values(&found.0, &positions, &source)? {
                (query, Some(held))
            } else {
                let semi_structured = |column: usize| {
                    positions.get(column).is_some_and(|&p| {
                        matches!(
                            found.0.columns[p].ty,
                            SfType::Variant | SfType::Object | SfType::Array
                        )
                    })
                };
                (self.bound_rows(&source, &semi_structured)?, None)
            };
        drop(source);
        // Here, and not only in `prepare`: a VALUES list is written out again below.
        let bound = self.with_sequences(&bound, None).unwrap_or(bound);
        // Only a source that reads a table can have to be read again, and the
        // table that holds the values is not one.
        let reads = held_rows.is_none() && !bound.tables().is_empty();
        let again = (how.replace() && reads).then(|| bound.clone());
        let mut next = Some(bound);
        let mut found = found;
        let mut _held = None;
        if again.is_some() {
            let (now, held) = self.hold_table(found, |name| self.insert_target(name))?;
            (found, _held) = (now, Some(held));
        }
        for attempt in 1..=CHANGE_ATTEMPTS {
            let Some(bound) = next.take() else { break };
            let last = attempt == CHANGE_ATTEMPTS;
            let (written, mut done) = self.write_rows(&found, columns, bound, how, last)?;
            // The partition of the table that holds the values is not scanned
            // data.
            if held_rows.is_some() {
                done.scan = None;
            }
            if written {
                return Ok(done);
            }
            next.clone_from(&again);
            let now = self.read_again(&found.0, &found.1.name, |name| self.insert_target(name))?;
            let Some(now) = now else {
                // The rows are gone with the table that they were for.
                self.consuming(&[], false, || Ok(true))?;
                return Ok(done);
            };
            found = now;
        }
        Err(SfError::internal(format!(
            "INSERT OVERWRITE: table '{}' kept changing while the statement ran",
            found.0.name
        )))
    }

    /// Says that rows with the values taken from sequences are written from
    /// here on.
    fn keep_numbers(&self) {
        if let Some(numbers) = &self.numbers {
            numbers.keep();
        }
    }

    /// One attempt of [`Self::insert`]; false when the table changed under an
    /// overwrite that reads it. Then nothing was written.
    fn write_rows(
        &self,
        (target, input): &(Table, TableInput),
        columns: &[String],
        bound: SqlQuery,
        how: &Rows,
        last: bool,
    ) -> SfResult<(bool, Output)> {
        let mut positions = column_positions(target, columns)?;
        let source = self
            .with_defaults(&bound, target, &positions)?
            .unwrap_or(bound);
        // A VALUES list is written out again below, so its calls are replaced here.
        let called = if source.is_values() {
            self.with_functions(&source, 0, "INSERT", Some(input))?
        } else {
            None
        };
        let depth = called.as_ref().map_or(0, |_| stack::STATEMENT);
        let bound = called.as_ref().and_then(Expanded::query).unwrap_or(&source);
        let checked = self.with_stream_checks(bound, depth)?;
        let bound = checked.as_ref().unwrap_or(bound);
        let (mut sql, tables) = self.prepare(bound, "INSERT", Some(input))?;
        // The version that the source reads, if it reads the table.
        let read = (how.replace() && tables.iter().any(|t| t.name == input.name))
            .then(|| partition_paths(input));
        let semi_structured: Vec<Option<(String, SfType)>> = positions
            .iter()
            .map(|&p| {
                let column = &target.columns[p];
                matches!(column.ty, SfType::Variant | SfType::Object | SfType::Array)
                    .then(|| (column.name.clone(), column.ty))
            })
            .collect();
        // Snowflake converts each value of a VALUES list on its own.
        let name = written_table(input).table;
        let rows = |as_text| {
            on_stack(depth, || {
                bound.values_for_columns(&semi_structured, &name, as_text)
            })
        };
        let mut typed = match rows(true)? {
            Some(text_rows) => {
                let own = std::mem::replace(&mut sql, text_rows);
                let semi = semi_structured.iter().any(Option::is_some);
                Some(rows(false)?.filter(|_| semi).unwrap_or(own))
            }
            None => None,
        };
        // They can be large.
        drop((called, source));
        // Omitted columns with a DEFAULT get it, evaluated by the engine next to
        // the source rows.
        let defaults: Vec<(usize, String)> = target
            .columns
            .iter()
            .enumerate()
            .filter(|(i, _)| !positions.contains(i))
            .filter(|(_, c)| c.default.is_some() || c.identity.is_some())
            .map(|(i, c)| Ok((i, self.value_without_one(target, c)?)))
            .collect::<SfResult<_>>()?;
        if !defaults.is_empty() {
            let extra: Vec<String> = defaults
                .iter()
                .enumerate()
                .map(|(n, (_, e))| format!("{e} AS \"__DEFAULT_{n}\""))
                .collect();
            let extra = extra.join(", ");
            for sql in std::iter::once(&mut sql).chain(&mut typed) {
                *sql = format!("SELECT *, {extra} FROM ({sql}) AS \"__SOURCE\"");
            }
            positions.extend(defaults.iter().map(|(i, _)| *i));
        }
        let inserted = self.engine_insert(input, positions, (&sql, typed.as_deref()), tables)?;
        let parts = self.catalog_partitions(inserted.partitions);
        let added = Added::all(&parts);
        let write = |name: (&str, &str, &str)| {
            match how {
                Rows::Replace => {
                    self.keep_numbers();
                    let read = read.as_deref();
                    // Rows that are kept can be a COPY's, and the history that
                    // names its files is emptied below.
                    let last = last && self.store.loads(name)?.is_empty();
                    let empty = History::Replace(Vec::new());
                    if !self.replace_read(name, read, (parts, added), last, empty)? {
                        return Ok(false);
                    }
                }
                Rows::Add(loads, unseen) => {
                    // The COPY sees this and starts again.
                    if let Some(unseen) = unseen
                        && unseen.look(self.store, name)?
                    {
                        return Ok(true);
                    }
                    self.keep_numbers();
                    let history = History::Add(loads.clone());
                    let partitions = Partitions::Append { parts, added };
                    self.store.write_table(name, partitions, history)?;
                }
            }
            self.store.touch_table(name, self.now)?;
            Ok(true)
        };
        let written = self.write_consuming(target, write)?;
        let output = Output {
            columns: vec![rows_inserted_column()],
            rows: vec![vec![Value::Number {
                unscaled: i128::from(inserted.rows),
                scale: 0,
            }]],
            // INSERT ... VALUES reads no table.
            scan: (inserted.scan.partitions_total > 0).then_some(inserted.scan),
        };
        Ok((written, output))
    }

    /// The values of `source` that an INSERT of it into `columns` of `table`
    /// fails on, with their places among the columns and the rows' numbers,
    /// which are the last column of `source`. For a `COPY`.
    pub(crate) fn refused_by(
        &self,
        table: &Table,
        columns: &[String],
        source: &SqlQuery,
    ) -> SfResult<Vec<(usize, Refused)>> {
        let positions = column_positions(table, columns)?;
        // Nothing reads or writes the table.
        let input = TableInput {
            name: [&table.database, &table.schema, &table.name].map(Clone::clone),
            columns: spec(table),
            partitions: Vec::new(),
        };
        let bound = self.bound(source)?;
        let (sql, tables) = self.prepare(&bound, "INSERT", Some(&input))?;
        let planning = self.planning(stack_for(&sql, &tables));
        let time = self.statement_time();
        let target = written_table(&input);
        self.engine
            .refused_values(target, positions, &sql, tables, time, planning)
    }

    /// Has the engine write the rows of `sql` for `input`. `typed` is a
    /// `VALUES` list with its own types, where `sql` has it as text.
    fn engine_insert(
        &self,
        input: &TableInput,
        positions: Vec<usize>,
        (sql, typed): (&str, Option<&str>),
        tables: Vec<TableInput>,
    ) -> SfResult<Inserted> {
        // A field of a staged CSV file is read as bytes as a COPY does it
        // (recorded 2026-12-26).
        let mut time = self.statement_time();
        if let Some(texts) = crate::stage_exec::texts_of(&tables) {
            time.formats = time.formats.for_texts(texts);
        }
        let insert = |sql: &str, positions: Vec<usize>, tables: Vec<TableInput>| {
            let planning = self.planning(stack_for(sql, &tables));
            self.engine.insert_as(
                written_table(input),
                positions,
                sql,
                tables,
                time.clone(),
                planning,
            )
        };
        match typed {
            None => insert(sql, positions, tables),
            Some(typed) => insert(sql, positions.clone(), tables.clone()).map_err(|error| {
                // Snowflake's error depends on the type that the value has
                // before it becomes the column's: whether the column takes
                // that type, or why the value doesn't convert. Nothing else
                // counts, as the engine also fails on lists of mixed types.
                match insert(typed, positions, tables) {
                    Err(own)
                        if matches!(own.code.as_str(), "002023" | "001010")
                            || ((is_conversion(&error) || is_far_timestamp(&error))
                                && is_conversion(&own)) =>
                    {
                        own
                    }
                    _ => error,
                }
            }),
        }
    }

    /// What the engine wrote, as the catalog records it.
    fn catalog_partitions(&self, written: Vec<PartitionInfo>) -> Vec<PartitionMeta> {
        written
            .into_iter()
            .map(|p| PartitionMeta {
                path: p.path,
                row_count: p.row_count,
                bytes: p.bytes,
                created_on: self.now,
                columns: p
                    .columns
                    .into_iter()
                    .map(|c| ColumnStats {
                        id: c.id,
                        name: c.name,
                        min: c.min,
                        max: c.max,
                        null_count: c.null_count,
                    })
                    .collect(),
            })
            .collect()
    }

    /// `TRUNCATE [TABLE] [IF EXISTS]`: the table's next version has no
    /// partitions. The files of the old one stay in the store. The table's
    /// load history is emptied too, as on Snowflake, so that a `COPY` loads
    /// the same staged files again.
    pub(crate) fn run_truncate(&self, table: &ObjName, if_exists: bool) -> SfResult<Output> {
        if self.is_view(table, "TRUNCATE TABLE")? {
            return Err(SfError::new(
                "002203",
                "02000",
                "SQL compilation error: Object found is of type 'VIEW', not specified type 'TABLE'.",
            ));
        }
        let (d, s, t) = self.resolve_table(table, "TRUNCATE TABLE")?;
        let Some(found) = self.store.table(&d, &s, &t)? else {
            // IF EXISTS is about the table, not about its schema.
            let exists = if s == "INFORMATION_SCHEMA" {
                self.store.database(&d)?.is_some()
            } else {
                self.store.schema(&d, &s)?.is_some()
            };
            if !exists {
                return Err(does_not_exist("Schema", &format!("{d}.{s}")));
            }
            return if if_exists {
                Ok(Output::status(crate::catalog_exec::SUCCESS))
            } else {
                Err(no_such_table(table))
            };
        };
        self.if_still_there(&found, |name| {
            let none = Partitions::Replace {
                expected: None,
                parts: Vec::new(),
                added: Added::none(),
            };
            self.store
                .write_table(name, none, History::Replace(Vec::new()))?;
            self.store.touch_table(name, self.now)
        })?;
        Ok(Output::status(crate::catalog_exec::SUCCESS))
    }
}

/// What an `INSERT` does with its rows.
#[derive(Debug)]
pub(crate) enum Rows<'a> {
    /// Adds them, for a `COPY` with the files that they come from, unless one
    /// of those that must be new isn't by now.
    Add(Vec<LoadedFile>, Option<&'a Unseen>),
    /// `OVERWRITE`: they take the place of the table's.
    Replace,
}

impl Rows<'_> {
    const fn replace(&self) -> bool {
        matches!(self, Self::Replace)
    }
}

/// Gives each name of a list without a type the type of the query's column
/// (recorded 2026-12-27).
fn type_untyped(columns: &mut [ColumnDef], described: Vec<ResultColumn>, untyped: &[String]) {
    for (column, described) in columns.iter_mut().zip(described) {
        if untyped.contains(&column.name) {
            let comment = column.comment.take();
            *column = ColumnDef {
                comment,
                // A primary key of the table has set it already.
                nullable: column.nullable,
                ..ColumnDef::new(column.name.clone(), stored_type(described.ty))
            };
        }
    }
}

/// The columns of a `CREATE TABLE … AS SELECT` whose list has no types: those
/// of the query, by `names` if there are any.
fn named_columns(described: Vec<ResultColumn>, names: &[String]) -> SfResult<Vec<ColumnDef>> {
    let mut columns: Vec<ColumnDef> = Vec::with_capacity(described.len());
    for (i, column) in described.into_iter().enumerate() {
        let name = names.get(i).cloned().unwrap_or(column.name);
        if columns.iter().any(|c| c.name == name) {
            return Err(snowmock_sql::duplicate_column(&name));
        }
        columns.push(ColumnDef::new(name, stored_type(column.ty)));
    }
    Ok(columns)
}

/// The type of a table's column that gets the values of a query's column of
/// the type `ty`: no text and no binary is longer than a type without a
/// length, nor has it the length 0. A column of bare NULLs is one of text of
/// any length (all recorded 2026-12-26).
fn stored_type(ty: SfType) -> SfType {
    match ty {
        // Only NULLs have it; the empty string is a VARCHAR(1).
        SfType::Varchar { length: 0 } => SfType::TEXT,
        SfType::Varchar { length } => SfType::Varchar {
            length: length.min(MAX_VARCHAR_LENGTH),
        },
        SfType::Binary { length } => SfType::Binary {
            length: length.clamp(1, MAX_BINARY_LENGTH),
        },
        other => other,
    }
}

/// The version of a table that was read: the paths of its partitions.
fn partition_paths(input: &TableInput) -> Vec<String> {
    input.partitions.iter().map(|p| p.path.clone()).collect()
}

/// How often a statement that rewrites the table it reads starts again because the table changed
/// under it.
pub(crate) const CHANGE_ATTEMPTS: usize = 16;

/// The table of `input` for the engine to write to, with its name as
/// Snowflake's errors show it.
fn written_table(input: &TableInput) -> Target {
    Target {
        plan_only: false,
        table: input
            .name
            .iter()
            .map(|part| Ident::normalize(&format!("\"{}\"", part.replace('"', "\"\""))).to_string())
            .collect::<Vec<_>>()
            .join("."),
        columns: input.columns.clone(),
        defines: false,
        constants: Vec::new(),
        lengths_of_query: false,
    }
}

/// A row-returning statement's output.
fn select_output(
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<Value>>,
    scan: Option<ScanStats>,
) -> Output {
    Output {
        columns: columns
            .into_iter()
            .map(|c| Column {
                name: c.name,
                ty: c.ty,
                nullable: c.nullable,
            })
            .collect(),
        rows,
        scan,
    }
}

/// The type of the counts that a statement returns.
const COUNT: SfType = SfType::Number {
    precision: 19,
    scale: 0,
};

/// The one column an INSERT returns.
fn rows_inserted_column() -> Column {
    Column {
        name: "number of rows inserted".to_string(),
        ty: COUNT,
        nullable: false,
    }
}

/// The index in `target` of each column that a statement writes: those it
/// names, or all when it names none.
///
/// # Errors
/// `000904` for a column the table does not have, `002025` for one that is
/// named twice.
pub(crate) fn column_positions(target: &Table, columns: &[String]) -> SfResult<Vec<usize>> {
    if columns.is_empty() {
        return Ok((0..target.columns.len()).collect());
    }
    let mut positions = Vec::with_capacity(columns.len());
    for name in columns {
        let position = target
            .columns
            .iter()
            .position(|c| c.name == *name)
            .ok_or_else(|| {
                SfError::new(
                    "000904",
                    "42000",
                    format!(
                        "SQL compilation error: error line 0 at position 0\ninvalid identifier '{name}'"
                    ),
                )
            })?;
        if positions.contains(&position) {
            return Err(SfError::new(
                "002025",
                "42S21",
                format!("SQL compilation error:\nduplicate column name '{name}'"),
            ));
        }
        positions.push(position);
    }
    Ok(positions)
}

/// The key in [`view_memo`] of a view that was made with these columns.
pub(crate) fn memo_key(declared: &[ColumnDef], shape: &str) -> String {
    let names: Vec<&str> = declared.iter().map(|c| c.name.as_str()).collect();
    format!("{names:?}\n{shape}")
}
