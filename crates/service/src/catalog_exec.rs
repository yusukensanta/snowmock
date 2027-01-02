//! Runs catalog statements: DDL, USE, SHOW and DESCRIBE.
//!
//! These are metadata-only, so (as in Snowflake) the cloud services layer runs
//! them without a warehouse. Names arrive canonical from `snowmock-sql`; this
//! module resolves partial names against the session context and applies the
//! context side effects Snowflake has (for example, `CREATE DATABASE` makes the
//! new database current).

mod alter_column;
mod create_or_alter;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use snowmock_catalog::constraint::{self, Constraint, ConstraintKind, Renamed};
use snowmock_catalog::object_types::{self, ObjectType, Scope};
use snowmock_catalog::parameters::{self, ParamLevel};
use snowmock_catalog::show::{self, Current, ShowColumn, ShowFilter, ShowResult};
use snowmock_catalog::{
    CatalogObject, Changed, ColumnDef, CreateMode, Created, Database, MetadataStore, ObjectKey,
    PartitionMeta, Revoke, Schema, Table, TableKind, TableSettings, already_exists,
    model::does_not_exist,
};
use snowmock_catalog::{sequence, typed};
use snowmock_core::{Ident, SfError, SfResult, SfType, Timestamp, Value};
use snowmock_exec::ScanStats;
use snowmock_sql::{
    ClusterKey, ColumnComment, Compiled, DropKind, NewConstraint, NewKey, ObjName, ObjectAlter,
    ParamScope, SecondaryRoles, ShowScope, TableChange, TableOptions, TextAlter, UseTarget,
    altered_text, tag_columns,
};

use crate::data_exec::{Rows, no_such_table};
use crate::gate::{Lane, Turn};
use crate::get_ddl_objects::referred;
use crate::grant_exec::held_database_roles;
use crate::info_schema::{missing, no_privileges};
use crate::stage_exec::check_stage_change;
use crate::temporary::is_temporary;
use crate::{Column, SessionContext};

pub(crate) mod stream_source;
mod unchanged;
mod view_rules;
pub(crate) use view_rules::OF_OBJECT_AGG;

/// Every database gets this schema when it is created.
const PUBLIC: &str = "PUBLIC";

/// What a catalog statement produced.
pub(crate) struct Output {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// Partition pruning, for statements that read tables.
    pub scan: Option<ScanStats>,
}

impl Output {
    /// A DDL result: one `status` column with one row.
    pub(crate) fn status(message: impl Into<String>) -> Self {
        Self {
            columns: vec![Column {
                name: "status".to_string(),
                ty: SfType::TEXT,
                nullable: true,
            }],
            rows: vec![vec![Value::text(message)]],
            scan: None,
        }
    }

