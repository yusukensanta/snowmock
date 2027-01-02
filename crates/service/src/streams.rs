//! Reading a stream in a query (ADR 0020). An append-only stream on a table
//! reads the partitions of the table's log behind its offset, with the columns
//! that the table has now and three of its own.
//!
//! A statement that writes moves the offset too ([`crate::consuming`]). One that
//! isn't known to do that is refused: it would give the rows twice.

use snowmock_catalog::{
    CatalogObject, MetadataStore, ObjectKey, PartitionMeta, StreamId, StreamRows, Table,
};
use snowmock_core::Value;
use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult};
use snowmock_exec::{ColumnSpec, TableInput};
use snowmock_sql::{
    Compiled, ObjName, RelationPlace, Sampled, SqlQuery, StreamArgument, StreamCheck,
    no_stream_name, stream_name_not_constant,
};

use crate::Mode;
use crate::catalog_exec::CatalogExec;

use crate::data_exec::spec;
use crate::get_ddl_objects::referred;
use crate::views::{Full, within};

/// Whether a statement can read a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads {
    /// It isn't known what it does.
    No,
    /// It writes, and consumes what it reads.
    Consumes,
    /// It is a query.
    Yes,
    /// It has a query in it, whose places in the text aren't the statement's.
    Within,
}

impl Reads {
    /// A statement that writes nothing of what it reads leaves the offset where
    /// it is (recorded 2026-12-31).
    pub(crate) fn of(compiled: &Compiled) -> Self {
        match compiled {
            Compiled::Query(_) => Self::Yes,
            Compiled::CopyGrants(create) | Compiled::WithOptions(create, _) => Self::of(create),
            // It runs nothing, so it consumes nothing either (recorded).
            Compiled::Explain { statement, .. } if Self::of(statement) != Self::No => Self::Within,
            Compiled::Insert { .. }
            | Compiled::InsertOverwrite { .. }
            | Compiled::MultiInsert(_)
            // `UPDATE` and `DELETE` too.
            | Compiled::Merge(_)
            | Compiled::Unload(_)
            | Compiled::CreateTableAs { .. } => Self::Consumes,
            // `LIKE` takes the columns of a view, and no rows.
            Compiled::DescribeTable(_)
            | Compiled::DescribeObject { .. }
            | Compiled::CreateTableLike { .. } => Self::Within,
            Compiled::CreateObject { ty, .. } if matches!(ty.name, "VIEW" | "FUNCTION") => {
                Self::Within
            }
            _ => Self::No,
        }
    }

    /// One that is only described writes nothing.
    pub(crate) fn when(self, mode: Mode) -> Self {
        match (self, mode) {
            (Self::Consumes, Mode::Describe) => Self::Within,
            (reads, _) => reads,
        }
    }
}

/// The stream of a name that no table or view has.
pub(crate) fn find(store: &dyn MetadataStore, name: &Full) -> SfResult<Option<CatalogObject>> {
    let [database, schema, stream] = name;
    store.object(&ObjectKey {
        kind: "STREAM".to_string(),
        database: Some(database.clone()),
        schema: Some(schema.clone()),
        name: stream.clone(),
        signature: String::new(),
    })
}

/// What a stream gives.
pub(crate) struct Given {
    /// Its table as it is now.
    pub table: Table,
    pub parts: Vec<PartitionMeta>,
    /// The offset, and the position up to which it was read.
    pub from: u64,
    pub to: u64,
}

/// What a stream gives, up to the position `until` of the log. `place` is where
/// the statement names it.
///
/// # Errors
/// `091901` when its table is gone; `SNOWMOCK-0001` for a stream that can't be
/// read.
pub(crate) fn given(
    store: &dyn MetadataStore,
    stream: &CatalogObject,
    until: Option<u64>,
    place: Option<RelationPlace>,
) -> SfResult<Given> {
    // The table and its rows are two reads, and another statement can change or
    // rename the table in between: they have to belong together. What only rows
    // change of a table doesn't count.
    for _ in 0..100 {
        // Nothing is behind the start of the log, so this is cheap.
        let before = given_until(store, stream, Some(0), place)?;
        let after = given_until(store, stream, until, place)?;
        if let (Some(Given { table: before, .. }), Some(after)) = (before, after)
            && before.created_on == after.table.created_on
            && spec(&before) == spec(&after.table)
        {
            return Ok(after);
        }
    }
    Err(SfError::internal(
        "the table of a stream changes all the time",
    ))
}

