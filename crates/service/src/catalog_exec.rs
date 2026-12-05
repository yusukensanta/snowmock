//! Runs catalog statements: DDL, USE, SHOW and DESCRIBE.
//!
//! These are metadata-only, so (as in Snowflake) the cloud services layer runs
//! them without a warehouse. Names arrive canonical from `snowmock-sql`; this
//! module resolves partial names against the session context and applies the
//! context side effects Snowflake has (for example, `CREATE DATABASE` makes the
//! new database current).

use snowmock_catalog::show::{self, Current, ShowColumn, ShowFilter, ShowResult};
use snowmock_catalog::{
    ColumnDef, CreateMode, Created, Database, MetadataStore, Schema, Table, TableKind,
    model::does_not_exist,
};
use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};
use snowmock_sql::{Compiled, DropKind, ObjName, ShowScope, TableChange, UseTarget};

use crate::{Column, SessionContext, StatementKind};

/// Every database gets this schema when it is created.
const PUBLIC: &str = "PUBLIC";

/// What a catalog statement produced.
pub(crate) struct Output {
    pub kind: StatementKind,
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
}

impl Output {
    /// A DDL result: one `status` column with one row.
    fn status(message: impl Into<String>) -> Self {
        Self {
            kind: StatementKind::Ddl,
            columns: vec![Column {
                name: "status".to_string(),
                ty: SfType::TEXT,
                nullable: true,
            }],
            rows: vec![vec![Value::text(message)]],
        }
    }

    fn show(result: ShowResult) -> Self {
        Self {
            kind: StatementKind::Select,
            columns: result.columns.iter().map(column).collect(),
            rows: result.rows,
        }
    }
}

fn column(c: &ShowColumn) -> Column {
    Column {
        name: c.name.to_string(),
        ty: c.ty,
        nullable: true,
    }
}

const SUCCESS: &str = "Statement executed successfully.";

/// Snowflake's error when an unqualified name needs a current database.
fn no_current_database(action: &str) -> SfError {
    SfError::new(
        "090105",
        "22000",
        format!(
            "Cannot perform {action}. This session does not have a current database. \
             Call 'USE DATABASE', or use a qualified name."
        ),
    )
}

/// Snowflake's error when an unqualified name needs a current schema.
fn no_current_schema(action: &str) -> SfError {
    SfError::new(
        "090106",
        "22000",
        format!(
            "Cannot perform {action}. This session does not have a current schema. \
             Call 'USE SCHEMA', or use a qualified name."
        ),
    )
}

/// Statement execution against the catalog for one session.
pub(crate) struct CatalogExec<'a> {
    pub store: &'a dyn MetadataStore,
    pub context: &'a mut SessionContext,
    pub now: Timestamp,
}