    pub(crate) fn show(result: ShowResult) -> Self {
        Self {
            columns: result.columns.iter().map(column).collect(),
            rows: result.rows,
            scan: None,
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

pub(crate) const SUCCESS: &str = "Statement executed successfully.";

/// The first name that repeats one before it.
fn written_twice(columns: &[ColumnDef]) -> Option<&str> {
    let mut seen = std::collections::HashSet::new();
    columns
        .iter()
        .map(|column| column.name.as_str())
        .find(|name| !seen.insert(*name))
}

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
    /// The session's temporary tables, which [`Self::store`] has too.
    pub temporary: &'a crate::temporary::Tables,
    pub engine: &'a snowmock_exec::Engine,
    /// Where the values that are taken from sequences are listed, for a `COPY`.
    pub numbers: Option<snowmock_exec::Numbers>,
    /// Bind variables sent with the statement, by position.
    pub binds: &'a std::collections::BTreeMap<usize, crate::Bind>,
    pub context: &'a mut SessionContext,
    /// What the context functions read beside it.
    pub facts: crate::context::Facts<'a>,
    /// Session-level parameter values (sent at login or set by `ALTER
    /// SESSION`), by upper-case name.
    pub session_parameters: &'a std::collections::BTreeMap<String, String>,
    /// What the texts are that it stores, for the `INSERT` of a `COPY`.
    pub texts: snowmock_exec::Texts,
    /// The session's variables, for `$name` inside queries.
    pub variables: &'a crate::variables::Variables,
    /// The statements before it, for `LAST_QUERY_ID` and `RESULT_SCAN`.
    pub history: crate::results::History<'a>,
    /// The statement's start time, from the service's clock. The engine's
    /// current-time functions return it too.
    pub now: Timestamp,
    /// Where large statements wait for their turn.
    pub large: &'a Lane,
    /// The turn of a large statement, until the evaluation of its plan is long.
    pub turn: Cell<Option<Turn<'a>>>,
    /// The rows of the `INFORMATION_SCHEMA` views the statement reads, kept
    /// until it ends (`info_schema.rs`).
    pub held: RefCell<Vec<snowmock_exec::HeldTable>>,
    /// The old versions of tables that it reads, by the names that they have in its
    /// queries.
    pub versions: RefCell<Vec<crate::data_exec::OldVersion>>,
    /// Where staged files are, for a query that reads them.
    pub staging: Option<crate::stage_exec::Staging<'a>>,
    /// Whether the statement's `CREATE` has `COPY GRANTS`.
    pub copy_grants: bool,
    /// The settings that the statement's `CREATE TABLE` gives.
    pub table_options: TableOptions,
    /// What the statement may do with streams.
    pub streams: crate::consuming::Use,
}

/// Whether an object is a role that can own things. A stored role with a system
/// role's name can't: what has that owner is the system role's, which exists
/// whatever happens to the stored one.
fn is_own_role(key: &ObjectKey) -> bool {
    key.kind == snowmock_catalog::grant::ROLE
        && !snowmock_governance::roles::SYSTEM_ROLES.contains(&key.name.as_str())
}

/// `002203`: the name belongs to an object of another type.
fn found_type(found: &str, named: &str) -> SfError {
    SfError::new(
        "002203",
        "02000",
        format!(
            "SQL compilation error: Object found is of type '{found}', not specified type '{named}'."
        ),
    )
}

/// The error of an `ALTER TABLE` that names a view, by its first change
/// (recorded 2026-12-26). `None` for a change whose error isn't modelled:
/// Snowflake renames the view.
fn of_a_view(change: &TableChange, view: &str) -> Option<SfError> {
    match change {
        TableChange::RenameColumn { .. } => Some(SfError::new(
            "001757",
            "42601",
            format!(
                "SQL compilation error:\nTable '{}' does not exist",
                shown(view)
            ),
        )),
        TableChange::AddColumn { .. }
        | TableChange::DropColumns { .. }
        | TableChange::SetComment(_)
        | TableChange::SetChangeTracking(_)
        | TableChange::SetSchemaEvolution(_)
        | TableChange::Nothing => Some(found_type("VIEW", "TABLE")),
        TableChange::CommentColumns(columns) if columns.iter().all(|c| c.at.is_none()) => {
            Some(found_type("VIEW", "TABLE"))
        }
        TableChange::CommentColumns(_)
        | TableChange::AlterColumns(_)
        | TableChange::AddConstraint(_)
        | TableChange::AlterConstraint { .. }
        | TableChange::DropConstraint(_) => Some(SfError::new(
            "001434",
            "42601",
            "SQL compilation error:\ncannot use ALTER TABLE on a view; use ALTER VIEW instead",
        )),
        TableChange::RenameConstraint { old, .. } => Some(constraint::no_constraint(old)),
        TableChange::RenameTo(_)
        | TableChange::ViewColumnComments(_)
        | TableChange::ClusterBy(_)
        | TableChange::DropClusteringKey
        | TableChange::Recluster { .. }
        | TableChange::SetRetention(_) => None,
    }
}

/// A canonical name as an error message writes it.
fn shown(name: &str) -> String {
    Ident::normalize(&format!("\"{}\"", name.replace('"', "\"\""))).to_string()
}

/// `ALTER TABLE … RENAME COLUMN` (recorded 2026-12-26). Returns the old name and
/// the new one, or `None` when `IF EXISTS` skips it.
fn rename_column(
    table: &mut Table,
    column: &ObjName,
    to: String,
    if_exists: bool,
) -> SfResult<Option<(String, String)>> {
    // A name before the column's must be the table's.
    let full = [&table.database, &table.schema, &table.name];
    let found = column.0.split_last().and_then(|(name, of)| {
        let ours = of.len() <= full.len() && full[full.len() - of.len()..].iter().copied().eq(of);
        table.columns.iter().position(|c| ours && c.name == *name)
    });
    let old = found.map(|at| table.columns[at].name.clone());
    if let Some(old) = &old
        && table.settings.cluster_columns.contains(old)
    {
        return Err(SfError::new(
            "003320",
            "42601",
            format!("Cannot rename column '{old}' which belongs to a clustering key\n"),
        ));
    }
    if old.is_none() && !if_exists {
        let written: Vec<String> = column.0.iter().map(|p| shown(p)).collect();
        return Err(SfError::new(
            "002001",
            "02000",
            format!(
                "SQL compilation error:\nObject '{}' does not exist or not authorized.",
                written.join(".")
            ),
        ));
    }
    // Also with `IF EXISTS` and no such column, and the column's own name.
    if table.columns.iter().any(|c| c.name == to) {
        return Err(already_exists(&format!(
            "{}.{}",
            shown(&table.name),
            shown(&to)
        )));
    }
    let (Some(at), Some(old)) = (found, old) else {
        return Ok(None);
    };
    table.columns[at].name.clone_from(&to);
    for constraint in &mut table.constraints {
        for name in constraint.columns.iter_mut().filter(|c| **c == old) {
            name.clone_from(&to);
        }
    }
    Ok(Some((old, to)))
}

/// A file from before column ids has its columns by name alone, so such a
/// column can't get another one.
fn check_stored_by_id(
    partitions: &[PartitionMeta],
    renamed: Option<&(String, String)>,
) -> SfResult<()> {
    let mut stored = partitions.iter().flat_map(|p| &p.columns);
    if renamed.is_some_and(|(old, _)| stored.any(|c| c.id == 0 && c.name == *old)) {
        return Err(SfError::not_supported(
            "RENAME COLUMN of a table with data written before columns had ids",
        ));
    }
    Ok(())
}

/// `ALTER TABLE … DROP COLUMN`. A key goes with any of its columns (recorded
/// 2026-12-25).
fn drop_columns(table: &mut Table, names: Vec<String>, if_exists: bool) -> SfResult<()> {
    let keyed = &table.settings.cluster_columns;
    if let Some(name) = names.iter().find(|n| keyed.contains(n)) {
        return Err(SfError::new(
            "003203",
            "42601",
            format!("Cannot drop column '{name}' which belongs to a clustering key"),
        ));
    }
    for col in names {
        let before = table.columns.len();
        table.columns.retain(|c| c.name != col);
        if table.columns.len() == before && !if_exists {
            return Err(SfError::new(
                "001431",
                "42601",
                format!("SQL compilation error:\ncolumn '{col}' does not exist"),
            ));
        }
        constraint::remove(table, |c| c.columns.contains(&col));
    }
    Ok(())
}

/// An `ALTER TABLE` of a setting that is only shown.
fn change_setting(table: &mut Table, change: TableChange) -> SfResult<()> {
    match change {
        TableChange::ClusterBy(key) => cluster_by(table, &key)?,
        TableChange::DropClusteringKey => {
            table.settings.cluster_by = None;
            table.settings.linear_written = false;
            table.settings.cluster_columns.clear();
            table.settings.recluster_suspended = false;
        }
        TableChange::Recluster { suspend } => {
            if table.settings.cluster_by.is_none() {
                return Err(not_clustered(&table.name));
            }
            table.settings.recluster_suspended = suspend;
        }
        TableChange::SetRetention(days) => {
            if let Some(days) = days {
                check_retention(table.kind, days)?;
            }
            table.settings.retention_days = days;
        }
        TableChange::SetSchemaEvolution(on) => table.settings.schema_evolution = on,
        TableChange::Nothing => {}
        _ => return Err(SfError::internal("not a change of a setting")),
    }
    Ok(())
}

/// Makes `key` the clustering key of `table`, if it can be one.
fn cluster_by(table: &mut Table, key: &ClusterKey) -> SfResult<()> {
    let column = |name: &str| table.columns.iter().find(|c| c.name == name);
    for snowmock_sql::KeyColumn {
        name,
        line,
        position,
        part,
    } in &key.columns
    {
        if column(name).is_none() && !part {
            return Err(SfError::new(
                "000904",
                "42000",
                format!(
                    "SQL compilation error: error line {line} at position {position}\ninvalid \
                     identifier '{name}'"
                ),
            ));
        }
    }
    if let Some(expr) = &key.invalid {
        return Err(SfError::new(
            "003215",
            "42601",
            format!("Invalid clustering key {expr}"),
        ));
    }
    for name in &key.plain {
        let ty = column(name).map(|c| c.ty.to_string()).unwrap_or_default();
        let ty = ty.split('(').next().unwrap_or_default();
        if ["VARIANT", "OBJECT", "ARRAY"].contains(&ty) {
            return Err(SfError::new(
                "003300",
                "42601",
                format!("Unsupported type '{ty}' for clustering keys"),
            ));
        }
    }
    table.settings.cluster_by = Some(key.text.clone());
    table.settings.linear_written = key.linear_written;
    let read: Vec<String> = key
        .columns
        .iter()
        .filter(|c| column(&c.name).is_some())
        .map(|c| c.name.clone())
        .collect();
    table.settings.cluster_columns = read;
    table.settings.recluster_suspended = false;
    Ok(())
}

fn not_clustered(table: &str) -> SfError {
    SfError::new(
        "003205",
        "42601",
        format!("Table '{table}' is not clustered"),
    )
}

/// What kind of table a clone of a `source` can be.
fn check_clone_kind(source: TableKind, clone: TableKind) -> SfResult<()> {
    let (code, message) = match (source, clone) {
        (TableKind::Temporary, TableKind::Permanent) => (
            "002119",
            "Temp table cannot be cloned to a permanent table; clone to a transient table instead.",
        ),
        (TableKind::Transient, TableKind::Permanent) => (
            "002120",
            "Transient object cannot be cloned to a permanent object.",
        ),
        _ => return Ok(()),
    };
    Err(SfError::new(
        code,
        "0A000",
        format!("SQL compilation error: {message}"),
    ))
}

/// The kind that the retention time of a database or a schema is checked as.
fn container_kind(transient: bool) -> TableKind {
    if transient {
        TableKind::Transient
    } else {
        TableKind::Permanent
    }
}

/// A transient or temporary table keeps at most one day, a permanent one at
/// most 90 (recorded 2026-12-26).
fn check_retention(kind: TableKind, days: u64) -> SfResult<()> {
    if kind != TableKind::Permanent && days > 1 {
        return Err(SfError::new(
            "001008",
            "22023",
            format!(
                "SQL compilation error:\ninvalid value [{days}] for parameter \
                 'DATA_RETENTION_TIME_IN_DAYS'"
            ),
        ));
    }
    if days > 90 {
        return Err(SfError::new(
            "001048",
            "22023",
            "SQL compilation error:\nExceeds maximum allowable retention time (90 day(s)).",
        ));
    }
    Ok(())
}

/// Drops the constraint `name`, or the primary key without one.
fn drop_constraint(table: &mut Table, name: Option<&str>) -> SfResult<()> {
    let found = constraint::remove(table, |c| match name {
        Some(name) => c.name == name,
        None => c.kind == ConstraintKind::PrimaryKey,
    });
    if found {
        Ok(())
    } else {
        Err(constraint::no_constraint(name.unwrap_or("primary key")))
    }
}

/// Sets the comments of columns. `if_exists` passes over a column that isn't there in
/// the forms whose error has no position.
fn comment_columns(
    table: &mut Table,
    comments: Vec<ColumnComment>,
    if_exists: bool,
) -> SfResult<()> {
    for new in comments {
        match table.columns.iter_mut().find(|c| c.name == new.column) {
            Some(column) => column.comment = new.comment,
            None if new.at.is_none() && if_exists => {}
            None => return Err(no_column_to_comment(&new)),
        }
    }
    Ok(())
}

/// The error of a comment for a column that the table doesn't have.
fn no_column_to_comment(new: &ColumnComment) -> SfError {
    let column = &new.column;
    match new.at {
        Some((line, position)) => SfError::new(
            "000904",
            "42000",
            format!(
                "SQL compilation error: error line {line} at position {position}\ninvalid \
                 identifier '{column}'"
            ),
        ),
        None => SfError::new(
            "002001",
            "02000",
            format!("SQL compilation error:\nObject '{column}' does not exist or not authorized."),
        ),
    }
}

impl CatalogExec<'_> {
    pub(crate) fn current_database(&self, action: &str) -> SfResult<String> {
        self.context
            .database
            .clone()
            .ok_or_else(|| no_current_database(action))
    }

    /// `[db.]schema` → `(db, schema)`.
    pub(crate) fn resolve_schema(
        &self,
        name: &ObjName,
        action: &str,
    ) -> SfResult<(String, String)> {
        match name.0.as_slice() {
            [s] => Ok((self.current_database(action)?, s.clone())),
            [d, s] => Ok((d.clone(), s.clone())),
            _ => Err(SfError::internal("schema name with more than two parts")),
        }
    }

    /// `[[db.]schema.]table` → `(db, schema, table)`.
    pub(crate) fn resolve_table(
        &self,
        name: &ObjName,
        action: &str,
    ) -> SfResult<(String, String, String)> {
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

    pub(crate) fn require_database(&self, name: &str) -> SfResult<()> {
        match self.store.database(name)? {
            Some(_) => Ok(()),
            None => Err(does_not_exist("Database", name)),
        }
    }

    /// The schema, or `INFORMATION_SCHEMA`, must exist.
    pub(crate) fn require_schema(&self, db: &str, schema: &str) -> SfResult<()> {
        if self.is_information_schema(db, schema)? {
            return Ok(());
        }
        self.require_stored_schema(db, schema)
    }

    /// The schema must exist, and not be `INFORMATION_SCHEMA`.
    pub(crate) fn require_stored_schema(&self, db: &str, schema: &str) -> SfResult<()> {
        match self.store.schema(db, schema)? {
            Some(_) => Ok(()),
            None => Err(does_not_exist("Schema", &format!("{db}.{schema}"))),
        }
    }

    pub(crate) fn created(created: Created, kind: &str, name: &str) -> Output {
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
    /// The result shape `compiled` would have, without changing anything: what
    /// a describe-only request (a driver preparing a statement) gets back.
    /// Reads (SHOW, DESCRIBE) run, minus their rows; queries are planned but
    /// not run; INSERT is checked; everything else, including any statement
    /// added later, reports its status column and never runs.
    pub(crate) fn describe(&mut self, compiled: Compiled) -> SfResult<Output> {
        let output = match compiled {
            Compiled::ConstSelect(_) => {
                return Err(SfError::internal("constant SELECT sent to catalog"));
            }
            Compiled::Query(query) => self.describe_query(&query)?,
            Compiled::Insert { table, columns, .. }
            | Compiled::InsertOverwrite { table, columns, .. } => {
                self.describe_insert(&table, &columns)?
            }
            Compiled::Merge(merge) => self.describe_merge(&merge)?,
            Compiled::MultiInsert(insert) => self.describe_multi_insert(&insert)?,
            read @ (Compiled::ShowDatabases(_)
            | Compiled::ShowSchemas { .. }
            | Compiled::ShowTables { .. }
            | Compiled::ShowRelations { .. }
            | Compiled::ShowColumns { .. }
            | Compiled::ShowKeys { .. }
            | Compiled::ShowTerse(_)
            | Compiled::ShowAsResource(_)
            | Compiled::ShowParameters { .. }
            | Compiled::ShowObjects { .. }
            | Compiled::DescribeTable(_)
            | Compiled::DescribeTableStage { .. }
            | Compiled::DescribeContainer { .. }
            | Compiled::DescribeObject { .. }) => self.run(read)?,
            _ => Output::status(String::new()),
        };
        Ok(Output {
            rows: Vec::new(),
            ..output
        })
    }

    #[allow(clippy::too_many_lines)] // one arm for each statement
    pub(crate) fn run(&mut self, compiled: Compiled) -> SfResult<Output> {
        if std::mem::take(&mut self.copy_grants) {
            return self.create_copying_grants(compiled);
        }
        match compiled {
            Compiled::ConstSelect(_) => Err(SfError::internal("constant SELECT sent to catalog")),
            Compiled::Explain { .. } => Err(SfError::internal("EXPLAIN sent to catalog")),
            Compiled::SetVariables(_)
            | Compiled::SetVariablesFromQuery { .. }
            | Compiled::UnsetVariables(_)
            | Compiled::ShowVariables(_)
            | Compiled::AlterSession(_) => Err(SfError::internal(
                "session variable statement sent to catalog",
            )),
            Compiled::Put(_)
            | Compiled::Get(_)
            | Compiled::List(_)
            | Compiled::Remove(_)
            | Compiled::CopyInto(_)
            | Compiled::Unload(_)
            | Compiled::InferSchema(_) => Err(SfError::internal("stage statement sent to catalog")),
            Compiled::WithOptions(..) => Err(SfError::internal("options not taken off")),
            // Taken off where statements are compiled.
            Compiled::CopyGrants(_) => Err(SfError::internal("COPY GRANTS not taken off")),
            Compiled::Grant(_) | Compiled::ShowGrants(_) => {
                Err(SfError::internal("grant statement sent to catalog"))
            }
            Compiled::CreateDatabase {
                name,
                mode,
                transient,
                comment,
                retention_days,
            } => self.create_database(name.last(), mode, transient, comment, retention_days),
            Compiled::CreateSchema {
                name,
                mode,
                transient,
                comment,
                retention_days,
            } => self.create_schema(&name, mode, transient, comment, retention_days),
            Compiled::SetRetention {
                name,
                schema,
                if_exists,
                days,
            } => self.set_retention(&name, schema, if_exists, days),
            Compiled::CloneSchema(clone) => self.clone_schema(clone),
            Compiled::CloneDatabase(clone) => self.clone_database(clone),
            table @ (Compiled::CreateTable { .. }
            | Compiled::CreateTableAs { .. }
            | Compiled::CreateTableLike { .. }
            | Compiled::CreateTableClone { .. }) => self.run_create_table(table, false),
            Compiled::Drop {
                kind,
                name,
                if_exists,
            } => self.drop(kind, &name, if_exists),
            Compiled::UndropTable(name) => self.undrop_table(&name),
            Compiled::UndropSchema(name) => self.undrop_schema(&name),
            Compiled::UndropDatabase(name) => self.undrop_database(name.last()),
            Compiled::AlterTable {
                name,
                if_exists,
                changes,
            } => self.alter_table(&name, if_exists, changes),
            Compiled::Use(target) => self.use_(target),
            // Ended and begun where statements are dispatched (`stage_exec::run`).
            Compiled::Begin | Compiled::EndTransaction { .. } => Ok(Output::status(SUCCESS)),
            Compiled::ShowDatabases(filter) => {
                let current = self.current();
                Ok(Output::show(show::show_databases(
                    self.store, current, &filter,
                )?))
            }
            Compiled::ShowSchemas { scope, filter } => self.show_schemas(scope, &filter),
            Compiled::ShowTables {
                history,
                scope,
                filter,
            } => self.show_tables(history, scope, &filter),
            Compiled::ShowRelations { scope, filter } => self.show_relations(scope, &filter),
            Compiled::ShowColumns { within, filter } => self.show_columns(within, &filter),
            Compiled::ShowKeys { keys, within } => self.show_keys(keys, within),
            Compiled::ShowTerse(shown) => self.show_terse(*shown),
            Compiled::ShowAsResource(shown) => self.show_as_resource(*shown),
            Compiled::ShowParameters { scope, filter } => self.show_parameters(scope, &filter),
            Compiled::Query(query) => self.run_query(query),
            Compiled::Insert {
                table,
                columns,
                source,
            } => self.run_insert(&table, &columns, source),
            Compiled::InsertOverwrite {
                table,
                columns,
                source,
            } => self.insert(
                self.insert_target(&table)?,
                &columns,
                source,
                &Rows::Replace,
            ),
            Compiled::Merge(merge) => self.run_merge(&merge),
            Compiled::MultiInsert(insert) => self.run_multi_insert(&insert),
            Compiled::Truncate { table, if_exists } => self.run_truncate(&table, if_exists),
            Compiled::CommentContainer {
                name,
                schema,
                if_exists,
                comment,
            } => self.comment_container(&name, schema, if_exists, &comment),
            Compiled::CloneObject(clone) => self.clone_object(*clone),
            generic @ (Compiled::CreateObject { .. }
            | Compiled::AlterObject { .. }
            | Compiled::DropObject { .. }
            | Compiled::UndropObject { .. }
            | Compiled::DescribeObject { .. }
            | Compiled::ShowObjects { .. }) => self.run_object(generic),
            Compiled::DescribeTable(name) => self.describe_relation(&name, "Table"),
            Compiled::DescribeTableStage { name, named } => self.describe_table_stage(&name, named),
            Compiled::DescribeContainer { schema, name } => self.describe_container(schema, name),
        }
    }

    /// `CREATE TABLE` in its four forms. With `check_only`, for `EXPLAIN`, it
    /// does all that can fail before a row is read, and creates nothing; its
    /// answer then says nothing.
    pub(crate) fn run_create_table(
        &mut self,
        compiled: Compiled,
        check_only: bool,
    ) -> SfResult<Output> {
        match compiled {
            Compiled::CreateTable {
                name,
                mode,
                kind,
                columns,
                constraints,
                comment,
                or_alter,
            } => {
                if or_alter
                    && mode == CreateMode::Fail
                    && !check_only
                    && let Some(altered) = self.alter_to(
                        &name,
                        kind,
                        (columns.clone(), constraints.clone()),
                        comment.as_deref(),
                    )?
                {
                    return Ok(altered);
                }
                self.create_table(
                    &name,
                    mode,
                    kind,
                    (columns, constraints),
                    comment,
                    check_only,
                )
            }
            ctas @ Compiled::CreateTableAs { .. } => self.create_table_as(ctas, check_only),
            Compiled::CreateTableLike {
                name,
                mode,
                kind,
                comment,
                source,
            } => self.create_table_like(&name, mode, kind, comment, &source, check_only),
            Compiled::CreateTableClone {
                name,
                mode,
                kind,
                comment,
                source,
                version,
            } => self.create_table_clone(
                &name,
                mode,
                kind,
                comment,
                (&source, version.as_deref()),
                check_only,
            ),
            _ => Err(SfError::internal("not a CREATE TABLE")),
        }
    }

    /// What a statement that creates or alters a table leaves on it.
    pub(crate) fn changed(&self) -> Changed {
        Changed {
            altered_on: self.now,
            ddl_on: self.now,
            ddl_by: Some(self.context.user.clone()),
        }
    }

    /// Whether there is a table `name` that a new one of `kind` can't be made
    /// beside: a temporary and a permanent one can have the same name.
    pub(crate) fn has_table_of(&self, kind: TableKind, name: (&str, &str, &str)) -> SfResult<bool> {
        let (database, schema, table) = name;
        let found = self.store.listed_table(database, schema, table)?.is_some();
        let temporary = found && self.temporary.session(name)?.is_some();
        // A permanent one can be behind a temporary table or view.
        let hidden = || self.store.hidden_table(database, schema, table);
        Ok(match (kind, temporary) {
            (TableKind::Temporary, _) => temporary,
            (_, true) => hidden()?.is_some(),
            (_, false) => found || hidden()?.is_some(),
        })
    }

    fn create_table(
        &mut self,
        name: &ObjName,
        mode: CreateMode,
        kind: TableKind,
        (columns, constraints): (Vec<ColumnDef>, Vec<NewConstraint>),
        comment: Option<String>,
        check_only: bool,
    ) -> SfResult<Output> {
        let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
        if self.is_information_schema(&database, &schema)? {
            return Err(no_privileges("schema", &schema));
        }
        // A sequence of a default, or a table that a foreign key refers to, must
        // not get another name before this table is stored, and an ALTER that has
        // read the table must not write it back over its replacement.
        let _alone = sequence::hold();
        self.check_no_view(kind, [&database, &schema, &name])?;
        // After the schema and, for a plain CREATE, the table that stands
        // (#1409). `IF NOT EXISTS` over one fails too (recorded 2026-12-30).
        if let Some(twice) = written_twice(&columns) {
            self.require_database(&database)?;
            self.require_stored_schema(&database, &schema)?;
            if mode != CreateMode::Fail || !self.has_table_of(kind, (&database, &schema, &name))? {
                return Err(snowmock_sql::duplicate_column(twice));
            }
        }
        let kept = mode == CreateMode::IfNotExists
            && self.has_table_of(kind, (&database, &schema, &name))?;
        let mut table = Table {
            database,
            schema,
            name,
            kind,
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            columns,
            constraints: Vec::new(),
            changed: Some(self.changed()),
            settings: snowmock_catalog::TableSettings::default(),
        };
        if !kept {
            self.define(&mut table, constraints)?;
            self.set_options(&mut table)?;
        }
        let name = table.name.clone();
        if check_only {
            // The catalog says this when it is given the table.
            let full = (
                table.database.as_str(),
                table.schema.as_str(),
                name.as_str(),
            );
            self.require_database(full.0)?;
            self.require_stored_schema(full.0, full.1)?;
            if mode == CreateMode::Fail && self.has_table_of(kind, full)? {
                return Err(already_exists(&name));
            }
            return Ok(Self::created(Created::AlreadyExisted, "Table", &name));
        }
        let created = self.store.create_table(table, mode)?;
        Ok(Self::created(created, "Table", &name))
    }

    /// Resolves the defaults of a new table's columns and gives it its keys.
    /// The caller holds [`sequence::hold`].
    pub(crate) fn define(
        &self,
        table: &mut Table,
        mut constraints: Vec<NewConstraint>,
    ) -> SfResult<()> {
        for column in &mut table.columns {
            self.bind_default(column)?;
        }
        for column in &table.columns {
            self.check_default_type(table, column)?;
        }
        // A foreign key can refer to a key of its own table that is
        // written after it (recorded 2026-12-25).
        constraints.sort_by_key(|new| matches!(new.kind, NewKey::Foreign { .. }));
        for new in constraints {
            // Nothing refers to the keys of a new table from outside it.
            self.add_constraint(table, new)?;
        }
        Ok(())
    }

    /// Gives a new table the settings of its statement, checked.
    pub(crate) fn set_options(&self, table: &mut Table) -> SfResult<()> {
        if let Some(days) = self.table_options.retention_days {
            check_retention(table.kind, days)?;
            table.settings.retention_days = Some(days);
        }
        // Written, it also holds for a clone (recorded).
        if let Some(on) = self.table_options.change_tracking {
            table.settings.change_tracking = on;
        }
        table.settings.schema_evolution |= self.table_options.schema_evolution;
        if let Some(key) = &self.table_options.cluster_by {
            cluster_by(table, key)?;
        }
        Ok(())
    }

    /// `CREATE TABLE ... LIKE source`: the source's columns with their
    /// defaults, nullability, keys and comments, and no rows (recorded
    /// 2026-12-26). An identity column begins again at its start. The table's
    /// own comment is not copied, nor are those of its keys.
    fn create_table_like(
        &mut self,
        name: &ObjName,
        mode: CreateMode,
        kind: TableKind,
        comment: Option<String>,
        source: &ObjName,
        check_only: bool,
    ) -> SfResult<Output> {
        let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
        if self.is_information_schema(&database, &schema)? {
            return Err(no_privileges("schema", &schema));
        }
        // Before the lock, as planning a view's query takes its turn.
        let viewed = self.view_as_source(source)?;
        // As in `create_table`; the source must not change meanwhile either.
        let _alone = sequence::hold();
        self.require_database(&database)?;
        self.require_stored_schema(&database, &schema)?;
        self.check_no_view(kind, [&database, &schema, &name])?;
        // `IF NOT EXISTS` wants a source all the same, a plain CREATE doesn't.
        if mode == CreateMode::Fail && self.has_table_of(kind, (&database, &schema, &name))? {
            return Err(already_exists(&name));
        }
        if let Some(view) = self.own_view(source, "CREATE TABLE")? {
            return Err(no_privileges("view", view.name));
        }
        let (mut columns, constraints, settings) = if let Some(columns) = viewed {
            (columns, Vec::new(), TableSettings::default())
        } else {
            let (d, s, t) = self.resolve_table(source, "CREATE TABLE")?;
            let mut like = self
                .store
                .table(&d, &s, &t)?
                .ok_or_else(|| missing(source))?;
            constraint::drop_dead(self.store, &mut like)?;
            // Neither flag comes along (recorded 2026-12-27).
            like.settings.change_tracking = false;
            like.settings.schema_evolution = false;
            (like.columns, like.constraints, like.settings)
        };
        for column in &mut columns {
            // The new table numbers its own columns.
            column.id = 0;
            if let Some(identity) = &mut column.identity {
                identity.next = identity.start;
            }
        }
        let constraints = constraints
            .into_iter()
            .map(|c| {
                let name = if c.name.starts_with(constraint::SYSTEM_NAME) {
                    constraint::system_name(&crate::new_query_id())
                } else {
                    c.name
                };
                // The comment stays behind (recorded 2026-12-26).
                Constraint::new(name, c.kind, c.columns, self.now).described(c.rely, None)
            })
            .collect();
        let mut table = Table {
            database,
            schema,
            name,
            kind,
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            columns,
            constraints,
            changed: Some(self.changed()),
            // The key, with its clustering resumed; not the retention
            // (recorded 2026-12-26).
            settings: TableSettings {
                cluster_by: settings.cluster_by,
                linear_written: settings.linear_written,
                cluster_columns: settings.cluster_columns,
                ..TableSettings::default()
            },
        };
        self.set_options(&mut table)?;
        let name = table.name.clone();
        if check_only {
            return Ok(Self::created(Created::AlreadyExisted, "Table", &name));
        }
        let created = self.store.create_table(table, mode)?;
        Ok(Self::created(created, "Table", &name))
    }

    /// `CREATE TABLE ... CLONE source`: the source as it is now, or in a version, with its
    /// rows, keys and settings, and without its load history (recorded
    /// 2026-12-26). The clone lists the source's partition files. That is safe
    /// because a file is never changed, and nothing removes one.
    fn create_table_clone(
        &mut self,
        name: &ObjName,
        mode: CreateMode,
        kind: TableKind,
        comment: Option<String>,
        (source, version): (&ObjName, Option<&snowmock_sql::SqlQuery>),
        check_only: bool,
    ) -> SfResult<Output> {
        let (database, schema, name) = self.resolve_table(name, "CREATE TABLE")?;
        if self.is_information_schema(&database, &schema)? {
            return Err(no_privileges("schema", &schema));
        }
        // Before the locks, which nobody holds who waits for the engine. What is wrong
        // with it comes after all else (recorded 2027-01-01).
        let version = version.map(|version| self.version_to_clone(version, check_only));
        // Neither the source's definition nor its rows may change between the
        // two reads: values of an identity column that are taken in between
        // would be handed out again by the clone.
        let _alone = sequence::hold();
        let _writes = crate::txn::Writes::hold()?;
        self.require_database(&database)?;
        self.require_stored_schema(&database, &schema)?;
        // Before the source is looked for (recorded).
        self.check_no_view(kind, [&database, &schema, &name])?;
        if mode == CreateMode::Fail && self.has_table_of(kind, (&database, &schema, &name))? {
            return Err(already_exists(&name));
        }
        if let Some(view) = self.own_view(source, "CREATE TABLE")? {
            return Err(no_privileges("view", view.name));
        }
        let (d, s, t) = self.resolve_table(source, "CREATE TABLE")?;
        let Some(mut table) = self.store.table(&d, &s, &t)? else {
            let view = crate::views::object(self.store, &[d, s, t])?;
            return Err(match view {
                Some(_) => SfError::new(
                    "002118",
                    "0A000",
                    "SQL compilation error: Cannot clone from a view object.",
                ),
                None => missing(source),
            });
        };
        // Also before the kinds are compared (recorded).
        let exists = self.has_table_of(kind, (&database, &schema, &name))?;
        if exists && mode == CreateMode::IfNotExists {
            return Ok(Self::created(Created::AlreadyExisted, "Table", &name));
        }
        check_clone_kind(table.kind, kind)?;
        // A table can't replace itself.
        let same_store = (kind == TableKind::Temporary) == (table.kind == TableKind::Temporary);
        if exists && same_store && (&database, &schema, &name) == (&d, &s, &t) {
            return Err(already_exists(&name));
        }
        let parts = match version.transpose()?.flatten() {
            Some(cut) => self.as_of(&mut table, cut)?,
            None => self.store.partitions((&d, &s, &t))?,
        };
        constraint::drop_dead(self.store, &mut table)?;
        // The columns keep their ids, by which the files are read, and an
        // identity column goes on where the source's stands. Keys keep their
        // names and what they refer to; their comments stay behind.
        table.constraints = table
            .constraints
            .into_iter()
            .map(|c| Constraint::new(c.name, c.kind, c.columns, self.now).described(c.rely, None))
            .collect();
        table.database = database;
        table.schema = schema;
        table.name = name;
        table.kind = kind;
        // Change tracking comes along, schema evolution doesn't (recorded).
        table.settings.schema_evolution = false;
        table.created_on = self.now;
        table.owner.clone_from(&self.context.role);
        table.comment = comment.or(table.comment);
        table.changed = Some(self.changed());
        // Automatic clustering is suspended for a clone. A transient or
        // temporary one keeps a day at most.
        table.settings.recluster_suspended = table.settings.cluster_by.is_some();
        if kind != TableKind::Permanent {
            table.settings.retention_days = table.settings.retention_days.map(|days| days.min(1));
        }
        self.set_options(&mut table)?;
        let name = table.name.clone();
        if check_only {
            return Ok(Self::created(Created::AlreadyExisted, "Table", &name));
        }
        let created = self.store.create_filled_table(table, mode, parts)?;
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

    /// Where a schema-object SHOW looks: `(database, schema)`, `None` meaning all.
    /// Also checks that a named database or schema exists.
    pub(crate) fn show_location(
        &self,
        scope: ShowScope,
        action: &str,
    ) -> SfResult<(Option<String>, Option<String>)> {
        let (database, schema) = match scope {
            ShowScope::Default => (self.context.database.clone(), None),
            ShowScope::Account => (None, None),
            ShowScope::CurrentDatabase => (Some(self.current_database(action)?), None),
            ShowScope::Database(n) => (Some(n.last().to_string()), None),
            ShowScope::CurrentSchema => {
                let d = self.current_database(action)?;
                let s = self
                    .context
                    .schema
                    .clone()
                    .ok_or_else(|| no_current_schema(action))?;
                (Some(d), Some(s))
            }
            ShowScope::Schema(n) => {
                let (d, s) = self.resolve_schema(&n, action)?;
                (Some(d), Some(s))
            }
        };
        match (&database, &schema) {
            (Some(d), Some(s)) => self.require_schema(d, s)?,
            (Some(d), None) => self.require_database(d)?,
            _ => {}
        }
        Ok((database, schema))
    }

    fn show_tables(
        &self,
        history: bool,
        scope: ShowScope,
        filter: &ShowFilter,
    ) -> SfResult<Output> {
        let (database, schema) = self.show_location(scope, "SHOW TABLES")?;
        let show = if history {
            show::show_tables_history
        } else {
            show::show_tables
        };
        Ok(Output::show(show(
            self.store,
            database.as_deref(),
            schema.as_deref(),
            filter,
        )?))
    }

    /// Runs DDL for a generic object type (see `docs/internals/generic-objects.md`).
    fn run_object(&mut self, compiled: Compiled) -> SfResult<Output> {
        match compiled {
            create @ Compiled::CreateObject { .. } => {
                let view = match &create {
                    Compiled::CreateObject {
                        ty,
                        name,
                        signature,
                        ..
                    } if ty.name == "VIEW" => Some((*ty, name.clone(), signature.clone())),
                    _ => None,
                };
                if view.is_some() {
                    self.check_view(&create)?;
                }
                // Not in `create_object`, which also copies what an older
                // version stored.
                self.check_columns_once(&create)?;
                if let Compiled::CreateObject {
                    ty,
                    name,
                    signature,
                    mode,
                    properties,
                    ..
                } = &create
                    && ty.name == "FUNCTION"
                {
                    let new = CatalogObject {
                        key: self.object_key(ty, name, signature.clone(), "CREATE")?,
                        subtype: None,
                        created_on: self.now,
                        owner: self.context.role.clone(),
                        comment: None,
                        properties: properties.clone(),
                        definition: None,
                    };
                    self.check_function(&new, *mode)?;
                }
                // An ALTER that has read the object must not write it back over
                // its replacement.
                let alone = sequence::hold();
                let out = self.create_object(create)?;
                drop(alone);
                if let Some((ty, name, signature)) = view {
                    let key = self.object_key(ty, &name, signature, "CREATE")?;
                    self.keep_view_columns(&key)?;
                }
                Ok(out)
            }
            Compiled::AlterObject {
                ty,
                name,
                signature,
                if_exists,
                action,
            } => self.alter_object(ty, &name, signature, if_exists, action),
            Compiled::DropObject {
                ty,
                name,
                signature,
                if_exists,
            } => self.drop_object(ty, &name, signature, if_exists),
            Compiled::UndropObject {
                ty,
                name,
                signature,
            } => self.undrop_object(ty, &name, signature),
            Compiled::DescribeObject {
                ty,
                name,
                signature,
            } => {
                if ty.name == "VIEW" {
                    return self.describe_relation(&name, "View");
                }
                let key = self.find_object(ty, &name, signature, "DESCRIBE")?;
                let object = self
                    .store
                    .object(&key)?
                    .ok_or_else(|| does_not_exist(&ty.display_name(), &key.qualified()))?;
                if ty.name == "STREAM" {
                    return Ok(Output::show(self.stream_output(&[object])?));
                }
                if ty.name == "TASK" {
                    return Ok(Output::show(self.task_output(&[object])?));
                }
                if ty.name == "STAGE" {
                    return Ok(Output::show(crate::stage_exec::describe_stage(&object)));
                }
                Ok(Output::show(
                    crate::get_ddl_objects::describe_policy(&object)
                        .unwrap_or_else(|| show::describe_object(&object)),
                ))
            }
            Compiled::ShowObjects { ty, scope, filter } => self.show_objects(ty, scope, &filter),
            _ => Err(SfError::internal("not a generic object statement")),
        }
    }

    /// Keeps the columns of the view `key`, if it doesn't have them, for the
    /// lists of columns. Where its query can't be planned, or a table has its
    /// name, the view has none there.
    ///
    /// The caller must not hold [`sequence::hold`]: planning can wait for a
    /// large statement's turn, and such a statement can wait for that.
    fn keep_view_columns(&self, key: &ObjectKey) -> SfResult<()> {
        let Some(view) = self.store.object(key)? else {
            return Ok(());
        };
        let full = [
            key.database.clone().unwrap_or_default(),
            key.schema.clone().unwrap_or_default(),
            key.name.clone(),
        ];
        // `SELECT * FROM <name>` would read the table.
        if typed::view_columns(&view)?.is_some()
            || self.store.table(&full[0], &full[1], &full[2])?.is_some()
        {
            return Ok(());
        }
        // Taken before the planning, so that a change meanwhile is seen.
        let shape = crate::view_memo::shape(self.store, &view, &full);
        let Ok(columns) = self.view_columns(&view, &full) else {
            return Ok(());
        };
        // The view gives these columns, which the first read needn't find out.
        if let Some(shape) = shape
            && crate::view_memo::shape(self.store, &view, &full).as_ref() == Some(&shape)
        {
            crate::view_memo::insert(crate::data_exec::memo_key(&columns, &shape));
        }
        let _alone = sequence::hold();
        // Unless the view was replaced or changed meanwhile.
        match self.store.object(key)? {
            Some(mut now) if now == view => {
                typed::keep_view_columns(&mut now.properties, &columns)?;
                self.store.update_object(key, now)
            }
            _ => Ok(()),
        }
    }

    /// Fails for a `CREATE` of an object, kept as written, whose columns
    /// repeat a name (#1428), after its schema and what stands are looked at
    /// (recorded 2026-12-30).
    fn check_columns_once(&self, create: &Compiled) -> SfResult<()> {
        let Compiled::CreateObject {
            ty,
            name,
            signature,
            mode,
            definition: Some(definition),
            ..
        } = create
        else {
            return Ok(());
        };
        let Some(twice) = snowmock_sql::column_written_twice(ty.name, definition) else {
            return Ok(());
        };
        let key = self.object_key(ty, name, signature.clone(), "CREATE")?;
        if let (Some(database), Some(schema)) = (&key.database, &key.schema) {
            // `create_object` refuses that schema.
            if self.is_information_schema(database, schema)? {
                return Ok(());
            }
            self.require_database(database)?;
            self.require_stored_schema(database, schema)?;
        }
        // Where the name is taken, the statement fails for that, or keeps what
        // stands. A hybrid table is as a table: `IF NOT EXISTS` fails too.
        let reads = match mode {
            CreateMode::Replace => true,
            CreateMode::IfNotExists if ty.name == "HYBRID TABLE" => true,
            CreateMode::Fail | CreateMode::IfNotExists => {
                self.store.object(&key)?.is_none() && self.name_holder(&key)?.is_none()
            }
        };
        if reads {
            return Err(snowmock_sql::duplicate_column(&twice));
        }
        Ok(())
    }

    /// Creates an object of a generic type. The caller holds [`sequence::hold`].
    pub(crate) fn create_object(&self, create: Compiled) -> SfResult<Output> {
        let Compiled::CreateObject {
            ty,
            name,
            signature,
            mode,
            comment,
            properties,
            definition,
        } = create
        else {
            return Err(SfError::internal("not a CREATE of a generic object"));
        };
        let key = self.object_key(ty, &name, signature, "CREATE")?;
        if let (Some(database), Some(schema)) = (&key.database, &key.schema)
            && self.is_information_schema(database, schema)?
        {
            return Err(no_privileges("schema", schema));
        }
        if key.kind == "VIEW"
            && let (Some(database), Some(schema)) = (&key.database, &key.schema)
            && self.has_table_of(
                view_rules::beside(is_temporary("VIEW", &properties)),
                (database, schema, &key.name),
            )?
        {
            return Err(view_rules::exists_as(&key.name, "TABLE"));
        }
        // Also with `OR REPLACE` or `IF NOT EXISTS` (recorded).
        let like_table = view_rules::LIKE_TABLES.contains(&key.kind.as_str());
        if (like_table || (key.kind == "VIEW" && !is_temporary("VIEW", &properties)))
            && let Some(holder) = self.name_holder(&key)?
        {
            return Err(view_rules::exists_as(&key.name, &holder));
        }
        let mut properties = properties;
        self.check_and_name_stage(&key, &mut properties)?;
        if key.kind == "VIEW" {
            properties.insert(typed::CHANGED_BY.into(), self.context.user.clone());
        }
        typed::normalize(&key.kind, &key.name, &mut properties)?;
        if key.kind == "TASK" {
            self.check_task(&key, mode, &properties, definition.as_deref())?;
        } else if key.kind == "STREAM" {
            self.check_stream_source(&key, mode, definition.as_deref())?;
        }
        if let Some(refers) = self.refers(&key.kind, definition.as_deref()) {
            properties.insert(typed::REFERS.into(), refers);
        } else if key.kind == "STREAM"
            && let Some((_, written)) = definition.as_deref().and_then(snowmock_sql::stream_target)
            && let Ok((d, s, n)) = self.resolve_table(&written, "CREATE")
        {
            properties.insert(typed::SOURCE.into(), [d, s, n].join("\u{1f}"));
        }
        if key.kind == "WAREHOUSE" {
            // A new warehouse starts unless asked not to (metadata only:
            // no compute runs).
            let suspended = properties
                .get("INITIALLY_SUSPENDED")
                .is_some_and(|v| v == "TRUE");
            if suspended {
                properties.insert(typed::STATE.into(), "SUSPENDED".into());
            } else {
                properties.insert(typed::STATE.into(), "STARTED".into());
                properties.insert(typed::RESUMED_ON.into(), self.now.as_micros().to_string());
            }
        }
        let object = CatalogObject {
            subtype: ty.stored_as.map(|_| ty.name.to_string()),
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            properties,
            definition,
            key,
        };
        let key = object.key.clone();
        let granted = self.granted_by_dropped(&key)?;
        let created = if ty.name == "STREAM" {
            self.create_stream(object, mode)?
        } else {
            self.store.create_object(object, mode)?
        };
        if created == Created::Replaced {
            self.store.revoke(&granted)?;
            self.reassign_from_role(&key, &self.context.role)?;
        }
        if ty.name == "STREAM" && created != Created::AlreadyExisted {
            self.track_changes(&key)?;
        }
        let shown = key.name;
        let kind = if ty.name == "STAGE" {
            // Snowflake's word for it (recorded 2026-12-30).
            "Stage area".to_string()
        } else {
            ty.display_name()
        };
        Ok(Self::created(created, &kind, &shown))
    }

    /// Turns change tracking on for the table of a stream, as Snowflake does
    /// (recorded 2026-12-27).
    fn track_changes(&self, stream: &ObjectKey) -> SfResult<()> {
        for [database, schema, name] in self.tables_of(stream)? {
            if let Some(mut table) = self.store.table(&database, &schema, &name)?
                && !table.settings.change_tracking
            {
                table.settings.change_tracking = true;
                self.store
                    .update_table((&database, &schema, &name), table)?;
            }
        }
        Ok(())
    }

    /// `SET CHANGE_TRACKING`. A stream of the table would go on reading it after
    /// `FALSE`, where Snowflake's fails (recorded 2027-01-01).
    fn set_change_tracking(&self, table: &mut Table, name: [&str; 3], on: bool) -> SfResult<()> {
        if !on && self.has_stream(name)? {
            return Err(SfError::not_supported(
                "ALTER TABLE ... SET CHANGE_TRACKING = FALSE of a table with a stream",
            ));
        }
        table.settings.change_tracking = on;
        Ok(())
    }

    /// Whether a stream reads the table, itself or through views.
    fn has_stream(&self, [database, schema, name]: [&str; 3]) -> SfResult<bool> {
        for stream in self.store.objects("STREAM", None, None)? {
            let tables = self.tables_of(&stream.key)?;
            if tables.iter().any(|t| *t == [database, schema, name]) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The tables a stream reads: its own, or those under its view.
    fn tables_of(&self, stream: &ObjectKey) -> SfResult<Vec<[String; 3]>> {
        let mut tables = Vec::new();
        let Some(stream) = self.store.object(stream)? else {
            return Ok(tables);
        };
        let mut names: Vec<[String; 3]> = referred(&stream)
            .iter()
            .flatten()
            .map(|name| name.map(str::to_string))
            .collect();
        let mut seen = BTreeSet::new();
        while let Some(full) = names.pop() {
            if !seen.insert(full.clone()) {
                continue;
            }
            let [database, schema, name] = &full;
            if self.store.table(database, schema, name)?.is_some() {
                tables.push(full);
            } else if let Some(view) = crate::views::object(self.store, &full)?
                && let Some(definition) = &view.definition
                && let Ok(view) = snowmock_sql::view_definition(definition)
            {
                let read = view.query.tables();
                names.extend(
                    read.iter()
                        .map(|t| crate::views::within([database, schema], t)),
                );
            }
        }
        Ok(tables)
    }

    /// [`typed::REFERS`] of a stream or task; `None` when a name can't be
    /// completed, which `GET_DDL` then refuses.
    fn refers(&self, kind: &str, definition: Option<&str>) -> Option<String> {
        let names = match kind {
            "STREAM" => vec![snowmock_sql::stream_source(definition?).ok()?.name],
            "TASK" => snowmock_sql::task_clauses(definition?).ok()?.after,
            _ => return None,
        };
        let full = names.iter().map(|name| {
            let (d, s, n) = self.resolve_table(name, "CREATE").ok()?;
            Some([d, s, n].join("\u{1f}"))
        });
        Some(full.collect::<Option<Vec<_>>>()?.join("\u{1e}"))
    }

    fn show_objects(
        &self,
        ty: &ObjectType,
        scope: ShowScope,
        filter: &ShowFilter,
    ) -> SfResult<Output> {
        // Snowflake lists them one database at a time.
        if ty.name == "DATABASE ROLE" && scope == ShowScope::Default {
            return Err(SfError::new(
                "000004",
                "0A000",
                "Unsupported feature 'SHOW DATABASE ROLES'; use 'SHOW DATABASE ROLES IN DATABASE \
                 <database_name>' instead.",
            ));
        }
        if ty.name == "STREAM" {
            let streams = self.listed_streams(scope, filter)?;
            return Ok(Output::show(self.stream_output(&streams)?));
        }
        let (database, schema) = match ty.scope {
            Scope::Account => (None, None),
            Scope::Database => match scope {
                ShowScope::Account => (None, None),
                ShowScope::Database(n) => (Some(n.last().to_string()), None),
                _ => (
                    Some(self.current_database(&format!("SHOW {}", ty.name))?),
                    None,
                ),
            },
            Scope::Schema => self.show_location(scope, "SHOW")?,
        };
        if ty.name == "DATABASE ROLE" {
            return self.show_database_roles(database.as_deref(), filter);
        }
        let session = typed::Session {
            role: Some(self.context.role.as_str()),
            warehouse: self.context.warehouse.as_deref(),
        };
        if ty.name == "TASK" {
            let tasks =
                self.store
                    .objects(ty.storage_name(), database.as_deref(), schema.as_deref())?;
            let kept = filter.apply(tasks, |o| &o.key.name);
            return Ok(Output::show(self.task_output(&kept)?));
        }
        if ty.name == "TAG" {
            let tags =
                self.store
                    .objects(ty.storage_name(), database.as_deref(), schema.as_deref())?;
            let kept = filter.apply(tags, |o| &o.key.name);
            return Ok(Output::show(crate::tag_rows::show(&kept)));
        }
        if ty.name == "STAGE" {
            let stages =
                self.store
                    .objects(ty.storage_name(), database.as_deref(), schema.as_deref())?;
            let kept = filter.apply(stages, |o| &o.key.name);
            return Ok(Output::show(crate::stage_exec::show_stages(&kept)));
        }
        Ok(Output::show(show::show_objects(
            self.store,
            ty,
            database.as_deref(),
            schema.as_deref(),
            filter,
            session,
        )?))
    }

    fn show_database_roles(&self, database: Option<&str>, filter: &ShowFilter) -> SfResult<Output> {
        let database = database.ok_or_else(|| SfError::internal("no database to list"))?;
        self.require_database(database)?;
        let objects = self.store.objects("DATABASE ROLE", Some(database), None)?;
        let kept = filter.apply(objects, |o| &o.key.name);
        let grants = self.store.grants()?;
        let held = held_database_roles(&grants, &self.context.role, database);
        Ok(Output::show(typed::show_database_roles(
            &kept, database, &grants, &held,
        )))
    }

    fn undrop_object(
        &mut self,
        ty: &ObjectType,
        name: &ObjName,
        signature: String,
    ) -> SfResult<Output> {
        let key = self.object_key(ty, name, signature, "UNDROP")?;
        // No other statement takes the name meanwhile.
        let _alone = sequence::hold();
        if self.store.object(&key)?.is_some() {
            return Err(already_exists(&key.qualified()));
        }
        if view_rules::LIKE_TABLES.contains(&key.kind.as_str()) && self.name_holder(&key)?.is_some()
        {
            return Err(already_exists(&key.name));
        }
        self.store.undrop_object(&key).map_err(|e| {
            if e.code == "002003" {
                does_not_exist(&ty.display_name(), &key.qualified())
            } else {
                e
            }
        })?;
        Ok(Output::status(format!(
            "{} {} successfully restored.",
            ty.display_name(),
            key.name
        )))
    }

    /// The key an object name refers to, resolved by the type's scope.
    pub(crate) fn object_key(
        &self,
        ty: &ObjectType,
        name: &ObjName,
        signature: String,
        verb: &str,
    ) -> SfResult<ObjectKey> {
        let action = format!("{verb} {}", ty.name);
        let (database, schema, object) = match ty.scope {
            Scope::Account => (None, None, name.last().to_string()),
            Scope::Database => match name.0.as_slice() {
                [n] => (Some(self.current_database(&action)?), None, n.clone()),
                [d, n] => (Some(d.clone()), None, n.clone()),
                _ => return Err(SfError::internal("database object name with >2 parts")),
            },
            Scope::Schema => {
                let (d, s, n) = self.resolve_table(name, &action)?;
                (Some(d), Some(s), n)
            }
        };
        Ok(ObjectKey {
            kind: ty.storage_name().to_string(),
            database,
            schema,
            name: object,
            signature,
        })
    }

    /// Like [`Self::object_key`], but a function or procedure named without
    /// argument types resolves to its only overload, when there is just one.
    pub(crate) fn find_object(
        &self,
        ty: &ObjectType,
        name: &ObjName,
        signature: String,
        verb: &str,
    ) -> SfResult<ObjectKey> {
        let key = self.object_key(ty, name, signature, verb)?;
        if !ty.signature || !key.signature.is_empty() {
            return Ok(key);
        }
        let overloads: Vec<ObjectKey> = self
            .store
            .objects(&key.kind, key.database.as_deref(), key.schema.as_deref())?
            .into_iter()
            .filter(|o| o.key.name == key.name)
            .map(|o| o.key)
            .collect();
        Ok(match overloads.as_slice() {
            [only] => only.clone(),
            _ => key,
        })
    }

    fn drop_object(
        &self,
        ty: &'static ObjectType,
        name: &ObjName,
        signature: String,
        if_exists: bool,
    ) -> SfResult<Output> {
        let key = self.find_object(ty, name, signature, "DROP")?;
        let shown = key.name.clone();
        let _alone = sequence::hold();
        let granted = self.granted_by_dropped(&key)?;
        let dropped = self.store.drop_object(&key, self.now)?;
        if !dropped
            && key.kind == "VIEW"
            && let (Some(d), Some(s)) = (&key.database, &key.schema)
            && self.store.listed_table(d, s, &key.name)?.is_some()
        {
            return Err(found_type("TABLE", "VIEW"));
        }
        if dropped {
            self.store.revoke(&granted)?;
            self.reassign_from_role(&key, &self.context.role)?;
            if key.kind == "TASK" {
                self.cut_task(&key)?;
            }
        }
        match (dropped, if_exists) {
            (true, _) => Ok(Output::status(format!("{shown} successfully dropped."))),
            (false, true) => Ok(Output::status(format!(
                "Drop statement executed successfully ({shown} already dropped)."
            ))),
            (false, false) => Err(does_not_exist(&ty.display_name(), &key.qualified())),
        }
    }

    /// The privileges to take away if the object `key` is a stored role that
    /// gets dropped or replaced.
    fn granted_by_dropped(&self, key: &ObjectKey) -> SfResult<Vec<Revoke>> {
        if is_own_role(key) {
            self.privileges_granted_by(&key.name)
        } else {
            Ok(Vec::new())
        }
    }

    /// Everything a stored role owns gets the owner `to`. The caller holds
    /// [`sequence::hold`]: what the role owns is written back whole by an `ALTER`
    /// and by a sequence that hands out a value.
    fn reassign_from_role(&self, role: &ObjectKey, to: &str) -> SfResult<()> {
        if is_own_role(role) {
            self.store.reassign(&role.name, to)?;
        }
        Ok(())
    }

    /// What an `ALTER` answers when there is no such object. For a view the
    /// answers are the ones recorded on 2026-12-26.
    fn nothing_to_alter(
        &self,
        ty: &ObjectType,
        key: &ObjectKey,
        action: &ObjectAlter,
        if_exists: bool,
    ) -> SfResult<Output> {
        // `IF EXISTS` doesn't skip what a network rule can't do (recorded).
        if if_exists && key.kind == "NETWORK RULE" && matches!(action, ObjectAlter::RenameTo(_)) {
            return Err(no_new_name());
        }
        let is_view = key.kind == "VIEW";
        if is_view && let (Some(d), Some(s)) = (&key.database, &key.schema) {
            self.require_database(d)?;
            self.require_schema(d, s)?;
            if matches!(action, ObjectAlter::Set(_) | ObjectAlter::Unset(_))
                && self.store.table(d, s, &key.name)?.is_some()
            {
                return Err(found_type("TABLE", "VIEW"));
            }
        }
        if if_exists {
            return Ok(Output::status(SUCCESS));
        }
        let missing = does_not_exist(&ty.display_name(), &key.qualified());
        Err(if is_view {
            SfError::new(&missing.code, "42S02", missing.message)
        } else {
            missing
        })
    }

    /// `ALTER ... SET` on a generic object.
    fn set_properties(
        &self,
        object: &mut CatalogObject,
        mut props: BTreeMap<String, String>,
    ) -> SfResult<()> {
        self.check_task_set(object, &props)?;
        if let Some(comment) = props.remove("COMMENT") {
            object.comment = Some(comment);
        }
        if object.key.kind == "STAGE"
            && let Some(new) = props.get_mut("DIRECTORY")
            && let old = object.properties.get("DIRECTORY").map(String::as_str)
            && let Some(merged) = crate::stage_exec::merged_directory(old, new)
        {
            *new = merged;
        }
        object.properties.append(&mut props);
        Ok(())
    }

    /// Why a network rule doesn't get the name in `new` (recorded 2027-01-01, #1660):
    /// what is wrong with that name comes first.
    fn why_no_new_name(&self, new: &ObjectKey) -> SfResult<SfError> {
        if let (Some(database), Some(schema)) = (&new.database, &new.schema) {
            self.require_database(database)?;
            self.require_schema(database, schema)?;
        }
        Ok(match self.store.object(new)? {
            Some(_) => already_exists(&new.qualified()),
            None => no_new_name(),
        })
    }

    fn alter_object(
        &mut self,
        ty: &'static ObjectType,
        name: &ObjName,
        signature: String,
        if_exists: bool,
        mut action: ObjectAlter,
    ) -> SfResult<Output> {
        let key = self.find_object(ty, name, signature, "ALTER")?;
        // Before the stage is looked for, so `IF EXISTS` doesn't skip it.
        if let ObjectAlter::Set(properties) = &mut action {
            self.check_and_name_stage(&key, properties)?;
        }
        // An ALTER reads the object and writes it back. In between, a statement
        // that takes values of a sequence, replaces the object or gives it another
        // owner would have its change undone.
        let _alone = sequence::hold();
        let Some(mut object) = self.store.object(&key)? else {
            if let ObjectAlter::CreateOrAlter(mut properties) = action {
                let comment = properties.remove("COMMENT");
                return self.create_object(Compiled::CreateObject {
                    ty,
                    name: name.clone(),
                    signature: String::new(),
                    mode: CreateMode::Fail,
                    comment,
                    properties,
                    definition: None,
                });
            }
            return self.nothing_to_alter(ty, &key, &action, if_exists);
        };
        if ty.name == "STAGE" {
            check_stage_change(&object, &action)?;
        }
        match action {
            ObjectAlter::RenameTo(new) => {
                // An unqualified new name stays where the object is.
                if new.0.len() == 1 {
                    object.key.name = new.last().to_string();
                } else {
                    let resolved = self.object_key(ty, &new, key.signature.clone(), "ALTER")?;
                    object.key = resolved;
                }
                if self.table_has_name_of(&object)? {
                    return Err(already_exists(&object.key.qualified()));
                }
                // Its own name is taken too, as recorded on Snowflake.
                if object.key == key {
                    return Err(already_exists(&key.qualified()));
                }
                // A network rule keeps its name, and says so once the new one
                // could be had (recorded 2027-01-01, #1660).
                if key.kind == "NETWORK RULE" {
                    return Err(self.why_no_new_name(&object.key)?);
                }
                typed::rename_view_text(&mut object.properties, &object.key.name);
                crate::tasks::leave_predecessors(&key, &mut object);
            }
            ObjectAlter::Set(props) if key.kind == sequence::KIND => {
                sequence::alter(&mut object, props)?;
            }
            ObjectAlter::CreateOrAlter(props) => {
                sequence::create_or_alter(&mut object, props)?;
            }
            ObjectAlter::Set(props) => self.set_properties(&mut object, props)?,
            ObjectAlter::Secure(secure) => set_secure(&mut object, secure),
            ObjectAlter::Unset(keys) => {
                for k in keys {
                    if k == "COMMENT" {
                        object.comment = None;
                    } else {
                        object.properties.remove(&k);
                        // One behind the values of a tag stays in the text.
                        let text = object.definition.as_deref().unwrap_or_default();
                        if tag_columns(text).others.iter().any(|other| other.key == k) {
                            left_as_it_was(&mut object);
                        }
                    }
                }
            }
            ObjectAlter::Task(change) => self.alter_task(&mut object, change)?,
            ObjectAlter::Text(change) => alter_text(&mut object, &change),
            ObjectAlter::Other(action) => {
                if key.kind != "WAREHOUSE" || !self.warehouse_state(&mut object, &action) {
                    // Other runtime actions have no effect (generic objects are L1).
                    // The tags of a policy are no part of its text (recorded 2026-12-30).
                    let of_tags = typed::POLICIES.contains(&key.kind.as_str());
                    if of_tags || !left_as_it_was(&mut object) {
                        return Ok(Output::status(SUCCESS));
                    }
                }
            }
        }
        typed::normalize(&key.kind, &key.name, &mut object.properties)?;
        object
            .properties
            .insert(typed::UPDATED_ON.into(), self.now.as_micros().to_string());
        if key.kind == "VIEW" {
            object
                .properties
                .insert(typed::CHANGED_BY.into(), self.context.user.clone());
        }
        let new = object.key.clone();
        self.store.update_object(&key, object)?;
        // Snowflake has no `ALTER TASK ... RENAME`: here the old name is gone.
        if key.kind == "TASK" && new != key {
            self.cut_task(&key)?;
        }
        if key.kind == sequence::KIND && new != key {
            self.store
                .replace_defaults(&sequence::default_of(&key), &sequence::default_of(&new))?;
        }
        if new.name != key.name {
            self.reassign_from_role(&key, &new.name)?;
            // The session goes on with its role under the new name.
            if is_own_role(&key) && self.context.role == key.name {
                self.context.role = new.name;
            }
        }
        Ok(Output::status(SUCCESS))
    }

    /// What an `ALTER TABLE` does to a view as Snowflake does it; `None` for
    /// anything else. The caller must not hold [`sequence::hold`].
    fn alter_view_as_table(
        &mut self,
        name: &ObjName,
        [database, schema, table]: [&str; 3],
        if_exists: bool,
        changes: &[TableChange],
    ) -> SfResult<Option<Output>> {
        // `ALTER VIEW` means the view also where a temporary table hides it.
        let says_view = matches!(changes, [TableChange::ViewColumnComments(_)])
            && crate::views::object(self.store, &[database, schema, table].map(str::to_string))?
                .is_some();
        if !says_view && self.store.table(database, schema, table)?.is_some() {
            return Ok(None);
        }
        match changes {
            [TableChange::ViewColumnComments(comments)] => {
                let full = [database, schema, table].map(str::to_string);
                self.comment_view_columns(full, if_exists, comments)
                    .map(Some)
            }
            [TableChange::RenameTo(new)] if self.is_view(name, "ALTER TABLE")? => {
                let (view, _) = object_types::by_name(&["VIEW"])
                    .ok_or_else(|| SfError::internal("no type VIEW"))?;
                let action = ObjectAlter::RenameTo(new.clone());
                self.alter_object(view, name, String::new(), if_exists, action)
                    .map(Some)
            }
            _ => Ok(None),
        }
    }

    /// `ALTER VIEW <v> ALTER COLUMN <c> COMMENT`, on the columns the view was
    /// created with.
    fn comment_view_columns(
        &self,
        [database, schema, name]: [String; 3],
        if_exists: bool,
        comments: &[ColumnComment],
    ) -> SfResult<Output> {
        self.require_database(&database)?;
        self.require_schema(&database, &schema)?;
        let key = ObjectKey {
            kind: "VIEW".to_string(),
            database: Some(database),
            schema: Some(schema),
            name,
            signature: String::new(),
        };
        // One made before the columns were kept gets them now.
        self.keep_view_columns(&key)?;
        let _alone = sequence::hold();
        let Some(mut view) = self.store.object(&key)? else {
            return if if_exists {
                Ok(Output::status(SUCCESS))
            } else {
                Err(no_such_table(&ObjName(vec![key.qualified()])))
            };
        };
        let Some(mut columns) = typed::view_columns(&view)? else {
            return Err(SfError::not_supported(
                "comments on the columns of a view whose query snowmock can't plan",
            ));
        };
        for new in comments {
            match columns.iter_mut().find(|c| c.name == new.column) {
                Some(column) => column.comment.clone_from(&new.comment),
                None => return Err(no_column_to_comment(new)),
            }
        }
        typed::keep_view_columns(&mut view.properties, &columns)?;
        // As every `ALTER` of a view does.
        view.properties
            .insert(typed::UPDATED_ON.into(), self.now.as_micros().to_string());
        view.properties
            .insert(typed::CHANGED_BY.into(), self.context.user.clone());
        self.store.update_object(&key, view)?;
        Ok(Output::status(SUCCESS))
    }

    /// Applies `ALTER WAREHOUSE ... SUSPEND | RESUME [IF SUSPENDED]` to the
    /// stored state. Returns false for other actions. Both are idempotent here;
    /// Snowflake's errors for suspending a suspended warehouse (or resuming a
    /// started one without IF SUSPENDED) are not modelled yet (#36).
    fn warehouse_state(&self, object: &mut CatalogObject, action: &str) -> bool {
        let words: Vec<String> = action
            .split_whitespace()
            .map(str::to_ascii_uppercase)
            .collect();
        match words.first().map(String::as_str) {
            Some("SUSPEND") => {
                object
                    .properties
                    .insert(typed::STATE.into(), "SUSPENDED".into());
                true
            }
            Some("RESUME") => {
                if object.properties.get(typed::STATE).map(String::as_str) != Some("STARTED") {
                    object
                        .properties
                        .insert(typed::STATE.into(), "STARTED".into());
                    object
                        .properties
                        .insert(typed::RESUMED_ON.into(), self.now.as_micros().to_string());
                }
                true
            }
            _ => false,
        }
    }

    /// `SHOW PARAMETERS`. Values set on a user or warehouse (`CREATE`/`ALTER
    /// ... SET`), sent at login or set by `ALTER SESSION` report that level;
    /// everything else shows its default, since `ALTER ACCOUNT SET` is not
    /// supported yet.
    fn show_parameters(&self, scope: ParamScope, filter: &ShowFilter) -> SfResult<Output> {
        let object = |kind: &str, name: &ObjName| -> SfResult<CatalogObject> {
            let key = ObjectKey {
                kind: kind.to_string(),
                database: None,
                schema: None,
                name: name.last().to_string(),
                signature: String::new(),
            };
            let label = if kind == "USER" { "User" } else { "Warehouse" };
            self.store
                .object(&key)?
                .ok_or_else(|| does_not_exist(label, &key.name))
        };
        let result = match scope {
            ParamScope::Session => parameters::show_parameters(
                ParamLevel::Session,
                &[("SESSION", self.session_parameters)],
                filter,
            ),
            ParamScope::Account => parameters::show_parameters(ParamLevel::Account, &[], filter),
            // The logged-in user is not a catalog object yet: defaults only.
            ParamScope::User(None) => parameters::show_parameters(ParamLevel::User, &[], filter),
            ParamScope::User(Some(name)) => {
                let user = object("USER", &name)?;
                parameters::show_parameters(ParamLevel::User, &[("USER", &user.properties)], filter)
            }
            ParamScope::Warehouse(name) => {
                let wh = object("WAREHOUSE", &name)?;
                parameters::show_parameters(
                    ParamLevel::Warehouse,
                    &[("WAREHOUSE", &wh.properties)],
                    filter,
                )
            }
        };
        Ok(Output::show(result))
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
        retention_days: Option<u64>,
    ) -> SfResult<Output> {
        if let Some(days) = retention_days {
            check_retention(container_kind(transient), days)?;
        }
        // A replacement drops what is in the old one: as in `drop`.
        let _alone = sequence::hold();
        let db = Database {
            name: name.to_string(),
            created_on: self.now,
            owner: self.context.role.clone(),
            comment,
            transient,
            retention_days,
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
                    retention_days: None,
                },
                CreateMode::IfNotExists,
            )?;
            // A new database becomes the session's current one, with PUBLIC.
            self.context.database = Some(name.to_string());
            self.context.schema = Some(PUBLIC.to_string());
        }
        Ok(Self::created(created, "Database", name))
    }

    /// `COMMENT ON DATABASE | SCHEMA`. `IF EXISTS` is about the named object:
    /// the database of a schema must exist (recorded 2026-12-26).
    fn comment_container(
        &self,
        name: &ObjName,
        schema: bool,
        if_exists: bool,
        comment: &str,
    ) -> SfResult<Output> {
        let (kind, full, database, schema) = if schema {
            let (database, schema) = self.resolve_schema(name, "COMMENT")?;
            self.require_database(&database)?;
            if self.is_information_schema(&database, &schema)? {
                return Err(no_privileges("schema", &schema));
            }
            let full = format!("{database}.{schema}");
            ("Schema", full, database, Some(schema))
        } else {
            let database = name.last().to_string();
            ("Database", database.clone(), database, None)
        };
        // As for other DDL: none of it writes back what it read before this.
        let _alone = sequence::hold();
        if self
            .store
            .set_comment(&database, schema.as_deref(), comment)?
            || if_exists
        {
            Ok(Output::status(SUCCESS))
        } else {
            Err(does_not_exist(kind, &full))
        }
    }

    /// `ALTER DATABASE | SCHEMA … SET | UNSET DATA_RETENTION_TIME_IN_DAYS`.
    fn set_retention(
        &self,
        name: &ObjName,
        schema: bool,
        if_exists: bool,
        days: Option<u64>,
    ) -> SfResult<Output> {
        let (kind, full, database, schema) = if schema {
            let (database, schema) = self.resolve_schema(name, "ALTER SCHEMA")?;
            self.require_database(&database)?;
            if self.is_information_schema(&database, &schema)? {
                return Err(no_privileges("schema", &schema));
            }
            let full = format!("{database}.{schema}");
            ("Schema", full, database, Some(schema))
        } else {
            let database = name.last().to_string();
            ("Database", database.clone(), database, None)
        };
        // As for other DDL: none of it writes back what it read before this.
        let _alone = sequence::hold();
        let transient = match &schema {
            Some(schema) => self.store.schema(&database, schema)?.map(|s| s.transient),
            None => self.store.database(&database)?.map(|d| d.transient),
        };
        if let (Some(transient), Some(days)) = (transient, days) {
            check_retention(container_kind(transient), days)?;
        }
        if self
            .store
            .set_retention(&database, schema.as_deref(), days)?
            || if_exists
        {
            Ok(Output::status(SUCCESS))
        } else {
            Err(does_not_exist(kind, &full))
        }
    }

    fn create_schema(
        &mut self,
        name: &ObjName,
        mode: CreateMode,
        transient: bool,
        comment: Option<String>,
        retention_days: Option<u64>,
    ) -> SfResult<Output> {
        // A replacement drops what is in the old one: as in `drop`.
        let _alone = sequence::hold();
        let (database, schema) = self.resolve_schema(name, "CREATE SCHEMA")?;
        let transient = self
            .store
            .database(&database)?
            .ok_or_else(|| does_not_exist("Database", &database))?
            .transient
            || transient;
        if self.is_information_schema(&database, &schema)? {
            return crate::info_schema::create_refused(&database, mode);
        }
        if let Some(days) = retention_days {
            check_retention(container_kind(transient), days)?;
        }
        let created = self.store.create_schema(
            Schema {
                database: database.clone(),
                name: schema.clone(),
                created_on: self.now,
                owner: self.context.role.clone(),
                comment,
                transient,
                retention_days,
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
        // Not while another statement goes by what it has read of the object.
        let _alone = sequence::hold();
        let (existed, label) = match kind {
            DropKind::Database => (self.store.drop_database(name.last())?, "Database"),
            DropKind::Schema => {
                let (d, s) = self.resolve_schema(name, "DROP SCHEMA")?;
                (self.store.drop_schema(&d, &s)?, "Schema")
            }
            DropKind::Table => {
                let (d, s, t) = self.resolve_table(name, "DROP TABLE")?;
                let dropped = self.store.drop_table(&d, &s, &t, self.now)?;
                let other = match self.dropped_as_table([&d, &s, &t])? {
                    Some(key) if !dropped => self.store.drop_object(&key, self.now)?,
                    _ => false,
                };
                (dropped || other, "Table")
            }
        };
        if kind == DropKind::Table && !existed && self.is_view(name, "DROP TABLE")? {
            return Err(found_type("VIEW", "TABLE"));
        }
        let last = name.last();
        match (existed, if_exists) {
            (true, _) => Ok(Output::status(format!("{last} successfully dropped."))),
            (false, true) => Ok(Output::status(format!(
                "Drop statement executed successfully ({last} already dropped)."
            ))),
            (false, false) => Err(does_not_exist(label, &name.to_string())),
        }
    }

    /// `UNDROP TABLE`: the table of this name that was dropped or replaced
    /// last within its retention time, with its rows. Its foreign keys do not come back, nor do those
    /// that referred to it (recorded 2026-12-26).
    fn undrop_table(&mut self, name: &ObjName) -> SfResult<Output> {
        let (database, schema, name) = self.resolve_table(name, "UNDROP TABLE")?;
        let _alone = sequence::hold();
        let _writes = crate::txn::Writes::hold()?;
        self.require_database(&database)?;
        self.require_stored_schema(&database, &schema)?;
        let full = [database, schema, name];
        let [database, schema, name] = &full;
        // A table, a view or another of their names is in the way.
        let taken = ObjectKey {
            kind: "TABLE".into(),
            database: Some(database.clone()),
            schema: Some(schema.clone()),
            name: name.clone(),
            signature: String::new(),
        };
        // A temporary table that comes back shares its name with the others.
        let temporary = self.store.undrops_temporary(database, schema, name)?;
        if self.store.table(database, schema, name)?.is_some()
            || crate::views::object(self.store, &full)?.is_some()
            || (!temporary && self.name_holder(&taken)?.is_some())
        {
            return Err(already_exists(name));
        }
        self.store.undrop_table(database, schema, name)?;
        self.remake_keys(&full)?;
        Ok(Output::status(format!(
            "Table {name} successfully restored."
        )))
    }

    /// `UNDROP SCHEMA`: the schema of this name that was dropped or replaced
    /// last within its retention time, with everything it had (recorded 2026-12-26). It does not become
    /// the current one.
    fn undrop_schema(&mut self, name: &ObjName) -> SfResult<Output> {
        let (database, schema) = self.resolve_schema(name, "UNDROP SCHEMA")?;
        let _alone = sequence::hold();
        let _writes = crate::txn::Writes::hold()?;
        self.require_database(&database)?;
        self.store.undrop_schema(&database, &schema)?;
        Ok(Output::status(format!(
            "Schema {schema} successfully restored."
        )))
    }

    /// `UNDROP DATABASE`, as `UNDROP SCHEMA`.
    fn undrop_database(&mut self, name: &str) -> SfResult<Output> {
        let _alone = sequence::hold();
        let _writes = crate::txn::Writes::hold()?;
        self.store.undrop_database(name)?;
        Ok(Output::status(format!(
            "Database {name} successfully restored."
        )))
    }

    /// Takes the foreign keys out of the restored table `name`, and makes its
    /// keys anew: the foreign keys that referred to it mean the keys of before,
    /// wherever their tables are, also behind a temporary one.
    fn remake_keys(&self, name: &[String; 3]) -> SfResult<()> {
        let [database, schema, table] = name;
        let Some(mut restored) = self.store.listed_table(database, schema, table)? else {
            return Ok(());
        };
        restored.constraints = std::mem::take(&mut restored.constraints)
            .into_iter()
            .filter(Constraint::is_key)
            .map(|c| {
                // Later than before, also with a clock that stands still.
                let made = self
                    .now
                    .max(Timestamp::from_micros(c.created_on().as_micros() + 1));
                Constraint::new(c.name, c.kind, c.columns, made).described(c.rely, c.comment)
            })
            .collect();
        self.store.update_table((database, schema, table), restored)
    }

    /// Checks `column`, which is about to be added to `table`, and gives it an
    /// id.
    ///
    /// # Errors
    /// `001430` for a name that is taken, `002201` and `002200` for a column
    /// that the rows already there could have no value for, and those of
    /// [`Self::bind_default`].
    fn check_added(
        &self,
        table: &Table,
        partitions: &[PartitionMeta],
        used: u32,
        column: &mut ColumnDef,
    ) -> SfResult<()> {
        if table.columns.iter().any(|c| c.name == column.name) {
            // Recorded (#36): not 002002, which is for objects.
            return Err(SfError::new(
                "001430",
                "42601",
                format!(
                    "SQL compilation error:\ncolumn '{}' already exists",
                    column.name
                ),
            ));
        }
        let filled = partitions.iter().any(|p| p.row_count > 0);
        column.added_to_rows = filled;
        // A value of its own for each row can't be given to rows
        // already there (recorded 2026-12-25).
        self.no_functions(column)?;
        self.bind_default(column)?;
        self.check_default_type(table, column)?;
        let numbered = column.identity.is_some()
            || column
                .default
                .as_deref()
                .is_some_and(|d| sequence::default_sequence(d).is_some());
        if filled && numbered {
            return Err(SfError::new(
                "002201",
                "22023",
                format!(
                    "SQL compilation error: Cannot add column '{}' with non-constant default to non-empty table '{}'.",
                    column.name, table.name
                ),
            ));
        }
        // Recorded (#153): rows already there would be NULL.
        let no_default = column
            .default
            .as_deref()
            .is_none_or(|d| d.eq_ignore_ascii_case("NULL"));
        if !column.nullable && no_default && filled {
            return Err(SfError::new(
                "002200",
                "22023",
                format!(
                    "SQL compilation error: Non-nullable column '{}' cannot be added to non-empty table '{}' unless it has a non-null default value.",
                    column.name, table.name
                ),
            ));
        }
        let own = table.columns.iter().map(|c| c.id).max().unwrap_or(0);
        column.id = own.max(used) + 1;
        Ok(())
    }

    /// The last column id that anything of a table has, whose `partitions` these are, if
    /// one of `changes` adds a column: a dropped column's data must not show through a new
    /// one. Streams and older versions still have rows from before.
    fn used_column_id(
        &self,
        changes: &[TableChange],
        partitions: &[PartitionMeta],
        table: (&str, &str, &str),
    ) -> SfResult<u32> {
        let adds = |change: &TableChange| matches!(change, TableChange::AddColumn { .. });
        if !changes.iter().any(adds) {
            return Ok(0);
        }
        let logged = self.store.logged_partitions(table)?;
        let all = partitions.iter().chain(&logged);
        let ids = all.flat_map(|p| p.columns.iter().map(|c| c.id));
        let past = self.store.past(table)?.and_then(|past| past.history);
        let older = past.map_or(0, |history| history.last_column_id());
        Ok(ids.max().unwrap_or(0).max(older))
    }

    /// Writes back the table that was `old` before an `ALTER TABLE`, and has
    /// what refers to it follow. `names` are a key's and a column's, each the
    /// old one and the new one.
    fn store_altered(
        &mut self,
        [d, s, t]: [String; 3],
        mut table: Table,
        [key, column]: [Option<(String, String)>; 2],
        replaced: Option<Renamed>,
    ) -> SfResult<()> {
        table.changed = Some(self.changed());
        let mut renamed = Renamed::new([d.clone(), s.clone(), t.clone()], &table, key);
        renamed.column = column;
        self.store.update_table((&d, &s, &t), table)?;
        let moved = renamed.new != renamed.old || renamed.key.is_some() || renamed.column.is_some();
        for renamed in moved.then_some(renamed).into_iter().chain(replaced) {
            self.store.follow_renamed(&renamed)?;
        }
        Ok(())
    }

    /// `ALTER TABLE … RENAME TO`: gives `table` its new name.
    fn rename_table(&mut self, table: &mut Table, new: &ObjName) -> SfResult<()> {
        // An unqualified new name stays in the table's own schema.
        let (new_db, new_schema, new_name) = match new.0.as_slice() {
            [n] => (table.database.clone(), table.schema.clone(), n.clone()),
            _ => self.resolve_table(new, "ALTER TABLE")?,
        };
        let own = (&table.database, &table.schema, &table.name);
        if own == (&new_db, &new_schema, &new_name) {
            let name = format!("{new_db}.{new_schema}.{new_name}");
            return Err(already_exists(&name));
        }
        self.check_rename_onto_view(table.kind, [&new_db, &new_schema, &new_name])?;
        table.database = new_db;
        table.schema = new_schema;
        table.name = new_name;
        Ok(())
    }

    fn alter_table(
        &mut self,
        name: &ObjName,
        if_exists: bool,
        changes: Vec<TableChange>,
    ) -> SfResult<Output> {
        let (d, s, t) = self.resolve_table(name, "ALTER TABLE")?;
        // Before the lock below, which these take themselves.
        if let Some(done) = self.alter_view_as_table(name, [&d, &s, &t], if_exists, &changes)? {
            return Ok(done);
        }
        // The table is read here and written back below. An INSERT that moved
        // an identity column's sequence in between would have its move undone.
        let _no_values_meanwhile = sequence::hold();
        let Some(mut table) = self.store.table(&d, &s, &t)? else {
            self.require_database(&d)?;
            self.require_schema(&d, &s)?;
            if self.is_view(name, "ALTER TABLE")?
                && let Some(e) = changes.first().and_then(|c| of_a_view(c, &t))
            {
                return Err(e);
            }
            return if if_exists {
                Ok(Output::status(SUCCESS))
            } else {
                Err(no_such_table(&ObjName(vec![d, s, t])))
            };
        };
        constraint::drop_dead(self.store, &mut table)?;
        let partitions = self.store.partitions((&d, &s, &t))?;
        let used = self.used_column_id(&changes, &partitions, (&d, &s, &t))?;
        // A constraint's old name and its new one.
        let mut renamed: Option<(String, String)> = None;
        // A column's old name and its new one.
        let mut renamed_column = None;
        // A unique key that a primary key took the place of.
        let mut replaced = None;
        let mut status = None;
        for change in changes {
            match change {
                TableChange::AlterColumns(columns) => {
                    status =
                        alter_column::alter_columns(&mut table, &partitions, columns, &|name| {
                            self.sequence_default(name)
                        })?;
                }
                TableChange::AddColumn {
                    mut column,
                    keys,
                    if_not_exists,
                } => {
                    if table.columns.iter().any(|c| c.name == column.name) && if_not_exists {
                        continue;
                    }
                    self.check_added(&table, &partitions, used, &mut column)?;
                    table.columns.push(column);
                    for key in keys {
                        self.add_constraint(&mut table, key)?;
                    }
                }
                setting @ (TableChange::ClusterBy(_)
                | TableChange::DropClusteringKey
                | TableChange::Recluster { .. }
                | TableChange::SetRetention(_)
                | TableChange::SetSchemaEvolution(_)
                | TableChange::Nothing) => change_setting(&mut table, setting)?,
                TableChange::SetChangeTracking(on) => {
                    self.set_change_tracking(&mut table, [&d, &s, &t], on)?;
                }
                TableChange::DropColumns { names, if_exists } => {
                    drop_columns(&mut table, names, if_exists)?;
                }
                TableChange::AddConstraint(new) => {
                    replaced = self.add_constraint(&mut table, new)?;
                }
                TableChange::AlterConstraint { key, rely } => {
                    Self::alter_constraint(&mut table, &key, rely)?;
                }
                TableChange::RenameColumn {
                    column,
                    to,
                    if_exists,
                } => {
                    renamed_column = rename_column(&mut table, &column, to, if_exists)?;
                    check_stored_by_id(&partitions, renamed_column.as_ref())?;
                }
                TableChange::RenameConstraint { old, new } => {
                    constraint::rename(&mut table, &old, &new)?;
                    renamed = Some((old, new));
                }
                TableChange::DropConstraint(name) => drop_constraint(&mut table, name.as_deref())?,
                TableChange::SetComment(comment) => table.comment = comment,
                TableChange::CommentColumns(comments)
                | TableChange::ViewColumnComments(comments) => {
                    comment_columns(&mut table, comments, if_exists)?;
                }
                TableChange::RenameTo(new) => self.rename_table(&mut table, &new)?,
            }
        }
        // After all of them: a column that doesn't exist is the earlier error
        // (recorded).
        if table.columns.is_empty() {
            return Err(SfError::new(
                "001432",
                "42601",
                "SQL compilation error:\ncannot drop all the columns of a table",
            ));
        }
        let names = [renamed, renamed_column];
        self.store_altered([d, s, t], table, names, replaced)?;
        Ok(status.map_or_else(|| Output::status(SUCCESS), |s| Output::status(&s)))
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
            UseTarget::SecondaryRoles(roles) => {
                if let SecondaryRoles::List(names) = &roles {
                    for name in names {
                        if !self.role_exists(name)? {
                            return Err(SfError::new(
                                "002043",
                                "02000",
                                "SQL compilation error:\nObject does not exist, or operation \
                                 cannot be performed.",
                            ));
                        }
                    }
                }
                self.context.secondary_roles = match roles {
                    // A role named twice is in use once (not recorded).
                    SecondaryRoles::List(mut names) => {
                        let mut seen = std::collections::BTreeSet::new();
                        names.retain(|n| seen.insert(n.clone()));
                        SecondaryRoles::List(names)
                    }
                    other => other,
                };
            }
        }
        Ok(Output::status(SUCCESS))
    }
}

/// Changes the kept text of a tag or a policy. One that is not as written, or
/// can't be read, stays as it was.
fn alter_text(object: &mut CatalogObject, change: &TextAlter) {
    let text = object.definition.as_deref().unwrap_or_default();
    let written = object.properties.contains_key(typed::AS_WRITTEN);
    if let Some(text) = written.then(|| altered_text(text, change)).flatten() {
        object.definition = Some(text).filter(|text| !text.is_empty());
    } else {
        left_as_it_was(object);
    }
}

/// Marks that an `ALTER` succeeded and changed nothing here, so that `GET_DDL`
/// refuses the object and doesn't write its old text. Whether it is one of the
/// types that need the mark.
fn left_as_it_was(object: &mut CatalogObject) -> bool {
    let kind = object.key.kind.as_str();
    (kind == "TAG" || typed::POLICIES.contains(&kind))
        && object.properties.remove(typed::AS_WRITTEN).is_some()
}

/// What Snowflake says to `ALTER NETWORK RULE ... RENAME TO`.
fn no_new_name() -> SfError {
    let detail = "Unsupported feature 'renaming NETWORK_RULE'.";
    SfError::new("000002", "0A000", detail)
}

/// `SET SECURE` or `UNSET SECURE`.
fn set_secure(object: &mut CatalogObject, secure: bool) {
    let words = object.properties.remove("MODIFIERS").unwrap_or_default();
    let mut words: Vec<&str> = words
        .split(' ')
        .filter(|word| !word.is_empty() && *word != "SECURE")
        .collect();
    if secure {
        words.push("SECURE");
    }
    if !words.is_empty() {
        object
            .properties
            .insert("MODIFIERS".into(), words.join(" "));
    }
}