/// The table of a stream as it is now, and what the stream gives up to the
/// position `until` of the log.
fn given_until(
    store: &dyn MetadataStore,
    stream: &CatalogObject,
    until: Option<u64>,
    place: Option<RelationPlace>,
) -> SfResult<Option<Given>> {
    let name = || {
        let key = &stream.key;
        let parts = [key.database.as_deref(), key.schema.as_deref()];
        let parts = parts.into_iter().flatten().chain([key.name.as_str()]);
        parts.collect::<Vec<_>>().join(".")
    };
    let refused = |why: String| Err(SfError::new("SNOWMOCK-0001", "0A000", why));
    match store.stream_rows(&stream.key, until, None)? {
        StreamRows::Gone => Err(gone(stream, place)?),
        StreamRows::NoOffset if is_readable(stream) => refused(format!(
            "stream {} has no place in the changes of its table. If v0.24.0 or an earlier version \
             made or altered it, create it again. A clone, and a stream on anything but a \
             permanent or transient table, can't be read",
            name()
        )),
        StreamRows::NoOffset => refused(format!(
            "snowmock keeps the definition of stream {} and can't read it: it reads append-only \
             streams on tables, without SHOW_INITIAL_ROWS, AT or BEFORE",
            name()
        )),
        StreamRows::Unlogged => refused(format!(
            "v0.24.0 or an earlier version changed the table of stream {}, and didn't note which \
             rows it added. Create the stream again",
            name()
        )),
        StreamRows::Since {
            table,
            parts,
            from,
            to,
        } => {
            // The source is the permanent table, also behind a temporary one.
            let [d, s, t] = &table;
            let now = match store.hidden_table(d, s, t)? {
                None => store.table(d, s, t)?,
                hidden => hidden,
            };
            Ok(now.map(|table| Given {
                table,
                parts,
                from,
                to,
            }))
        }
    }
}

/// The names of the columns that a stream gives, if it can be read.
pub(crate) fn columns(store: &dyn MetadataStore, name: &Full) -> Option<Vec<String>> {
    let stream = find(store, name).ok()??;
    let read = input(name.clone(), given(store, &stream, None, None).ok()?).ok()?;
    Some(read.columns.into_iter().map(|c| c.name).collect())
}

/// Whether `name` has nothing but the parts of a name and the points between
/// them: no space, comment or `;` (recorded).
pub(crate) fn is_plain_name(name: &str) -> bool {
    let mut quoted = false;
    let plain = name.chars().all(|c| {
        quoted ^= c == '"';
        quoted || c == '"' || c == '.' || c == '_' || c == '$' || c.is_alphanumeric()
    });
    plain && !quoted
}

/// Where an argument that isn't written as a name is evaluated.
#[derive(Debug, Clone, Copy)]
pub(crate) enum On {
    /// The engine's threads, as a query.
    Engine,
    /// For a caller that holds the lock of sequence values, which those threads
    /// can all be waiting for (#1629).
    ThisThread,
}

impl CatalogExec<'_> {
    /// `query` with each `SYSTEM$STREAM_HAS_DATA` answered; `None` when it has
    /// none. It only asks, so a statement that writes can call it too, and
    /// consumes nothing. `depth`: the stack that the query's trees need. The
    /// binds have to be in it.
    ///
    /// # Errors
    /// `001046` for another name than a stream's, `001015` for what isn't a
    /// constant, and those of [`given`].
    pub(crate) fn with_stream_checks(
        &self,
        query: &SqlQuery,
        depth: usize,
    ) -> SfResult<Option<SqlQuery>> {
        let asked = on_stack(depth, || query.stream_checks())??;
        if asked.is_empty() {
            return Ok(None);
        }
        let answers = self.answer_stream_checks(asked, On::Engine)?;
        on_stack(depth, || query.with_stream_checks(&answers)).map(Some)
    }

    pub(crate) fn answer_stream_checks(
        &self,
        asked: Vec<StreamCheck>,
        on: On,
    ) -> SfResult<Vec<(StreamCheck, bool)>> {
        let mut answers = Vec::with_capacity(asked.len());
        for check in asked {
            let name = match &check.argument {
                StreamArgument::Name(name) => name.clone(),
                StreamArgument::Expression(sql) => {
                    let found = if sql == "NULL" { "null" } else { sql };
                    let not_constant = || stream_name_not_constant(found);
                    let time = self.statement_time();
                    let select = format!("SELECT {sql}");
                    let result = match on {
                        On::Engine => self.engine.query(&select, Vec::new(), time),
                        On::ThisThread => self.engine.query_here(&select, time),
                    }
                    // A cancelled statement says so, whatever it was at.
                    .map_err(|_| {
                        let cancelled = snowmock_core::cancel::current().check().err();
                        cancelled.unwrap_or_else(not_constant)
                    })?;
                    match result.rows.first().and_then(|row| row.first()) {
                        Some(Value::Text(name)) => name.clone(),
                        // Only the shape of the result is asked for.
                        Some(Value::Null) if self.streams.lacks_bind.get() => {
                            answers.push((check, false));
                            continue;
                        }
                        _ => return Err(not_constant()),
                    }
                }
            };
            let answer = self.stream_has_data(&name, check.home.as_ref())?;
            answers.push((check, answer));
        }
        Ok(answers)
    }

    /// `home`: the database and the schema of the view that asks.
    fn stream_has_data(&self, name: &str, home: Option<&[String; 2]>) -> SfResult<bool> {
        let full = |written: &ObjName| {
            if let Some([d, s]) = home {
                return Some(within([d, s], written));
            }
            let (d, s, t) = self.resolve_table(written, "SELECT").ok()?;
            Some([d, s, t])
        };
        let full = is_plain_name(name)
            .then(|| snowmock_sql::stage::object_name(name).ok())
            .flatten()
            .and_then(|written| full(&written));
        let stream = match full {
            Some(full) => find(self.store, &full)?,
            None => None,
        };
        let Some(stream) = stream else {
            return Err(no_stream_name(&format!("'{name}'")));
        };
        let given = given(self.store, &stream, self.streams.end(), None).map_err(|e| {
            if e.code != "091901" {
                return e;
            }
            let message = e.message.trim_end_matches('.');
            let message = format!("{message}{ONLY_ASKED}");
            SfError::new(e.code, e.sqlstate, message)
        })?;
        let id = StreamId {
            key: stream.key,
            made: stream.created_on,
        };
        let has_rows = given.parts.iter().any(|p| p.row_count > 0);
        Ok(self.streams.gave_rows(&id).unwrap_or(has_rows))
    }
}