impl CatalogExec<'_> {
    fn current_database(&self, action: &str) -> SfResult<String> {
        self.context
            .database
            .clone()
            .ok_or_else(|| no_current_database(action))
    }

    /// `[db.]schema` → `(db, schema)`.
    fn resolve_schema(&self, name: &ObjName, action: &str) -> SfResult<(String, String)> {
        match name.0.as_slice() {
            [s] => Ok((self.current_database(action)?, s.clone())),
            [d, s] => Ok((d.clone(), s.clone())),
            _ => Err(SfError::internal("schema name with more than two parts")),
        }
    }

    /// `[[db.]schema.]table` → `(db, schema, table)`.
    fn resolve_table(&self, name: &ObjName, action: &str) -> SfResult<(String, String, String)> {
        match name.0.as_slice() {
            [t] => {
                let db = self.current_database(action)?;
                let schema = self
                    .context
                    .schema
                    .clone()
                    .ok_or_else(|| no_current_schema(action))?;
                Ok((db, schema, t.clone()))
            }
            [s, t] => Ok((self.current_database(action)?, s.clone(), t.clone())),
            [d, s, t] => Ok((d.clone(), s.clone(), t.clone())),
            _ => Err(SfError::internal("table name with more than three parts")),
        }
    }

    fn require_database(&self, name: &str) -> SfResult<()> {
        match self.store.database(name)? {
            Some(_) => Ok(()),
            None => Err(does_not_exist("Database", name)),
        }
    }

    fn require_schema(&self, db: &str, schema: &str) -> SfResult<()> {
        match self.store.schema(db, schema)? {
            Some(_) => Ok(()),
            None => Err(does_not_exist("Schema", &format!("{db}.{schema}"))),
        }
    }

    fn created(created: Created, kind: &str, name: &str) -> Output {
        match created {
            Created::New | Created::Replaced => {
                Output::status(format!("{kind} {name} successfully created."))
            }
            Created::AlreadyExisted => {
                Output::status(format!("{name} already exists, statement succeeded."))
            }
        }
    }

    /// Runs a compiled catalog statement. `ConstSelect` is not handled here.
    pub(crate) fn run(&mut self, compiled: Compiled) -> SfResult<Output> {
        match compiled {
            Compiled::ConstSelect(_) => Err(SfError::internal("constant SELECT sent to catalog")),
            Compiled::CreateDatabase {
                name,
                mode,
                transient,
                comment,
            } => self.create_database(name.last(), mode, transient, comment),
            Compiled::CreateSchema { name, mode } => self.create_schema(&name, mode),
            Compiled::CreateTable {
                name,
                mode,
                kind,
                columns,
                comment,
            } => self.create_table(&name, mode, kind, columns, comment),
            Compiled::Drop {
                kind,
                name,
                if_exists,
            } => self.drop(kind, &name, if_exists),
            Compiled::AlterTable {
                name,
                if_exists,
                changes,
            } => self.alter_table(&name, if_exists, changes),
            Compiled::Use(target) => self.use_(target),
            Compiled::ShowDatabases(filter) => {
                let current = self.current();
                Ok(Output::show(show::show_databases(
                    self.store, current, &filter,
                )?))
            }
            Compiled::ShowSchemas { scope, filter } => self.show_schemas(scope, &filter),
            Compiled::ShowTables { scope, filter } => self.show_tables(scope, &filter),
            Compiled::DescribeTable(name) => {
                let (d, s, t) = self.resolve_table(&name, "DESCRIBE TABLE")?;
                let table = self
                    .store
                    .table(&d, &s, &t)?
                    .ok_or_else(|| does_not_exist("Table", &name.to_string()))?;
                Ok(Output::show(show::describe_table(&table)))
            }
        }
    }

    fn create_table(
        &mut self,
        name: &ObjName,
        mode: CreateMode,
        kind: TableKind,
        columns: Vec<ColumnDef>,
        comment: Option<String>,
    ) -> SfResult<Output> {
        let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
        let table = Table {
            database,
            schema,
            name,
            kind,
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            columns,
        };
        let name = table.name.clone();
        let created = self.store.create_table(table, mode)?;
        Ok(Self::created(created, "Table", &name))
    }

    fn show_schemas(&self, scope: ShowScope, filter: &ShowFilter) -> SfResult<Output> {
        let database = match scope {
            ShowScope::Default => self.context.database.clone(),
            ShowScope::Account => None,
            ShowScope::CurrentDatabase => Some(self.current_database("SHOW SCHEMAS")?),
            ShowScope::Database(n) => Some(n.last().to_string()),
            ShowScope::CurrentSchema | ShowScope::Schema(_) => {
                return Err(SfError::not_supported("SHOW SCHEMAS IN SCHEMA"));
            }
        };
        if let Some(db) = &database {
            self.require_database(db)?;
        }
        Ok(Output::show(show::show_schemas(
            self.store,
            database.as_deref(),
            self.current(),
            filter,
        )?))
    }

    fn show_tables(&self, scope: ShowScope, filter: &ShowFilter) -> SfResult<Output> {
        let (database, schema) = match scope {
            ShowScope::Default => (self.context.database.clone(), None),
            ShowScope::Account => (None, None),
            ShowScope::CurrentDatabase => (Some(self.current_database("SHOW TABLES")?), None),
            ShowScope::Database(n) => (Some(n.last().to_string()), None),
            ShowScope::CurrentSchema => {
                let d = self.current_database("SHOW TABLES")?;
                let s = self
                    .context
                    .schema
                    .clone()
                    .ok_or_else(|| no_current_schema("SHOW TABLES"))?;
                (Some(d), Some(s))
            }
            ShowScope::Schema(n) => {
                let (d, s) = self.resolve_schema(&n, "SHOW TABLES")?;
                (Some(d), Some(s))
            }
        };
        match (&database, &schema) {
            (Some(d), Some(s)) => self.require_schema(d, s)?,
            (Some(d), None) => self.require_database(d)?,
            _ => {}
        }
        Ok(Output::show(show::show_tables(
            self.store,
            database.as_deref(),
            schema.as_deref(),
            filter,
        )?))
    }

    fn current(&self) -> Current<'_> {
        Current {
            database: self.context.database.as_deref(),
            schema: self.context.schema.as_deref(),
        }
    }

    fn create_database(
        &mut self,
        name: &str,
        mode: CreateMode,
        transient: bool,
        comment: Option<String>,
    ) -> SfResult<Output> {
        let db = Database {
            name: name.to_string(),
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            transient,
        };
        let created = self.store.create_database(db, mode)?;
        if created != Created::AlreadyExisted {
            self.store.create_schema(
                Schema {
                    database: name.to_string(),
                    name: PUBLIC.to_string(),
                    created_on: self.now,
                    owner: self.context.role.clone(),
                    comment: None,
                    transient,
                },
                CreateMode::IfNotExists,
            )?;
            // A new database becomes the session's current one, with PUBLIC.
            self.context.database = Some(name.to_string());
            self.context.schema = Some(PUBLIC.to_string());
        }
        Ok(Self::created(created, "Database", name))
    }

    fn create_schema(&mut self, name: &ObjName, mode: CreateMode) -> SfResult<Output> {
        let (database, schema) = self.resolve_schema(name, "CREATE SCHEMA")?;
        let transient = self
            .store
            .database(&database)?
            .ok_or_else(|| does_not_exist("Database", &database))?
            .transient;
        let created = self.store.create_schema(
            Schema {
                database: database.clone(),
                name: schema.clone(),
                created_on: self.now,
                owner: self.context.role.clone(),
                comment: None,
                transient,
            },
            mode,
        )?;
        if created != Created::AlreadyExisted {
            self.context.database = Some(database);
            self.context.schema = Some(schema.clone());
        }
        Ok(Self::created(created, "Schema", &schema))
    }

    fn drop(&mut self, kind: DropKind, name: &ObjName, if_exists: bool) -> SfResult<Output> {
        let (existed, label) = match kind {
            DropKind::Database => (self.store.drop_database(name.last())?, "Database"),
            DropKind::Schema => {
                let (d, s) = self.resolve_schema(name, "DROP SCHEMA")?;
                (self.store.drop_schema(&d, &s)?, "Schema")
            }
            DropKind::Table => {
                let (d, s, t) = self.resolve_table(name, "DROP TABLE")?;
                (self.store.drop_table(&d, &s, &t)?, "Table")
            }
        };
        let last = name.last();
        match (existed, if_exists) {
            (true, _) => Ok(Output::status(format!("{last} successfully dropped."))),
            (false, true) => Ok(Output::status(format!(
                "Drop statement executed successfully ({last} already dropped)."
            ))),
            (false, false) => Err(does_not_exist(label, &name.to_string())),
        }
    }

    fn alter_table(
        &mut self,
        name: &ObjName,
        if_exists: bool,
        changes: Vec<TableChange>,
    ) -> SfResult<Output> {
        let (d, s, t) = self.resolve_table(name, "ALTER TABLE")?;
        let Some(mut table) = self.store.table(&d, &s, &t)? else {
            return if if_exists {
                Ok(Output::status(SUCCESS))
            } else {
                Err(does_not_exist("Table", &name.to_string()))
            };
        };
        for change in changes {
            match change {
                TableChange::AddColumn {
                    column,
                    if_not_exists,
                } => {
                    if table.columns.iter().any(|c| c.name == column.name) {
                        if if_not_exists {
                            continue;
                        }
                        return Err(SfError::new(
                            "002002",
                            "42710",
                            format!(
                                "SQL compilation error:\ncolumn '{}' already exists",
                                column.name
                            ),
                        ));
                    }
                    table.columns.push(column);
                }
                TableChange::DropColumns { names, if_exists } => {
                    for col in names {
                        let before = table.columns.len();
                        table.columns.retain(|c| c.name != col);
                        if table.columns.len() == before && !if_exists {
                            return Err(SfError::new(
                                "000904",
                                "42000",
                                format!("SQL compilation error:\ninvalid identifier '{col}'"),
                            ));
                        }
                    }
                    if table.columns.is_empty() {
                        return Err(SfError::not_supported("dropping every column of a table"));
                    }
                }
                TableChange::RenameTo(new) => {
                    // An unqualified new name stays in the table's own schema.
                    let (new_db, new_schema, new_name) = match new.0.as_slice() {
                        [n] => (table.database.clone(), table.schema.clone(), n.clone()),
                        _ => self.resolve_table(&new, "ALTER TABLE")?,
                    };
                    table.database = new_db;
                    table.schema = new_schema;
                    table.name = new_name;
                }
            }
        }
        self.store.update_table((&d, &s, &t), table)?;
        Ok(Output::status(SUCCESS))
    }

    fn use_(&mut self, target: UseTarget) -> SfResult<Output> {
        match target {
            UseTarget::Database(n) => {
                let db = n.last().to_string();
                self.require_database(&db)?;
                let public = self.store.schema(&db, PUBLIC)?.is_some();
                self.context.database = Some(db);
                self.context.schema = public.then(|| PUBLIC.to_string());
            }
            UseTarget::Schema(n) => {
                let (d, s) = self.resolve_schema(&n, "USE SCHEMA")?;
                self.require_schema(&d, &s)?;
                self.context.database = Some(d);
                self.context.schema = Some(s);
            }
            // Warehouses and roles have no catalog objects yet (#19 / RBAC
            // milestone), so any name is accepted.
            UseTarget::Warehouse(n) => self.context.warehouse = Some(n.last().to_string()),
            UseTarget::Role(n) => self.context.role = n.last().to_string(),
        }
        Ok(Output::status(SUCCESS))
    }
}
