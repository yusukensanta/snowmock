//! Which DDL leaves an open transaction open (recorded on 2026-12-26): a
//! statement that fails when it is compiled, and a `CREATE` that finds its
//! object. Any other commits first, also a `DROP ... IF EXISTS` of nothing.

use snowmock_catalog::CreateMode;
use snowmock_core::SfResult;
use snowmock_sql::{Compiled, DropKind, ObjName};

use super::{CatalogExec, written_twice};
use crate::temporary::is_temporary;
use crate::views;

impl CatalogExec<'_> {
    /// Whether `compiled` is sure to change nothing, so that it needs no
    /// commit before it runs: it then answers or fails as it would have.
    /// Where this can't be told, `false`.
    pub(crate) fn changes_nothing(&self, compiled: &Compiled) -> bool {
        self.finds_no_work(compiled).unwrap_or(false)
    }

    fn finds_no_work(&self, compiled: &Compiled) -> SfResult<bool> {
        Ok(match compiled {
            Compiled::CreateDatabase { name, mode, .. } => {
                *mode != CreateMode::Replace && self.store.database(name.last())?.is_some()
            }
            Compiled::CreateSchema { name, mode, .. } => {
                let (database, schema) = self.resolve_schema(name, "CREATE SCHEMA")?;
                *mode != CreateMode::Replace && self.store.schema(&database, &schema)?.is_some()
            }
            // A name written twice fails, whatever stands (recorded 2026-12-30).
            // `CREATE OR ALTER` commits only where it changes a table: not
            // where it is refused or finds nothing to do (recorded 2026-12-30).
            Compiled::CreateTable {
                name,
                mode: CreateMode::Fail,
                kind,
                columns,
                constraints,
                comment,
                or_alter: true,
            } => {
                let definition = (columns.clone(), constraints.clone());
                match self.changes_to(name, *kind, definition, comment.as_deref()) {
                    Ok(changes) => changes.is_some_and(|c| c.is_empty()),
                    Err(_) => true,
                }
            }
            Compiled::CreateTable {
                name,
                mode,
                kind,
                columns,
                ..
            } => written_twice(columns).is_some() || self.table_stands(name, *mode, *kind)?,
            Compiled::CreateTableLike {
                name,
                mode,
                kind,
                source,
                ..
            } => self.table_stands(name, *mode, *kind)? || !self.is_there(source)?,
            Compiled::CreateTableAs {
                name,
                mode,
                kind,
                query,
                ..
            } => {
                self.table_stands(name, *mode, *kind)?
                    // What the query fails with before it reads a value.
                    || matches!(
                        self.describe_query(query),
                        Err(e) if ["000904", "002003", "002027", "002028"].contains(&e.code.as_str())
                    )
            }
            Compiled::CreateObject {
                ty,
                name,
                signature,
                mode,
                definition,
                ..
            } => {
                // A name written twice fails or keeps what stands.
                let definition = definition.as_deref().unwrap_or_default();
                if snowmock_sql::column_written_twice(ty.name, definition).is_some() {
                    return Ok(true);
                }
                let key = self.object_key(ty, name, signature.clone(), "CREATE")?;
                // A temporary view and a permanent one of its name are two.
                let temporary = match compiled {
                    Compiled::CreateObject { properties, .. } => is_temporary("VIEW", properties),
                    _ => false,
                };
                let there = || -> SfResult<bool> {
                    Ok(match (key.kind.as_str(), temporary) {
                        ("VIEW", false) => self.store.permanent_object(&key)?.is_some(),
                        ("VIEW", true) => {
                            let found = self.store.object(&key)?;
                            found.is_some_and(|view| is_temporary("VIEW", &view.properties))
                        }
                        _ => self.store.object(&key)?.is_some(),
                    })
                };
                *mode != CreateMode::Replace && there()?
            }
            Compiled::CloneObject(clone) => {
                let key = self.object_key(clone.ty, &clone.name, String::new(), "CREATE")?;
                clone.mode != CreateMode::Replace && self.store.object(&key)?.is_some()
            }
            Compiled::Drop {
                kind: DropKind::Table,
                name,
                if_exists: false,
            } => {
                let (database, schema, table) = self.resolve_table(name, "DROP TABLE")?;
                !self.is_there(name)?
                    && self
                        .dropped_as_table([&database, &schema, &table])?
                        .is_none()
            }
            Compiled::AlterTable {
                name,
                if_exists: false,
                ..
            } => !self.is_there(name)?,
            _ => false,
        })
    }

    /// Whether a `CREATE TABLE` of `name` leaves what is there: a table or,
    /// with any mode, a view.
    fn table_stands(
        &self,
        name: &ObjName,
        mode: CreateMode,
        kind: snowmock_catalog::TableKind,
    ) -> SfResult<bool> {
        let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
        Ok(self
            .check_no_view(kind, [&database, &schema, &name])
            .is_err()
            || (mode != CreateMode::Replace
                && self.has_table_of(kind, (&database, &schema, &name))?))
    }

    /// Whether `name` is a table or a view.
    fn is_there(&self, name: &ObjName) -> SfResult<bool> {
        let (database, schema, name) = self.resolve_table(name, "SELECT")?;
        Ok(self.store.table(&database, &schema, &name)?.is_some()
            || views::object(self.store, &[database, schema, name])?.is_some())
    }
}