/// Whether the definition is that of an append-only stream on a table, which
/// is the kind that can be read.
fn is_readable(stream: &CatalogObject) -> bool {
    let source = stream.definition.as_deref();
    source
        .and_then(|definition| snowmock_sql::stream_source(definition).ok())
        .is_some_and(|s| s.kind == "table" && s.append_only && !s.initial_rows)
}

/// The end of `091901` from `SYSTEM$STREAM_HAS_DATA`: Snowflake leaves the
/// places in it empty (recorded).
pub(crate) const ONLY_ASKED: &str = " in line {3} position {4}.";

/// What only the message of [`gone`] has.
pub(crate) const GONE: &str = "dropped, cannot read from stream";

/// `091901`, with the name that the table had when the stream was made.
fn gone(stream: &CatalogObject, place: Option<RelationPlace>) -> SfResult<SfError> {
    let table = referred(stream)?.first().map(|name| name.join("."));
    let at = place.map_or_else(String::new, |at| {
        format!(" in line {} position {}", at.line, at.position)
    });
    Ok(SfError::new(
        "091901",
        "01000",
        format!(
            "Base table '{}' {GONE} '{}'{at}.",
            table.unwrap_or_default(),
            stream.key.name
        ),
    ))
}

/// `095212` for a `SAMPLE` of a stream. Snowflake fails for one of a subquery
/// or a view that reads a stream too, with an internal error.
pub(crate) fn sampled(what: Sampled, place: Option<RelationPlace>) -> SfError {
    if what == Sampled::Query {
        return SfError::not_supported(
            "SAMPLE of a query that reads a stream, or of a named query beside one that does,",
        );
    }
    let at = place.map_or_else(String::new, |at| {
        format!(" line {} at position {}:", at.line, at.position)
    });
    SfError::new(
        "095212",
        "0A000",
        format!(
            "SQL compilation error:{at}\nChange tracking is not supported on queries with a \
             SAMPLE or TABLESAMPLE clause."
        ),
    )
}

/// What the engine reads for the stream `name`, which gives `given`.
///
/// # Errors
/// `002025` when the table has a column with the name of
/// one of the stream's.
pub(crate) fn input(name: Full, given: Given) -> SfResult<TableInput> {
    let (table, partitions) = (given.table, given.parts);
    let mut columns = spec(&table);
    for column in &mut columns {
        // A row from before a `NOT NULL` column without a default: the table
        // was empty when it got the column.
        let lacks = |p: &PartitionMeta| {
            p.columns.iter().any(|c| c.id != 0) && p.columns.iter().all(|c| c.id != column.id)
        };
        column.nullable |= column.fill.is_none() && partitions.iter().any(lacks);
    }
    for own in snowmock_exec::stream_columns() {
        if columns.iter().any(|c: &ColumnSpec| c.name == own.name) {
            return Err(SfError::new(
                "002025",
                "42S21",
                format!(
                    "SQL compilation error:\nduplicate column name '{}'",
                    own.name
                ),
            ));
        }
        columns.push(own);
    }
    Ok(TableInput {
        name,
        columns,
        partitions,
    })
}
