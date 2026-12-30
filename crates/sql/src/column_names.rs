//! `002044`: a written list can't name a column `"$1"`, which would read as a
//! place (#1335).
//!
//! Recorded on Snowflake 2026-12-30: a `$` with digits alone is refused in the
//! column list of a table, of `CREATE TABLE … AS SELECT` and of a view, and in
//! `ADD COLUMN`, before anything is looked up. `RENAME COLUMN` takes it, and so
//! does a column that is named by a query.

use snowmock_core::{SfError, SfResult};

use crate::{ColumnDef, Compiled, TableChange, generic};

/// Fails for the first name of a written list that is such a place.
pub(crate) fn check(compiled: &Compiled) -> SfResult<()> {
    let listed;
    let found = match compiled {
        Compiled::CreateTable { columns, .. } => first(names(columns)),
        Compiled::CreateTableAs {
            columns,
            definitions,
            untyped,
            ..
        } => first(columns.iter().chain(names(definitions)).chain(untyped)),
        Compiled::AlterTable { changes, .. } => {
            first(changes.iter().filter_map(|change| match change {
                TableChange::AddColumn { column, .. } => Some(&column.name),
                _ => None,
            }))
        }
        Compiled::CreateObject {
            ty,
            definition: Some(definition),
            ..
        } if ty.name == "VIEW" || ty.name == "MATERIALIZED VIEW" => {
            // A definition that can't be read fails where it is read.
            listed = generic::view_parts(definition).map_or_else(|_| Vec::new(), |p| p.0);
            first(listed.iter().map(|(name, _)| name))
        }
        _ => None,
    };
    match found {
        Some(name) => Err(SfError::new(
            "002044",
            "42601",
            format!("SQL compilation error:\nUnsupported column name '{name}'"),
        )),
        None => Ok(()),
    }
}

fn names(columns: &[ColumnDef]) -> impl Iterator<Item = &String> {
    columns.iter().map(|column| &column.name)
}

fn first<'a>(mut names: impl Iterator<Item = &'a String>) -> Option<&'a String> {
    names.find(|name| {
        name.strip_prefix('$')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    })
}
