//! Reading a stream in a query (ADR 0020). An append-only stream on a table
//! reads the partitions of the table's log behind its offset, with the columns
//! that the table has now and three of its own.
//!
//! Only a statement that writes nothing can read one so far: one that writes
//! moves the offset on Snowflake, and reading without that would give the rows
//! twice.

use snowmock_catalog::{CatalogObject, MetadataStore, ObjectKey, PartitionMeta, StreamRows, Table};
use snowmock_core::{SfError, SfResult};
use snowmock_exec::{ColumnSpec, TableInput};
use snowmock_sql::{Compiled, RelationPlace, Sampled};

use crate::data_exec::spec;
use crate::get_ddl_objects::referred;
use crate::views::Full;

/// Whether a statement can read a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads {
    /// It writes, or it isn't known what it does.
    No,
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
            Compiled::Explain { statement, .. } if Self::of(statement) == Self::Yes => Self::Within,
            Compiled::DescribeTable(_) | Compiled::DescribeObject { .. } => Self::Within,
            Compiled::CreateObject { ty, .. } if matches!(ty.name, "VIEW" | "FUNCTION") => {
                Self::Within
            }
            _ => Self::No,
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

/// The table and the partitions that a stream gives. `place` is where the
/// statement names it.
///
/// # Errors
/// `091901` when its table is gone; `SNOWMOCK-0001` for a stream that can't be
/// read.
pub(crate) fn given(
    store: &dyn MetadataStore,
    stream: &CatalogObject,
    place: Option<RelationPlace>,
) -> SfResult<(Table, Vec<PartitionMeta>)> {
    let name = || {
        let key = &stream.key;
        let parts = [key.database.as_deref(), key.schema.as_deref()];
        let parts = parts.into_iter().flatten().chain([key.name.as_str()]);
        parts.collect::<Vec<_>>().join(".")
    };
    let refused = |why: String| Err(SfError::new("SNOWMOCK-0001", "0A000", why));
    // The table and its rows are two reads, and another statement can change or
    // rename the table in between: they have to belong together.
    let mut before: Option<Table> = None;
    for _ in 0..100 {
        match store.stream_rows(&stream.key, None)? {
            StreamRows::Gone => return Err(gone(stream, place)?),
            StreamRows::NoOffset => {
                return refused(if is_readable(stream) {
                    format!(
                        "stream {} has no place in the changes of its table: v0.24.0 or an \
                         earlier version made or altered it, or it is on a temporary table or a \
                         clone. On a permanent table, create it again",
                        name()
                    )
                } else {
                    format!(
                        "snowmock keeps the definition of stream {} and can't read it: it reads \
                         append-only streams on tables, without SHOW_INITIAL_ROWS, AT or BEFORE",
                        name()
                    )
                });
            }
            StreamRows::Unlogged => {
                return refused(format!(
                    "v0.24.0 or an earlier version changed the table of stream {}, and didn't \
                     note which rows it added. Create the stream again",
                    name()
                ));
            }
            StreamRows::Since { table, parts } => {
                // The source is the permanent table, also behind a temporary one.
                let [d, s, t] = &table;
                let now = match store.hidden_table(d, s, t)? {
                    None => store.table(d, s, t)?,
                    hidden => hidden,
                };
                match (now, before.take()) {
                    (Some(now), Some(was)) if now == was => return Ok((now, parts)),
                    (now, _) => before = now,
                }
            }
        }
    }
    Err(SfError::internal(
        "the table of a stream changes all the time",
    ))
}

/// The names of the columns that a stream gives, if it can be read.
pub(crate) fn columns(store: &dyn MetadataStore, name: &Full) -> Option<Vec<String>> {
    let stream = find(store, name).ok()??;
    let read = input(store, name.clone(), &stream, None).ok()?;
    Some(read.columns.into_iter().map(|c| c.name).collect())
}

/// Whether the definition is that of an append-only stream on a table, which
/// is the kind that can be read.
fn is_readable(stream: &CatalogObject) -> bool {
    let source = stream.definition.as_deref();
    source
        .and_then(|definition| snowmock_sql::stream_source(definition).ok())
        .is_some_and(|s| s.kind == "table" && s.append_only && !s.initial_rows)
}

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
            "Base table '{}' dropped, cannot read from stream '{}'{at}.",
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

/// What the engine reads for the stream `name`.
///
/// # Errors
/// Those of [`given`]; `002025` when the table has a column with the name of
/// one of the stream's.
pub(crate) fn input(
    store: &dyn MetadataStore,
    name: Full,
    stream: &CatalogObject,
    place: Option<RelationPlace>,
) -> SfResult<TableInput> {
    let (table, partitions) = given(store, stream, place)?;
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
