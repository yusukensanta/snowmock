//! `DATA_RETENTION_TIME_IN_DAYS` as it applies: an object without a value of
//! its own has that of what it is in (recorded 2026-12-27 for schemas and
//! tables). Time Travel reads within it, and the log of a table's changes is cleaned
//! behind it (ADR 0022). `UNDROP` restores what was dropped within it, and a table that
//! had 0 days then can't be restored.

use snowmock_core::{SfResult, Timestamp};

use crate::history::Author;
use crate::{Database, MetadataStore, Schema, Table, TableKind};

/// What an object has when nothing above it says otherwise.
pub const DEFAULT_DAYS: u64 = 1;

/// The days of a database.
#[must_use]
pub fn of_database(database: &Database) -> u64 {
    database.retention_days.unwrap_or(DEFAULT_DAYS)
}

/// The days of a schema of `database`. A transient one inherits one day at most.
#[must_use]
pub fn of_schema(database: Option<&Database>, schema: &Schema) -> u64 {
    schema.retention_days.unwrap_or_else(|| {
        let inherited = database.map_or(DEFAULT_DAYS, of_database);
        if schema.transient {
            inherited.min(1)
        } else {
            inherited
        }
    })
}

/// The days of a table. A transient or temporary one inherits one day at most.
///
/// # Errors
/// Metadata store failures.
pub fn of_table(store: &dyn MetadataStore, table: &Table) -> SfResult<u64> {
    if let Some(days) = table.settings.retention_days {
        return Ok(days);
    }
    let schema = store.schema(&table.database, &table.schema)?;
    let database = store.database(&table.database)?;
    Ok(of_table_in(database.as_ref(), schema.as_ref(), table))
}

/// The days of a table of `schema`.
pub(crate) fn of_table_in(
    database: Option<&Database>,
    schema: Option<&Schema>,
    table: &Table,
) -> u64 {
    table.settings.retention_days.unwrap_or_else(|| {
        let inherited = schema.map_or(DEFAULT_DAYS, |schema| of_schema(database, schema));
        if table.kind == TableKind::Permanent {
            inherited
        } else {
            inherited.min(1)
        }
    })
}

/// Whether what was dropped at `dropped_on` and has `days` can't be restored any more.
/// One day is the least: what had 0 days when it was dropped isn't kept, and the other
/// can be restored when its days go to 0 afterwards (recorded). Without an author there
/// is no time, and no end.
pub(crate) fn is_over(dropped_on: Timestamp, days: u64) -> bool {
    const DAY: i128 = 86_400_000_000;
    Author::current().is_some_and(|author| {
        let age = i128::from(author.clock.now().as_micros()) - i128::from(dropped_on.as_micros());
        age > i128::from(days.max(1)) * DAY
    })
}
