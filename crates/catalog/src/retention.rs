//! `DATA_RETENTION_TIME_IN_DAYS` as it applies: an object without a value of
//! its own has that of what it is in (recorded 2026-12-27 for schemas and
//! tables). Time Travel reads within it, and the log of a table's changes is cleaned
//! behind it (ADR 0022). `UNDROP` has no period, but a table with 0 days can't be
//! restored.

use snowmock_core::SfResult;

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
    let inherited = match store.schema(&table.database, &table.schema)? {
        Some(schema) => of_schema(store.database(&table.database)?.as_ref(), &schema),
        None => DEFAULT_DAYS,
    };
    Ok(if table.kind == TableKind::Permanent {
        inherited
    } else {
        inherited.min(1)
    })
}
