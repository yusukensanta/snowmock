//! Sessions and the query lifecycle.
//!
//! The service is transport-agnostic: the HTTP server (and later the in-process
//! Node addon) turns requests into calls on [`Service`], and maps the results
//! to the wire format. Nothing here knows about HTTP or JSON.
//!
//! Like Snowflake's cloud services layer, the service runs metadata-only work
//! itself; queries that need data will be handed to a warehouse from M2 on.

mod as_resource;
mod as_resource_routine;
mod as_resource_stage;
mod as_resource_table;
mod as_resource_task;
mod as_resource_view;
mod as_resource_warehouse;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod as_text_tests;
#[cfg(test)]
mod cancel_tests;
mod catalog_exec;
#[cfg(test)]
mod change_log_tests;
mod clone_exec;
mod constraints;
mod consuming;
mod context;
#[cfg(test)]
mod context_query_tests;
#[cfg(test)]
mod context_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod cte_scope_tests;
mod data_exec;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod default_type_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod detect_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod directed_join_tests;
mod explain;
#[cfg(test)]
mod explain_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod format_tests;
mod function_calls;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod function_tests;
mod gate;
mod get_ddl;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod get_ddl_object_tests;
mod get_ddl_objects;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod get_ddl_routine_tests;
mod get_ddl_routines;
#[cfg(test)]
mod get_ddl_tests;
mod grant_exec;
mod immediate;
mod info_schema;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod nth_from_tests;
#[cfg(test)]
mod old_versions_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod pipe_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod pivot_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod position_tests;
mod queue;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod resample_tests;
mod results;
mod running;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod sample_tests;
mod scripting;
mod sequences;
#[cfg(test)]
mod session_format_tests;
mod show_exec;
mod stage_exec;
mod statements;
mod stream_show;
#[cfg(test)]
mod stream_show_tests;
mod stream_turns;
mod streams;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod table_query_tests;
mod table_writes;
mod tag_rows;
#[cfg(test)]
mod task_clause_tests;
#[cfg(test)]
mod task_finalize_tests;
mod task_rows;
mod task_schedule;
mod tasks;
mod temporary;
mod txn;
mod upgrade;
mod variables;
mod view_memo;
mod views;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use snowmock_catalog::ObjectKey;
use snowmock_catalog::parameters::{self, Literal, LiteralKind};
use snowmock_catalog::{MemoryStore, MetadataStore};
use snowmock_core::stack::{on_own_stack, on_stack};
use snowmock_core::{Clock, Ident, SfError, SfResult, SfType, Timestamp, Value};
pub use snowmock_sql::SecondaryRoles;
use snowmock_sql::{
    Compiled, ConstExpr, ConstItem, ContextFunction, MergeStatement, SessionChange, SessionValue,
    TableChange, is_large, stack_size,
};

use gate::{Lane, Turn};
pub use queue::{Places, Queued};
pub use running::Admitted;

pub use snowmock_exec::ScanStats;
pub use snowmock_sql::redact_for_log;
pub use snowmock_storage::stage::StagedFile;
pub use stage_exec::{Download, Stored, Transfer, Upload};
use stage_exec::{Staging, unload};
use statements::{Naming, Ran};

/// The most values that a short statement binds as arrays.
const SHORT_BINDS: usize = 500;

const STATEMENT_TIMEOUT: &str = "STATEMENT_TIMEOUT_IN_SECONDS";

/// The seconds of a value of [`STATEMENT_TIMEOUT`]. Zero stands for the longest time
/// there is.
fn timeout_seconds(value: Option<&String>) -> Option<u64> {
    let value = value.and_then(|v| v.parse::<u64>().ok())?;
    Some(if value == 0 { 604_800 } else { value })
}

fn session_timeout(session: &Session) -> Option<u64> {
    let value = snowmock_catalog::parameters::effective(&session.parameters, STATEMENT_TIMEOUT);
    timeout_seconds(value.as_ref())
}

fn micros_of(seconds: u64) -> i64 {
    i64::try_from(seconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000)
}

/// Whether the arrays of `binds` alone make their statement large.
fn is_large_bound(binds: &BTreeMap<usize, Bind>) -> bool {
    let arrays = binds.values().filter_map(|b| b.array.as_ref());
    arrays.map(Vec::len).sum::<usize>() > SHORT_BINDS
}

/// Who is logging in. snowmock accepts any password: it is a test tool, not a
/// security boundary (see SECURITY.md).
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    /// Account identifier sent by the client.
    pub account: Option<String>,
    /// User name.
    pub user: Option<String>,
}

/// Context the client asked for at login (all optional).
#[derive(Debug, Clone, Default)]
pub struct RequestedContext {
    /// Role to use.
    pub role: Option<String>,
    /// Warehouse to use.
    pub warehouse: Option<String>,
    /// Database to use.
    pub database: Option<String>,
    /// Schema to use.
    pub schema: Option<String>,
    /// Session parameters the client sent (`SESSION_PARAMETERS`) in the order
    /// sent, names as sent and values as text. Unknown names and values of the
    /// wrong type are dropped at login without an error.
    pub parameters: Vec<(String, String)>,
    /// The client's name and version, for `CURRENT_CLIENT`.
    pub client: Option<String>,
    /// The address the client connected from, for `CURRENT_IP_ADDRESS`.
    pub ip_address: Option<String>,
}

/// The current role, warehouse, database and schema of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    /// The user who logged in.
    pub user: String,
    /// Current role; never empty (defaults to PUBLIC).
    pub role: String,
    /// The roles in use beside it, as `USE SECONDARY ROLES` last said.
    pub secondary_roles: SecondaryRoles,
    /// Current warehouse, if any.
    pub warehouse: Option<String>,
    /// Current database, if any.
    pub database: Option<String>,
    /// Current schema, if any.
    pub schema: Option<String>,
}

/// Which texts run their statements, none of which can run such a text again.
#[derive(Debug, Default, Clone, Copy)]
struct RunningTexts {
    /// A script file.
    file: bool,
    /// One with the pipe operator, which would else nest until the stack is gone.
    chain: bool,
}

#[derive(Debug)]
struct Session {
    id: u64,
    account: String,
    user: String,
    master_token: String,
    /// The client's name and version, and its address.
    client: Option<String>,
    ip_address: Option<String>,
    context: SessionContext,
    /// The text of the statement that runs, for `CURRENT_STATEMENT`.
    statement: String,
    /// Session-level parameter values, by upper-case name.
    parameters: BTreeMap<String, String>,
    /// What the parameters that the running request has set were before it.
    overridden: BTreeMap<&'static str, Option<String>>,
    /// Variables made with `SET`, by canonical name.
    variables: variables::Variables,
    /// The ids of its statements, for `LAST_QUERY_ID`.
    queries: Vec<uuid::Uuid>,
    /// How they ended, shared with [`OpenSession`].
    statuses: Statuses,
    /// How many blocks and procedures run inside each other.
    blocks: usize,
    /// The texts whose statements run.
    running_texts: RunningTexts,
    /// Whether one of them is a procedure with the rights of its owner.
    owners_rights: bool,
    /// The session's transaction, open or not.
    txn: txn::Transaction,
    /// Whether it can still run statements.
    life: Life,
    /// The token of the request that runs.
    running: snowmock_core::Cancel,
    /// Whether this is the session of a function, which runs inside a statement.
    part_of_a_statement: bool,
    /// The query id of that request, until a statement takes it.
    next_id: Option<String>,
    /// What `AT (STATEMENT => …)` can do with the statement that ran last.
    naming: Naming,
    /// What the running statement cancelled before it got the session.
    ahead: running::Ahead,
    /// The session's own tables, stages and file formats.
    temporary: temporary::Temporary,
}

/// Whether a session can run statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    Open,
    /// A statement that waited for the session would find the tables that its temporary
    /// ones hid.
    Closed,
    /// A statement left it half way.
    Broken,
}

/// The statements of a session that ended, with the error of one that failed.
type Statuses = Arc<Mutex<HashMap<uuid::Uuid, Option<SfError>>>>;

/// A session that is being closed, which no statement uses any more.
#[derive(Debug)]
pub struct Closing(tokio::sync::OwnedMutexGuard<Session>);

/// How a statement ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryStatus {
    /// It ran.
    Succeeded,
    /// It failed, with this error.
    Failed(SfError),
    /// It runs, or waits to run.
    Running,
}

/// A session and what is known of it without waiting for its statement.
#[derive(Debug)]
struct OpenSession {
    id: u64,
    /// Its user, who may ask how the statements of another session ended.
    user: String,
    /// How its statements ended, to be read while one runs.
    statuses: Statuses,
    /// When the client was last heard of. Not with the session, which a running statement
    /// locks: a heartbeat must not wait for that.
    last_seen: Mutex<Timestamp>,
    session: Arc<tokio::sync::Mutex<Session>>,
}

impl Session {
    /// Fails when the request was cancelled. What the statements before this one have
    /// changed stays, so from here on it can be cancelled again. A function runs inside a
    /// statement, so it leaves that as it was.
    fn between_statements(&self) -> SfResult<()> {
        if !self.part_of_a_statement {
            self.running.next_statement();
        }
        self.running.check()
    }

    /// The effective `TIMEZONE`: the value set for the session, or the default.
    /// User and account levels are not consulted: the logged-in user is not a
    /// catalog object, and `ALTER ACCOUNT SET` is not supported.
    fn time_zone(&self) -> String {
        time_zone(&self.parameters)
    }

    /// Sets the parameters of one request, until
    /// [`Self::restore_parameters`].
    fn override_parameters(&mut self, sent: &[(String, String)]) -> SfResult<()> {
        let values = parameters::request_values(sent)?;
        // Whether a transaction stays open after the statement isn't known.
        let autocommit = self.autocommit().to_string();
        if values
            .iter()
            .any(|(name, value)| *name == "AUTOCOMMIT" && *value != autocommit)
        {
            return Err(SfError::not_supported("AUTOCOMMIT for one statement"));
        }
        for (name, value) in values {
            let before = self.parameters.insert(name.to_string(), value);
            // One name in two spellings: the first saw the session's value.
            self.overridden.entry(name).or_insert(before);
        }
        Ok(())
    }

    fn restore_parameters(&mut self) {
        for (name, before) in std::mem::take(&mut self.overridden) {
            match before {
                Some(value) => self.parameters.insert(name.to_string(), value),
                None => self.parameters.remove(name),
            };
        }
    }

    /// The effective `AUTOCOMMIT`, looked up like the time zone.
    fn autocommit(&self) -> bool {
        autocommit(&self.parameters)
    }
}

/// The statements to run one by one, when `MULTI_STATEMENT_COUNT` asks for several:
/// `None` for a request that runs as one statement, as each does with the default of 1.
/// `0` takes any number; another count must be the number that there is. A lone
/// statement is held to the count of its request only: one of the session would refuse
/// also the `ALTER SESSION` that sets it back.
fn parts(session: &Session, sql: &str, mode: Mode) -> SfResult<Option<Vec<String>>> {
    const NAME: &str = "MULTI_STATEMENT_COUNT";
    let count = snowmock_catalog::parameters::effective(&session.parameters, NAME)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1);
    if count == 1 || mode != Mode::Execute {
        return Ok(None);
    }
    let parts = snowmock_sql::script::statements(sql);
    let asked = parts.len() > 1 || session.overridden.contains_key(NAME);
    if count != 0 && parts.len() != count && asked && !parts.is_empty() {
        return Err(SfError::new(
            "000008",
            "0A000",
            format!(
                "Actual statement count {} did not match the desired statement count {count}.",
                parts.len()
            ),
        ));
    }
    Ok(Some(parts).filter(|parts| parts.len() > 1))
}

/// The effective `TIMEZONE` among session-level `parameters`: the value sent
/// at login or set by `ALTER SESSION`, or the default.
pub(crate) fn time_zone(parameters: &BTreeMap<String, String>) -> String {
    snowmock_catalog::parameters::effective(parameters, "TIMEZONE").unwrap_or_default()
}

/// The effective `AUTOCOMMIT` among session-level `parameters`.
pub(crate) fn autocommit(parameters: &BTreeMap<String, String>) -> bool {
    snowmock_catalog::parameters::effective(parameters, "AUTOCOMMIT").as_deref() != Some("false")
}

/// The effective `WEEK_START` among session-level `parameters`: 0 to 7, as
/// the parameter rules already keep it, or the default 0.
pub(crate) fn week_start(parameters: &BTreeMap<String, String>) -> u8 {
    snowmock_catalog::parameters::effective(parameters, "WEEK_START")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// The parameters that a response reports for drivers to write values with.
const OUTPUT_FORMATS: [&str; 6] = [
    "DATE_OUTPUT_FORMAT",
    "TIME_OUTPUT_FORMAT",
    "TIMESTAMP_OUTPUT_FORMAT",
    "TIMESTAMP_NTZ_OUTPUT_FORMAT",
    "TIMESTAMP_LTZ_OUTPUT_FORMAT",
    "TIMESTAMP_TZ_OUTPUT_FORMAT",
];

/// The effective value of each of [`OUTPUT_FORMATS`].
fn output_formats(parameters: &BTreeMap<String, String>) -> Vec<(&'static str, String)> {
    let value = |name| snowmock_catalog::parameters::effective(parameters, name);
    OUTPUT_FORMATS
        .into_iter()
        .map(|name| (name, value(name).unwrap_or_default()))
        .collect()
}

/// The effective `*_INPUT_FORMAT` and `*_OUTPUT_FORMAT`.
pub(crate) fn formats(parameters: &BTreeMap<String, String>) -> snowmock_exec::SessionFormats {
    snowmock_exec::SessionFormats::new(|name| {
        snowmock_catalog::parameters::effective(parameters, name).unwrap_or_default()
    })
}

/// The effective `WEEK_OF_YEAR_POLICY`: 0 or 1, by default 0.
pub(crate) fn week_of_year_policy(parameters: &BTreeMap<String, String>) -> u8 {
    snowmock_catalog::parameters::effective(parameters, "WEEK_OF_YEAR_POLICY")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Result of a successful login.
#[derive(Debug, Clone)]
pub struct LoginOutcome {
    /// Token the client sends with every request.
    pub session_token: String,
    /// Token used to renew the session token.
    pub master_token: String,
    /// Numeric session id (`CURRENT_SESSION()`).
    pub session_id: u64,
    /// Canonical user name.
    pub user: String,
    /// Context after login.
    pub context: SessionContext,
    /// The session's effective `TIMEZONE`, which drivers use to render
    /// `TIMESTAMP_LTZ` values.
    pub time_zone: String,
    /// The session's effective `*_OUTPUT_FORMAT` parameters, by name.
    pub output_formats: Vec<(&'static str, String)>,
    /// The session's effective `AUTOCOMMIT`, which drivers take over as their
    /// connection's.
    pub autocommit: bool,
}

/// One result column.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// Name as the client sees it.
    pub name: String,
    /// Type of the column.
    pub ty: SfType,
    /// Whether the column may contain NULL.
    pub nullable: bool,
}

/// What kind of statement ran. The server reports it as the response's
/// `statementTypeId`, which clients use to tell queries from DML and DDL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    /// A query (`SELECT`).
    Select,
    /// A request of several statements.
    Multi,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `MERGE`.
    Merge,
    /// `TRUNCATE TABLE`.
    Truncate,
    /// `CREATE DATABASE`.
    CreateDatabase,
    /// `CREATE TABLE`.
    CreateTable,
    /// `CREATE ROLE`.
    CreateRole,
    /// `ALTER ROLE ... RENAME TO`.
    RenameRole,
    /// `DROP ROLE`.
    DropRole,
    /// `CREATE VIEW` (secure or not).
    CreateView,
    /// `CREATE` of any other object type (schema, warehouse, ...).
    CreateOther,
    /// `ALTER TABLE` whose every change is `ADD COLUMN`.
    AlterTableAddColumn,
    /// `ALTER TABLE` whose every change is `DROP COLUMN`.
    AlterTableDropColumn,
    /// `ALTER TABLE ... RENAME COLUMN`.
    AlterTableRenameColumn,
    /// Any other `ALTER`.
    AlterOther,
    /// `DROP` of any object type.
    Drop,
    /// `UNDROP`.
    Undrop,
    /// `USE` of any target.
    Use,
    /// `SHOW`.
    Show,
    /// `DESCRIBE`.
    Describe,
    /// `BEGIN`.
    Begin,
    /// `COMMIT`.
    Commit,
    /// `ROLLBACK`.
    Rollback,
    /// `SET` of session variables.
    SetVariable,
    /// `UNSET` of session variables.
    UnsetVariable,
    /// `ALTER SESSION`.
    AlterSession,
    /// `INSERT ALL` or `INSERT FIRST`.
    MultiInsert,
    /// `PUT`.
    Put,
    /// `GET`.
    Get,
    /// `LIST`.
    List,
    /// `REMOVE`.
    Remove,
    /// `COPY INTO <table>`.
    CopyInto,
    /// `COPY INTO <location>`.
    Unload,
    /// A block of Snowflake Scripting.
    Block,
    /// `CALL`.
    Call,
    /// `GRANT`.
    Grant,
    /// `REVOKE`.
    Revoke,
}

impl StatementKind {
    /// The kind of a compiled statement.
    pub(crate) fn of(compiled: &Compiled) -> Self {
        match compiled {
            Compiled::ConstSelect(_)
            | Compiled::Query(_)
            | Compiled::InferSchema(_)
            | Compiled::Explain { .. } => Self::Select,
            Compiled::Insert { .. } | Compiled::InsertOverwrite { .. } => Self::Insert,
            Compiled::MultiInsert(_) => Self::MultiInsert,
            Compiled::Merge(merge) => match merge.statement {
                MergeStatement::Merge => Self::Merge,
                MergeStatement::Update => Self::Update,
                MergeStatement::Delete => Self::Delete,
            },
            Compiled::Truncate { .. } => Self::Truncate,
            Compiled::CopyGrants(create) | Compiled::WithOptions(create, _) => Self::of(create),
            Compiled::CreateDatabase { .. } => Self::CreateDatabase,
            Compiled::CreateTable { .. }
            | Compiled::CreateTableAs { .. }
            | Compiled::CreateTableLike { .. }
            | Compiled::CreateTableClone { .. } => Self::CreateTable,
            Compiled::CreateObject { ty, .. } if ty.name == "ROLE" => Self::CreateRole,
            Compiled::CreateObject { ty, .. } if ty.name == "VIEW" => Self::CreateView,
            Compiled::CreateSchema { .. }
            | Compiled::CloneSchema(_)
            | Compiled::CloneDatabase(_)
            | Compiled::CloneObject(_)
            | Compiled::CreateObject { .. } => Self::CreateOther,
            Compiled::AlterTable { changes, .. }
                if !changes.is_empty()
                    && changes
                        .iter()
                        .all(|c| matches!(c, TableChange::AddColumn { .. })) =>
            {
                Self::AlterTableAddColumn
            }
            Compiled::AlterTable { changes, .. }
                if !changes.is_empty()
                    && changes
                        .iter()
                        .all(|c| matches!(c, TableChange::DropColumns { .. })) =>
            {
                Self::AlterTableDropColumn
            }
            Compiled::AlterTable { changes, .. }
                if matches!(changes.as_slice(), [TableChange::RenameColumn { .. }]) =>
            {
                Self::AlterTableRenameColumn
            }
            Compiled::AlterObject {
                ty,
                action: snowmock_sql::ObjectAlter::RenameTo(_),
                ..
            } if ty.name == "ROLE" => Self::RenameRole,
            Compiled::AlterTable { .. }
            | Compiled::AlterObject { .. }
            | Compiled::CommentContainer { .. }
            | Compiled::SetRetention { .. } => Self::AlterOther,
            Compiled::DropObject { ty, .. } if ty.name == "ROLE" => Self::DropRole,
            Compiled::Drop { .. } | Compiled::DropObject { .. } => Self::Drop,
            Compiled::UndropObject { .. }
            | Compiled::UndropTable(_)
            | Compiled::UndropSchema(_)
            | Compiled::UndropDatabase(_) => Self::Undrop,
            Compiled::Use(_) => Self::Use,
            Compiled::ShowDatabases(_)
            | Compiled::ShowSchemas { .. }
            | Compiled::ShowTables { .. }
            | Compiled::ShowRelations { .. }
            | Compiled::ShowColumns { .. }
            | Compiled::ShowKeys { .. }
            | Compiled::ShowTerse(_)
            | Compiled::ShowAsResource(_)
            | Compiled::ShowParameters { .. }
            | Compiled::ShowVariables(_)
            | Compiled::ShowGrants(_)
            | Compiled::ShowObjects { .. } => Self::Show,
            Compiled::Grant(grant) if grant.revoke => Self::Revoke,
            Compiled::Grant(_) => Self::Grant,
            Compiled::SetVariables(_) | Compiled::SetVariablesFromQuery { .. } => Self::SetVariable,
            Compiled::UnsetVariables(_) => Self::UnsetVariable,
            Compiled::AlterSession(_) => Self::AlterSession,
            Compiled::DescribeTable(_)
            | Compiled::DescribeTableStage { .. }
            | Compiled::DescribeContainer { .. }
            | Compiled::DescribeObject { .. } => Self::Describe,
            Compiled::Begin => Self::Begin,
            Compiled::EndTransaction { commit: true } => Self::Commit,
            Compiled::EndTransaction { commit: false } => Self::Rollback,
            Compiled::Put(_) => Self::Put,
            Compiled::Get(_) => Self::Get,
            Compiled::List(_) => Self::List,
            Compiled::Remove(_) => Self::Remove,
            Compiled::CopyInto(_) => Self::CopyInto,
            Compiled::Unload(_) => Self::Unload,
        }
    }
}

/// Result of a successful statement.
#[derive(Debug, Clone)]
pub struct QueryOutcome {
    /// Query id, as it will appear in query history.
    pub query_id: String,
    /// Kind of statement.
    pub kind: StatementKind,
    /// Result columns.
    pub columns: Vec<Column>,
    /// Result rows.
    pub rows: Vec<Vec<Value>>,
    /// Session context after the statement.
    pub context: SessionContext,
    /// When the result was ready.
    pub finished_at: Timestamp,
    /// Partitions considered and read, for statements that read tables.
    pub scan: Option<ScanStats>,
    /// Bind positions the statement uses (not how many binds were sent).
    pub bind_count: usize,
    /// Whether a driver may send array binds for this statement.
    pub array_bind_supported: bool,
    /// The session's effective `TIMEZONE`, which drivers use to render
    /// `TIMESTAMP_LTZ` values.
    pub time_zone: String,
    /// The session's effective `*_OUTPUT_FORMAT` parameters, by name.
    pub output_formats: Vec<(&'static str, String)>,
    /// The session's effective `AUTOCOMMIT`, which drivers take over as their
    /// connection's.
    pub autocommit: bool,
    /// For a `PUT` or a `GET`: the transfer the driver is to make. The statement has no rows of its own then; the driver reports
    /// what it transferred.
    pub transfer: Option<Transfer>,
    /// For a request of several statements: the query id and the kind of each, whose
    /// results are read by their ids. Empty otherwise.
    pub statements: Vec<(String, StatementKind)>,
}

/// Whether a statement runs or is only described (see [`Service::describe`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Execute,
    Describe,
}

/// A failed statement: the error plus the query id, which clients show to users.
#[derive(Debug, Clone)]
pub struct QueryError {
    /// What went wrong.
    pub error: SfError,
    /// Id of the failed query, when one was assigned.
    pub query_id: Option<String>,
    /// Whether statements of the same request ran before the one that failed, so that
    /// running the request again would change something twice.
    pub after_others: bool,
}

impl From<SfError> for QueryError {
    fn from(error: SfError) -> Self {
        Self {
            error,
            query_id: None,
            after_others: false,
        }
    }
}

/// A bind variable as clients send it: a Snowflake bind type and the value as
/// text (`None` for NULL), or, for array binding (bulk INSERT), one value per
/// row.
#[derive(Debug, Clone, PartialEq)]
pub struct Bind {
    /// `FIXED`, `REAL`, `TEXT`, `BOOLEAN`, ...
    pub bind_type: String,
    /// The value as text; `None` is NULL.
    pub value: Option<String>,
    /// For array binding: the values, one per row.
    pub array: Option<Vec<Option<String>>>,
    /// Whether the array was read from files that a driver staged.
    pub(crate) staged: bool,
    /// For a variable of a block: its value and type, which are used instead.
    pub(crate) typed: Option<(SfType, Value)>,
}

impl Bind {
    /// A bind of `bind_type` with `value`.
    pub fn new(bind_type: impl Into<String>, value: Option<&str>) -> Self {
        Self {
            bind_type: bind_type.into(),
            value: value.map(str::to_string),
            array: None,
            staged: false,
            typed: None,
        }
    }

    /// An array bind: `values[r]` is the value for row `r`.
    pub fn array(bind_type: impl Into<String>, values: Vec<Option<String>>) -> Self {
        Self {
            bind_type: bind_type.into(),
            value: None,
            array: Some(values),
            staged: false,
            typed: None,
        }
    }

    /// Whether its values are strings as a client sent them.
    pub(crate) fn is_text(&self) -> bool {
        self.bind_type == "TEXT" && self.typed.is_none()
    }

    /// The variable of a block with this type and value.
    pub(crate) fn typed(ty: SfType, value: Value) -> Self {
        let text = match (&value, ty) {
            // `IDENTIFIER(:x)` reads it.
            (Value::Text(text), SfType::Varchar { .. }) => Some(text.clone()),
            _ => None,
        };
        let kind = if matches!(ty, SfType::Varchar { .. }) {
            "TEXT".to_string()
        } else {
            ty.to_string()
        };
        Self {
            typed: Some((ty, value)),
            ..Self::new(kind, text.as_deref())
        }
    }

    /// The column type and value this (scalar) bind stands for.
    fn to_value(&self) -> SfResult<(SfType, Value)> {
        if let Some((ty, value)) = &self.typed {
            let own = match value {
                Value::Text(_) if matches!(ty, SfType::Varchar { .. }) => value.literal_type(),
                _ => None,
            };
            return Ok((own.unwrap_or(*ty), value.clone()));
        }
        if self.array.is_some() {
            return Err(SfError::not_supported(
                "array binding outside INSERT ... VALUES",
            ));
        }
        self.convert(self.value.as_deref())
    }

    /// Converts one value of this bind's type. The type comes from the bind
    /// type, not the value, as in Snowflake.
    pub(crate) fn convert(&self, value: Option<&str>) -> SfResult<(SfType, Value)> {
        let bad = || {
            SfError::new(
                "100038",
                "22018",
                format!(
                    "Numeric value '{}' is not recognized",
                    value.unwrap_or_default()
                ),
            )
        };
        let ty = match self.bind_type.as_str() {
            "FIXED" => SfType::INTEGER,
            "REAL" => SfType::Float,
            "TEXT" => SfType::TEXT,
            "BOOLEAN" => SfType::Boolean,
            "TIMESTAMP_NTZ" => SfType::TimestampNtz { scale: 9 },
            "TIMESTAMP_LTZ" => SfType::TimestampLtz { scale: 9 },
            "TIMESTAMP_TZ" => SfType::TimestampTz { scale: 9 },
            "DATE" => SfType::Date,
            "TIME" => SfType::Time { scale: 9 },
            "BINARY" => SfType::Binary {
                length: snowmock_core::types::MAX_BINARY_LENGTH,
            },
            // No types of a bind, but for a NULL of the latter two (#1361).
            "OBJECT" if value.is_none() => SfType::Object,
            "ARRAY" if value.is_none() => SfType::Array,
            kind @ ("VARIANT" | "OBJECT" | "ARRAY") => {
                return Err(SfError::new(
                    "002040",
                    "42601",
                    format!("SQL compilation error:\nUnsupported data type '{kind}'."),
                ));
            }
            // A NULL without a type (Python, JDBC).
            "ANY" if value.is_none() => SfType::TEXT,
            other => return Err(SfError::not_supported(format!("bind type {other}"))),
        };
        let Some(text) = value else {
            return Ok((ty, Value::Null));
        };
        if matches!(
            ty,
            SfType::Date
                | SfType::Time { .. }
                | SfType::Binary { .. }
                | SfType::TimestampNtz { .. }
                | SfType::TimestampLtz { .. }
                | SfType::TimestampTz { .. }
        ) {
            return bound_value(ty, text).map(|value| match &value {
                // It has the length of its bytes, at least one (#1362).
                Value::Binary(bytes) => {
                    let length = u32::try_from(bytes.len().max(1))
                        .unwrap_or(u32::MAX)
                        .min(snowmock_core::types::MAX_BINARY_LENGTH);
                    (SfType::Binary { length }, value)
                }
                _ => (ty, value),
            });
        }
        let value = match ty {
            SfType::Float => Value::Float(text.trim().parse().map_err(|_| bad())?),
            SfType::Boolean => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Value::Boolean(true),
                "false" | "0" => Value::Boolean(false),
                _ => {
                    return Err(SfError::new(
                        "100037",
                        "22018",
                        format!("Boolean value '{text}' is not recognized"),
                    ));
                }
            },
            SfType::Number { .. } => match Value::parse_number(text.trim()) {
                Some(v @ Value::Number { .. }) => v,
                _ => return Err(bad()),
            },
            _ => Value::text(text),
        };
        // A FIXED bind with decimals keeps them: NUMBER(38, scale).
        let ty = match (&ty, &value) {
            (SfType::Number { .. }, Value::Number { scale, .. }) => SfType::Number {
                precision: 38,
                scale: *scale,
            },
            _ => ty,
        };
        Ok((ty, value))
    }
}

/// The value of a bind of the date, time, binary or timestamp type `ty`, as the drivers
/// send it:
///
/// - `DATE`: milliseconds since 1970. The Go driver keeps the time of day.
/// - `TIME`: nanoseconds since midnight.
/// - `BINARY`: hexadecimal.
/// - timestamps: nanoseconds since 1970 (of the wall clock for a `TIMESTAMP_NTZ`), and
///   for a `TIMESTAMP_TZ` after a space the minutes east of UTC and 1440.
fn bound_value(ty: SfType, text: &str) -> SfResult<Value> {
    let refused = || SfError::not_supported(format!("the bind '{text}' of type {ty}"));
    let nanos = |text: &str| {
        let at = text.parse().map_err(|_| refused())?;
        if snowmock_exec::is_timestamp(at) {
            Ok(at)
        } else {
            Err(refused())
        }
    };
    Ok(match ty {
        SfType::Date => {
            let millis: i64 = text.parse().map_err(|_| refused())?;
            let days = i32::try_from(millis.div_euclid(86_400_000)).map_err(|_| refused())?;
            // 0001-01-01 to 9999-12-31.
            if !(-719_162..=2_932_896).contains(&days) {
                return Err(refused());
            }
            Value::Date(days)
        }
        SfType::Time { .. } => {
            let nanos: u64 = text.parse().map_err(|_| refused())?;
            if nanos >= 86_400_000_000_000 {
                return Err(refused());
            }
            Value::Time(nanos.try_into().map_err(|_| refused())?)
        }
        SfType::Binary { .. } => Value::Binary(hex_bytes(text).ok_or_else(refused)?),
        SfType::TimestampNtz { .. } => Value::TimestampNtz(nanos(text)?),
        SfType::TimestampLtz { .. } => Value::TimestampLtz(nanos(text)?),
        _ => {
            let Some((at, offset)) = text.split_once(' ') else {
                // Snowflake refuses the number without an offset (#1362).
                nanos(text)?;
                return Err(SfError::new(
                    "002086",
                    "22000",
                    format!(
                        "SQL compilation error:\nInvalid bind value ({text}) for type (TIMESTAMP_TZ)."
                    ),
                ));
            };
            let offset: i16 = offset.trim().parse().map_err(|_| refused())?;
            if !(0..=2880).contains(&offset) {
                return Err(refused());
            }
            Value::TimestampTz {
                nanos: nanos(at)?,
                offset_minutes: offset - 1440,
            }
        }
    })
}

/// The bytes that the hexadecimal digits `text` stand for.
fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| char::from(b).to_digit(16);
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| match *pair {
            [high, low] => u8::try_from(digit(high)? * 16 + digit(low)?).ok(),
            _ => None,
        })
        .collect()
}

/// The session for a token that does not exist (never issued, or closed).
fn gone_session() -> SfError {
    SfError::new(
        "390111",
        "08003",
        "Session no longer exists.  New login required to access the service.",
    )
}

/// The snowmock service: sessions and statement execution.
#[derive(Debug)]
pub struct Service {
    clock: Arc<dyn Clock>,
    catalog: Arc<dyn MetadataStore>,
    engine: snowmock_exec::Engine,
    /// The temporary tables of the sessions.
    temporary: Arc<temporary::Sessions>,
    /// Keeps the secrets of stages as v0.18.0 did, to make its data directory.
    #[cfg(test)]
    keeps_secrets: bool,
    /// The files of internal stages, in the same storage as the partitions.
    stages: snowmock_storage::stage::StageStore,
    sessions: RwLock<HashMap<String, Arc<OpenSession>>>,
    next_session_id: AtomicU64,
    /// The results of the last statements, for `RESULT_SCAN`.
    results: results::Kept,
    large: Lane,
    queue: queue::Queue,
    running: running::Running,
    /// Why objects still hold what an older version may have kept.
    kept_secrets: Option<SfError>,
}

/// `000904`, or `None`: a `$n` of a chain stands further back than the statement
/// before the first, which is `000709` (recorded 2026-12-30, #1439).
fn past_the_chain(links: &[snowmock_sql::script::Link]) -> Option<SfError> {
    let mut found = links.iter().enumerate();
    let back = found.find_map(|(at, link)| link.past_the_chain(at))?;
    Some(SfError::new(
        "000904",
        "42000",
        format!(
            "SQL compilation error: error line 0 at position -1\ninvalid identifier 'SQL_PIPE_{back}'"
        ),
    ))
}

/// Whether `sql` is a block, a procedure call or `EXECUTE`, by its first words.
fn runs_statements(sql: &str) -> bool {
    matches!(
        snowmock_sql::first_word(sql).as_deref(),
        Some("CALL" | "EXECUTE")
    ) || snowmock_sql::script::is_block(sql)
        || snowmock_sql::script::is_with_call(sql)
}

impl Service {
    /// Creates a service that reads time from `clock` and keeps metadata in memory.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self::with_catalog(clock, Arc::new(MemoryStore::default()))
    }

    /// Creates a service with the given metadata store.
    #[must_use]
    pub fn with_catalog(clock: Arc<dyn Clock>, catalog: Arc<dyn MetadataStore>) -> Self {
        Self::with_storage(
            clock,
            catalog,
            snowmock_storage::PartitionStore::in_memory(),
        )
    }

    /// Lets one compressed staged file, or one Parquet file, give `bytes` when it is read.
    #[must_use]
    pub fn with_max_staged_file_size(mut self, bytes: u64) -> Self {
        self.stages = self.stages.with_max_decompressed(bytes);
        self
    }

    /// Creates a service with the given metadata store and partition storage
    /// (table data).
    #[must_use]
    pub fn with_storage(
        clock: Arc<dyn Clock>,
        catalog: Arc<dyn MetadataStore>,
        storage: snowmock_storage::PartitionStore,
    ) -> Self {
        // What an older version left in a data directory. Should it fail, the
        // routines stay as they were, which is how they are read without it.
        let _ = upgrade::routines(catalog.as_ref(), clock.now());
        // Keys that an older version kept are gone before anything can show them.
        let mut kept_secrets = None;
        let done = upgrade::secrets(catalog.as_ref()).unwrap_or_else(|error| {
            kept_secrets = Some(SfError::new(
                "SNOWMOCK-0004",
                "HY000",
                format!(
                    "can't remove the passwords and keys that an older version may have kept \
                     in the data directory (ADR 0017): {}",
                    error.message
                ),
            ));
            None
        });
        if let Some(error) = done.as_ref().or(kept_secrets.as_ref()) {
            tracing::warn!(
                code = %error.code,
                message = %error.message,
                "can't remove the keys that an older version may have kept (ADR 0017)"
            );
        }
        // Time Travel knows a table from here on, if nothing was known of it. Without
        // that it fails for the table until the next change.
        if let Err(error) = catalog.begin_histories(clock.now()) {
            tracing::warn!(
                code = %error.code,
                message = %error.message,
                "can't begin the histories of the tables (ADR 0022)"
            );
        }
        let temporary = Arc::new(temporary::Sessions::default());
        let sequences = sequences::CatalogSequences {
            catalog: Arc::clone(&catalog),
            temporary: Arc::clone(&temporary),
            turns: sequences::Turns::default(),
        };
        Self {
            clock,
            stages: storage.stages(),
            #[cfg(test)]
            keeps_secrets: false,
            engine: snowmock_exec::Engine::new(storage)
                .with_sequences(Arc::new(sequences))
                .with_blocks(Arc::new(scripting::BlockFunctions)),
            temporary,
            catalog,
            sessions: RwLock::new(HashMap::new()),
            next_session_id: AtomicU64::new(1),
            results: results::Kept::default(),
            large: Lane::default(),
            queue: queue::Queue::default(),
            running: running::Running::default(),
            kept_secrets,
        }
    }

    /// Fails when the objects of the data directory still hold the passwords
    /// and keys that an older version kept in them, so that a server doesn't
    /// show them.
    ///
    /// # Errors
    /// `SNOWMOCK-0004`.
    pub fn check_data(&self) -> SfResult<()> {
        self.kept_secrets.clone().map_or(Ok(()), Err)
    }

    /// Opens a session.
    ///
    /// # Errors
    /// `390100` when no user name is given, as Snowflake does for bad credentials.
    pub fn login(
        &self,
        creds: &Credentials,
        requested: &RequestedContext,
    ) -> SfResult<LoginOutcome> {
        let user = creds
            .user
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| {
                SfError::new(
                    "390100",
                    "08004",
                    "Incorrect username or password was specified.",
                )
            })?;
        // Like Snowflake, a requested database or schema that does not exist is
        // silently ignored: the session simply has no current one.
        let database = canonical(requested.database.as_ref())
            .map(|db| self.catalog.database(&db).map(|found| found.map(|_| db)))
            .transpose()?
            .flatten();
        let schema = match (&database, canonical(requested.schema.as_ref())) {
            (Some(db), Some(schema)) => self.catalog.schema(db, &schema)?.map(|_| schema),
            (Some(db), None) => self.catalog.schema(db, "PUBLIC")?.map(|s| s.name),
            (None, _) => None,
        };
        let user = Ident::normalize(user).as_str().to_string();
        let stored = self
            .catalog
            .object(&snowmock_catalog::grant::account_key("USER", &user))?;
        let secondary_roles = if stored
            .is_none_or(|user| snowmock_catalog::typed::starts_with_secondary_roles(&user))
        {
            SecondaryRoles::All
        } else {
            SecondaryRoles::None
        };
        let context = SessionContext {
            user,
            role: canonical(requested.role.as_ref()).unwrap_or_else(|| "PUBLIC".to_string()),
            secondary_roles,
            warehouse: canonical(requested.warehouse.as_ref()),
            database,
            schema,
        };
        let session = Session {
            running: snowmock_core::Cancel::default(),
            part_of_a_statement: false,
            next_id: None,
            naming: Naming::default(),
            ahead: running::Ahead::default(),
            id: self.next_session_id.fetch_add(1, Ordering::Relaxed),
            account: Ident::normalize(creds.account.as_deref().unwrap_or("SNOWMOCK"))
                .as_str()
                .to_string(),
            user: context.user.clone(),
            master_token: new_token(),
            client: requested.client.clone(),
            ip_address: requested.ip_address.clone(),
            context: context.clone(),
            statement: String::new(),
            parameters: snowmock_catalog::parameters::session_values(
                requested
                    .parameters
                    .iter()
                    .map(|(name, value)| (name, value)),
            )?,
            overridden: BTreeMap::new(),
            variables: variables::Variables::new(),
            queries: Vec::new(),
            statuses: Statuses::default(),
            running_texts: RunningTexts::default(),
            blocks: 0,
            owners_rights: false,
            txn: txn::Transaction::default(),
            life: Life::Open,
            temporary: temporary::Temporary::new(&self.temporary),
        };
        let outcome = LoginOutcome {
            session_token: new_token(),
            master_token: session.master_token.clone(),
            session_id: session.id,
            user: session.user.clone(),
            context,
            time_zone: session.time_zone(),
            output_formats: output_formats(&session.parameters),
            autocommit: session.autocommit(),
        };
        self.sessions
            .write()
            .map_err(|_| SfError::internal("session store poisoned"))?
            .insert(
                outcome.session_token.clone(),
                Arc::new(OpenSession {
                    id: session.id,
                    user: session.user.clone(),
                    statuses: Arc::clone(&session.statuses),
                    last_seen: Mutex::new(self.clock.now()),
                    session: Arc::new(tokio::sync::Mutex::new(session)),
                }),
            );
        Ok(outcome)
    }

    /// The session of a request, which keeps it alive.
    fn session(&self, token: &str) -> SfResult<Arc<OpenSession>> {
        let session = self
            .sessions
            .read()
            .map_err(|_| SfError::internal("session store poisoned"))?
            .get(token)
            .cloned()
            .ok_or_else(gone_session)?;
        *session
            .last_seen
            .lock()
            .map_err(|_| SfError::internal("session poisoned"))? = self.clock.now();
        Ok(session)
    }

    /// How the statement `id` ended, for a client that asks after sending it
    /// asynchronously. `None` when it isn't known: no statement of this user
    /// had the id, or it still runs.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn query_status(&self, token: &str, id: &str) -> SfResult<Option<QueryStatus>> {
        let open = self.session(token)?;
        let Ok(id) = uuid::Uuid::parse_str(id) else {
            return Ok(None);
        };
        // It notes how it ended before it leaves this list. Looked at first: one that
        // ends between the two looks has its status by then.
        if self.running.is_of(&id.to_string(), &open.user) {
            return Ok(Some(QueryStatus::Running));
        }
        // No session is locked: a status is asked for while statements run.
        let sessions = self
            .sessions
            .read()
            .map_err(|_| SfError::internal("session store poisoned"))?;
        let of_user = sessions.values().filter(|s| s.user == open.user);
        for session in of_user {
            let statuses = session.statuses.lock();
            let statuses = statuses.unwrap_or_else(PoisonError::into_inner);
            if let Some(failed) = statuses.get(&id) {
                return Ok(Some(match failed {
                    Some(error) => QueryStatus::Failed(error.clone()),
                    None => QueryStatus::Succeeded,
                }));
            }
        }
        // That of a session which is closed, while its result is kept.
        Ok(self.results.status(id, &open.user, self.clock.now()))
    }

    /// Notes that the statement `id` of the session `token` failed with `error`,
    /// if nothing is known of how it ended: one that never ran, because it was
    /// cancelled while it waited or because too many waited. A client that
    /// didn't wait for its answer asks for its status.
    pub fn failed_unrun(&self, token: &str, id: &str, error: &SfError) {
        let Ok(id) = uuid::Uuid::parse_str(id) else {
            return;
        };
        // A session that is gone is asked about by nobody.
        let Ok(open) = self.session(token) else {
            return;
        };
        let statuses = open.statuses.lock();
        statuses
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id)
            .or_insert_with(|| Some(error.clone()));
    }

    /// The result of the earlier statement `id`, for a client that fetches it
    /// by its id. No statement runs, so `LAST_QUERY_ID` stays as it was.
    ///
    /// # Errors
    /// `390111` for an unknown session; the statement's own error for one that
    /// failed, `SNOWMOCK-0001` for one whose result wasn't kept, otherwise those
    /// of `RESULT_SCAN`.
    pub fn result(&self, token: &str, id: &str) -> Result<QueryOutcome, QueryError> {
        futures::executor::block_on(tokio::task::unconstrained(self.result_when_free(token, id)))
    }

    /// [`Self::result`], waiting without a thread for the statement that runs.
    ///
    /// # Errors
    /// As that.
    pub async fn result_when_free(
        &self,
        token: &str,
        id: &str,
    ) -> Result<QueryOutcome, QueryError> {
        let failed = |error| QueryError {
            error,
            query_id: Some(id.to_string()),
            after_others: false,
        };
        let status = self.query_status(token, id)?;
        if let Some(QueryStatus::Failed(error)) = status {
            return Err(failed(error));
        }
        let open = self.session(token)?;
        let session = queue::lock(&open).await?;
        let now = self.clock.now();
        let kept = history(&self.results, &session.queries, &session.user)
            .rows(Some(id), now)
            // Another session's statement that ran, with no result kept.
            .map_err(|error| match status {
                Some(QueryStatus::Succeeded) if error.code == "000709" => failed(SfError::not_supported(format!(
                    "the result of query {id}, which was too large or too old to keep, or a file transfer's,"
                ))),
                _ => failed(error),
            })?;
        Ok(QueryOutcome {
            query_id: id.to_string(),
            kind: kept.kind,
            columns: kept.columns.clone(),
            rows: kept.rows.clone(),
            context: session.context.clone(),
            finished_at: now,
            scan: None,
            bind_count: 0,
            array_bind_supported: false,
            time_zone: session.time_zone(),
            output_formats: output_formats(&session.parameters),
            autocommit: session.autocommit(),
            transfer: None,
            statements: kept.statements.clone(),
        })
    }

    /// Keeps a session alive. Doesn't wait for a statement that runs in it.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn heartbeat(&self, token: &str) -> SfResult<()> {
        self.session(token).map(drop)
    }

    /// Closes a session. Closing an unknown session succeeds, as drivers expect.
    ///
    /// # Errors
    /// Only on internal failures.
    pub fn close(&self, token: &str) -> SfResult<()> {
        let closing = self.closing(token);
        let Some(closing) = futures::executor::block_on(tokio::task::unconstrained(closing))?
        else {
            return Ok(());
        };
        self.end(closing)
    }

    /// Takes the session out, so that no request finds it any more, and waits without a
    /// thread for the statements it has. [`Self::end`] then ends it.
    ///
    /// # Errors
    /// Only on internal failures.
    pub async fn closing(&self, token: &str) -> SfResult<Option<Closing>> {
        let closed = self
            .sessions
            .write()
            .map_err(|_| SfError::internal("session store poisoned"))?
            .remove(token);
        let Some(closed) = closed else {
            return Ok(None);
        };
        let session = Arc::clone(&closed.session).lock_owned().await;
        if session.life == Life::Broken {
            session.txn.abandon();
            return Err(SfError::internal("session poisoned"));
        }
        Ok(Some(Closing(session)))
    }

    /// Ends a session that [`Self::closing`] took out.
    ///
    /// # Errors
    /// Only on internal failures.
    pub fn end(&self, Closing(mut session): Closing) -> SfResult<()> {
        session.life = Life::Closed;
        // A transaction that is still open ends without its changes. The session is gone
        // either way: changes that can't be undone exactly stay, and there is nobody left
        // to tell.
        let _ = (session.txn).close(self.catalog.as_ref(), &self.clock);
        session.temporary.end(&self.stages)
    }

    /// Number of open sessions.
    #[must_use]
    pub fn open_sessions(&self) -> usize {
        self.sessions.read().map_or(0, |s| s.len())
    }

    /// Runs one SQL statement in the session identified by `token`.
    ///
    /// # Errors
    /// `390111` for an unknown session; otherwise the compilation or execution
    /// error, with the query id when one was assigned.
    pub fn execute(&self, token: &str, sql: &str) -> Result<QueryOutcome, QueryError> {
        self.execute_with_binds(token, sql, &BTreeMap::new())
    }

    /// Runs one SQL statement with bind variables, keyed by 1-based position.
    ///
    /// # Errors
    /// As [`Self::execute`]; also `002049` when a placeholder has no bind.
    pub fn execute_with_binds(
        &self,
        token: &str,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
    ) -> Result<QueryOutcome, QueryError> {
        self.run(token, sql, binds, None, Mode::Execute)
    }

    /// [`Self::execute_with_binds`] for array binds that the driver has
    /// uploaded as CSV files to `location`, a directory of a stage.
    ///
    /// # Errors
    /// As [`Self::execute_with_binds`], and when the files can't be read.
    pub fn execute_with_staged_binds(
        &self,
        token: &str,
        sql: &str,
        location: &str,
    ) -> Result<QueryOutcome, QueryError> {
        self.run(token, sql, &BTreeMap::new(), Some(location), Mode::Execute)
    }

    /// Compiles one statement and returns its result shape (columns, bind
    /// count, whether array binding works) with no rows, changing nothing:
    /// Snowflake's describe-only request, which drivers send to prepare a
    /// statement. Missing binds are fine here; they describe as NULL.
    ///
    /// # Errors
    /// As [`Self::execute`], for errors found at compile time.
    pub fn describe(
        &self,
        token: &str,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
    ) -> Result<QueryOutcome, QueryError> {
        self.run(token, sql, binds, None, Mode::Describe)
    }

    /// One query request of a driver: [`Self::execute_with_binds`],
    /// [`Self::execute_with_staged_binds`] or [`Self::describe`], with the
    /// parameters that the request sets for its statement alone.
    ///
    /// # Errors
    /// As those, and as `ALTER SESSION` for a parameter's value.
    pub fn execute_request(
        &self,
        token: &str,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        describe_only: bool,
        parameters: &[(String, String)],
    ) -> Result<QueryOutcome, QueryError> {
        let admitted = self.admit(token, None)?;
        self.execute_admitted(
            &admitted,
            token,
            sql,
            binds,
            staged_at,
            describe_only,
            parameters,
        )
    }

    /// [`Self::execute_request`] for a request that [`Self::admit`] has made known.
    ///
    /// # Errors
    /// As that, and `000604` when the request was cancelled before it changed anything.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_admitted(
        &self,
        admitted: &Admitted,
        token: &str,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        describe_only: bool,
        parameters: &[(String, String)],
    ) -> Result<QueryOutcome, QueryError> {
        let mode = if describe_only {
            Mode::Describe
        } else {
            Mode::Execute
        };
        self.run_with(admitted, token, sql, binds, staged_at, mode, parameters)
    }

    fn run(
        &self,
        token: &str,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        let admitted = self.admit(token, None)?;
        self.run_with(&admitted, token, sql, binds, staged_at, mode, &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn run_with(
        &self,
        admitted: &Admitted,
        token: &str,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        mode: Mode,
        parameters: &[(String, String)],
    ) -> Result<QueryOutcome, QueryError> {
        let open = self.session(token)?;
        let session = queue::unless_cancelled(&admitted.cancel, queue::lock(&open))
            .map_err(|error| admitted.failed(error))??;
        self.run_locked(
            admitted, session, None, 0, sql, binds, staged_at, mode, parameters,
        )
    }

    /// [`Self::execute_request`] for a request that has waited ([`Self::queue`]). Nothing
    /// of it waits for its session any more.
    ///
    /// # Errors
    /// As that.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_queued(
        &self,
        queued: Queued,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        describe_only: bool,
        parameters: &[(String, String)],
    ) -> Result<QueryOutcome, QueryError> {
        let mode = if describe_only {
            Mode::Describe
        } else {
            Mode::Execute
        };
        let queue::Parts {
            admitted,
            session,
            turn,
            waited,
            // Its thread is given back when the statement has ended.
            places: _places,
        } = queued.into_parts();
        self.run_locked(
            &admitted, session, turn, waited, sql, binds, staged_at, mode, parameters,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_locked(
        &self,
        admitted: &Admitted,
        mut session: tokio::sync::OwnedMutexGuard<Session>,
        turn: Option<Turn<'static>>,
        // How long the request has waited for a writer's place, in microseconds.
        waited: i64,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        mode: Mode,
        parameters: &[(String, String)],
    ) -> Result<QueryOutcome, QueryError> {
        let session = &mut *session;
        session.running = admitted.cancel.clone();
        session.next_id = Some(admitted.query_id.clone());
        session.ahead = admitted.ahead.clone();
        // Until the end, so that a panic leaves it so.
        session.life = Life::Broken;
        let done = admitted
            .cancel
            .check()
            .and_then(|()| session.override_parameters(parameters))
            .map_err(|error| self.failed_early(session, error, mode))
            .and_then(|()| {
                self.start_timeout(session, &admitted.cancel, waited);
                let done = match parts(session, sql, mode) {
                    Ok(None) => self.run_chain(session, turn, sql, binds, staged_at, mode),
                    Ok(Some(parts)) => {
                        // Each takes the turn that it needs itself.
                        drop(turn);
                        self.run_parts(session, &parts, binds, staged_at)
                    }
                    Err(error) => Err(self.failed_early(session, error, mode)),
                };
                session.restore_parameters();
                done
            });
        session.next_id = None;
        session.ahead = running::Ahead::default();
        session.life = Life::Open;
        done.map_err(|mut failed| {
            // However a block or a wait worded it.
            if admitted.cancel.stopped() {
                failed.error = admitted.cancel.error();
            }
            failed
        })
    }

    /// Runs the statements of a request of several, one after the other, each as a
    /// statement of its own with a query id of its own. The first that fails ends the
    /// request with its error; what the ones before it did stays.
    fn run_parts(
        &self,
        session: &mut Session,
        parts: &[String],
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
    ) -> Result<QueryOutcome, QueryError> {
        let query_id = session.next_id.take().unwrap_or_else(new_query_id);
        let refused = |what: &str| QueryError {
            error: SfError::not_supported(what),
            query_id: Some(query_id.clone()),
            after_others: false,
        };
        if !binds.is_empty() || staged_at.is_some() {
            return Err(refused("bind variables in a request of several statements"));
        }
        let moves_files = |part: &String| {
            let word = snowmock_sql::first_word(part);
            matches!(word.as_deref(), Some("PUT" | "GET"))
        };
        if parts.iter().any(moves_files) {
            return Err(refused("PUT or GET in a request of several statements"));
        }
        let mut statements = Vec::with_capacity(parts.len());
        let ran = parts.iter().try_for_each(|part| {
            let out = self.run_chain(session, None, part, binds, None, Mode::Execute)?;
            statements.push((out.query_id, out.kind));
            Ok::<(), QueryError>(())
        });
        if let Err(failed) = ran {
            let failed = Err(QueryError {
                error: failed.error,
                query_id: Some(query_id),
                after_others: !statements.is_empty(),
            });
            self.keep_parent(session, &failed);
            return failed;
        }
        let status = "Multiple statements executed successfully.";
        let done = Ok(QueryOutcome {
            query_id,
            kind: StatementKind::Multi,
            columns: vec![Column {
                name: "multiple statement execution".to_string(),
                ty: SfType::Varchar {
                    length: 134_217_728,
                },
                nullable: false,
            }],
            rows: vec![vec![Value::text(status)]],
            context: session.context.clone(),
            finished_at: self.clock.now(),
            scan: None,
            bind_count: 0,
            array_bind_supported: false,
            time_zone: session.time_zone(),
            output_formats: output_formats(&session.parameters),
            autocommit: session.autocommit(),
            transfer: None,
            statements,
        });
        self.keep_parent(session, &done);
        done
    }

    /// [`Self::run_chain`] for a chain that `EXECUTE IMMEDIATE` found in a text.
    fn run_text_chain(
        &self,
        session: &mut Session,
        turn: Option<Turn<'static>>,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        if session.running_texts.chain {
            let error = SfError::not_supported(
                "the pipe operator in a text that a statement of the pipe operator runs",
            );
            return Err(self.failed_early(session, error, mode));
        }
        session.running_texts.chain = true;
        let ran = self.run_chain(session, turn, sql, binds, None, mode);
        session.running_texts.chain = false;
        ran
    }

    /// Runs a statement, or one after the other those that the pipe operator
    /// `->>` chains, each a statement of the session with a query id of its own.
    /// The last one has the request's, and its answer is the request's. The first
    /// that fails ends the chain; what those before it did stays.
    fn run_chain(
        &self,
        session: &mut Session,
        turn: Option<Turn<'static>>,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        let Some(links) = snowmock_sql::script::pipe(sql) else {
            return self.run_in(session, turn, sql, binds, staged_at, mode);
        };
        // Each takes the turn that it needs itself.
        drop(turn);
        let refused = if mode == Mode::Describe || !binds.is_empty() || staged_at.is_some() {
            Some(SfError::not_supported(
                "the pipe operator with bind variables, or only described",
            ))
        } else {
            // Nothing runs for a chain with wrong syntax.
            links
                .iter()
                .find_map(|link| self.check_link(link).err())
                .or_else(|| past_the_chain(&links))
        };
        if let Some(error) = refused {
            return Err(self.failed_early(session, error, mode));
        }
        let own = session.next_id.take().unwrap_or_else(new_query_id);
        let mut ran: Vec<String> = Vec::with_capacity(links.len());
        for (at, link) in links.iter().enumerate() {
            let statement =
                link.statement(|back| at.checked_sub(back).map(|before| ran[before].as_str()));
            if at + 1 == links.len() {
                session.next_id = Some(own.clone());
            }
            let done = if let Some(statement) = statement {
                (self.run_in(session, None, &statement, binds, None, mode))
                    .map_err(|failed| failed.error)
            } else {
                // It counts as a statement, though nothing of it runs.
                let none = SfError::new("000709", "02000", "Statement null not found");
                Err(self.failed_early(session, none, mode).error)
            };
            match done {
                Ok(out) if at + 1 == links.len() => return Ok(out),
                Ok(out) => ran.push(out.query_id),
                Err(mut error) => {
                    error.message = format!(
                        "Uncaught exception of type 'STATEMENT_ERROR' on line {} at position {} : {}",
                        link.line, link.position, error.message
                    );
                    let failed = Err(QueryError {
                        error: error.clone(),
                        query_id: Some(own.clone()),
                        after_others: at > 0,
                    });
                    session.next_id = None;
                    self.keep_parent(session, &failed);
                    return failed;
                }
            }
        }
        Err(self.failed_early(session, SfError::internal("an empty chain"), mode))
    }

    /// Fails for a link of the pipe operator that can't be read, or that moves
    /// files.
    fn check_link(&self, link: &snowmock_sql::script::Link) -> SfResult<()> {
        let outline = link.outline();
        if matches!(
            snowmock_sql::first_word(&outline).as_deref(),
            Some("PUT" | "GET")
        ) {
            return Err(SfError::not_supported("PUT or GET with the pipe operator"));
        }
        // `compile` doesn't read a procedure that a `WITH` declares.
        if snowmock_sql::script::is_with_call(&outline) {
            return Ok(());
        }
        let outline = self.redacted(&outline);
        let read = on_stack(stack_size(&outline), || {
            snowmock_sql::compile(&outline).map(|_| ())
        })?;
        match read {
            Err(error) if snowmock_sql::refused_when_read(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// Keeps the answer of a request of several statements, whose status and result a
    /// driver that didn't wait asks for by its id. It is no statement of the session:
    /// `LAST_QUERY_ID` is that of the last one.
    fn keep_parent(&self, session: &mut Session, done: &Result<QueryOutcome, QueryError>) {
        self.results.keep(session, done, self.clock.now());
        session.queries.pop();
    }

    /// Gives the statement that begins the time that `STATEMENT_TIMEOUT_IN_SECONDS`
    /// leaves it: the session's value, with that of the request, or the warehouse's if
    /// that is shorter. `waited` is the time it has used up of that already, in
    /// microseconds.
    fn start_timeout(&self, session: &Session, cancel: &snowmock_core::Cancel, waited: i64) {
        let of_warehouse = session.context.warehouse.as_ref().and_then(|name| {
            let key = ObjectKey {
                kind: "WAREHOUSE".to_string(),
                database: None,
                schema: None,
                name: name.clone(),
                signature: String::new(),
            };
            let warehouse = self.catalog.object(&key).ok().flatten()?;
            timeout_seconds(warehouse.properties.get(STATEMENT_TIMEOUT))
        });
        let of_session = session_timeout(session);
        let Some(timeout) = of_session.into_iter().chain(of_warehouse).min() else {
            return;
        };
        let now = self.clock.now();
        cancel.set_deadline(now.add_micros(micros_of(timeout) - waited), timeout);
        // One whose time was up while it waited stops before it does anything.
        if waited > 0 {
            cancel.expire(now);
        }
    }

    /// Gives a request that is about to wait for a writer's place the time of its
    /// session or of itself, so that it can time out there, as one that waits for its
    /// table. The warehouse's isn't read here, on an async worker: it counts from when
    /// the statement begins, with the time waited. Returns the seconds given.
    fn time_the_wait(
        &self,
        session: &mut Session,
        parameters: &[(String, String)],
        cancel: &snowmock_core::Cancel,
    ) -> Option<u64> {
        // A refused parameter is what the statement says when it runs.
        session.override_parameters(parameters).ok()?;
        let timeout = session_timeout(session);
        session.restore_parameters();
        let timeout = timeout?;
        let until = self.clock.now().add_micros(micros_of(timeout));
        cancel.set_deadline(until, timeout);
        Some(timeout)
    }

    /// Whether a request is large before it starts, so that it waits for its turn without
    /// a thread ([`Self::queue`]).
    #[must_use]
    pub fn is_large_request(
        &self,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
    ) -> bool {
        // A block, a procedure and `EXECUTE IMMEDIATE` take no turn of their own: what
        // they run does.
        let takes_none = runs_statements(sql);
        staged_at.is_some() || !takes_none && (is_large_bound(binds) || is_large(sql))
    }

    /// The places that a request takes one of, by its first words, where it may wait in
    /// the middle for another statement that changes a table: it changes rows itself, or
    /// it runs statements, whatever they are. They only pick the thread that the
    /// statement runs on ([`Self::queue`]), never what it answers.
    #[must_use]
    pub fn places_for(&self, sql: &str) -> Option<Places> {
        if runs_statements(sql) {
            Some(Places::Scripts)
        } else {
            snowmock_sql::changes_rows_of_a_table(sql).then_some(Places::Writers)
        }
    }

    /// `sql` without the secrets of stages (ADR 0017).
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn redacted<'a>(&self, sql: &'a str) -> std::borrow::Cow<'a, str> {
        #[cfg(test)]
        if self.keeps_secrets {
            return sql.into();
        }
        snowmock_sql::redact(sql)
    }

    /// [`Self::redacted`], unless only that makes the statement a right one.
    fn clean<'a>(
        &self,
        sql: &'a str,
        session: &Session,
        binds: &BTreeMap<usize, Bind>,
    ) -> SfResult<std::borrow::Cow<'a, str>> {
        let named = |sql: &str| {
            let named = stage_exec::named(sql, binds, &session.variables)
                .ok()
                .flatten();
            named.map_or_else(|| sql.to_string(), |(sql, _)| sql)
        };
        let clean = self.redacted(sql);
        if matches!(clean, std::borrow::Cow::Owned(_))
            && let Some(error) = on_stack(stack_size(sql), || {
                snowmock_sql::refused_as_written(sql, named)
            })?
        {
            return Err(error);
        }
        Ok(clean)
    }

    /// Runs one statement, of a client or of a block, in a session that is locked.
    fn run_in(
        &self,
        session: &mut Session,
        turn: Option<Turn<'static>>,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        staged_at: Option<&str>,
        mode: Mode,
    ) -> Result<QueryOutcome, QueryError> {
        let _current = session.running.enter();
        session
            .between_statements()
            .map_err(|error| self.failed_early(session, error, mode))?;
        // The secrets of a stage go before anything reads the text, so that nothing
        // can keep or repeat them (ADR 0017).
        let clean = self
            .clean(sql, session, binds)
            .map_err(|error| self.failed_early(session, error, mode))?;
        let sql = clean.as_ref();
        // Staged binds are many, so reading them is part of a large statement.
        // The session first: a statement that waits for the one before it in its session
        // must not take a turn that others could use.
        let turn = match turn {
            None if staged_at.is_some() => Some(
                self.large
                    .enter()
                    .map_err(|error| self.failed_early(session, error, mode))?,
            ),
            turn => turn,
        };
        let staged = staged_at
            .map(|location| self.staged_binds(session, location))
            .transpose()
            .map_err(|error| self.failed_early(session, error, mode))?;
        let binds = staged.as_ref().unwrap_or(binds);
        let held = turn;
        let text = immediate::text(sql, binds, &session.variables)
            .map_err(|error| self.failed_early(session, error, mode))?;
        // Also when `EXECUTE IMMEDIATE` found the text in a variable.
        let text = (text
            .as_deref()
            .map(|text| self.clean(text, session, binds))
            .transpose())
        .map_err(|error| self.failed_early(session, error, mode))?;
        // The text that `EXECUTE IMMEDIATE` runs can chain statements too.
        if let Some(chain) = text.as_deref()
            && snowmock_sql::script::pipe(chain).is_some()
        {
            return self.run_text_chain(session, held, chain, binds, mode);
        }
        let sql = text.as_deref().unwrap_or(sql);
        snowmock_sql::check_binary_literals(sql)
            .map_err(|error| self.failed_early(session, error, mode))?;
        if let Some(snowmock_sql::StatementText::File(location)) =
            snowmock_sql::execute_immediate(sql)
                .map_err(|error| self.failed_early(session, error, mode))?
        {
            // Its statements wait for turns of their own, so this one gives its turn up.
            // So do a block and a procedure.
            drop(held);
            return self.run_file(session, &location, mode);
        }
        if snowmock_sql::script::is_block(sql) {
            drop(held);
            return self.block(session, sql, mode);
        }
        if snowmock_sql::first_word(sql).as_deref() == Some("CALL")
            || snowmock_sql::script::is_with_call(sql)
        {
            // `IDENTIFIER(…)` is a name before anything else reads the statement.
            let named = stage_exec::named(sql, binds, &session.variables)
                .map_err(|error| self.failed_early(session, error, mode))?;
            let (sql, binds) = match &named {
                Some((sql, binds)) => (sql.as_str(), binds),
                None => (sql, binds),
            };
            drop(held);
            return self.call(session, sql, binds, mode);
        }
        // Also a statement that calls procedures, which run before it.
        let turn = held.filter(|_| snowmock_sql::script::table_calls(sql).is_empty());
        let called = self
            .with_called_tables(session, sql, mode)
            .map_err(|error| self.failed_early(session, error, mode))?;
        let sql = called.as_deref().unwrap_or(sql);
        // `IDENTIFIER(?)` is a name before the statement is anything else.
        let named = stage_exec::named(sql, binds, &session.variables)
            .map_err(|error| self.failed_early(session, error, mode))?;
        let (sql, binds) = match &named {
            Some((sql, binds)) => (sql.as_str(), binds),
            None => (sql, binds),
        };
        let is_large = turn.is_some() || is_large_bound(binds) || is_large(sql);
        let turn = match turn {
            None if is_large => Some(
                self.large
                    .enter()
                    .map_err(|error| self.failed_early(session, error, mode))?,
            ),
            turn => turn,
        };
        session.statement = context::statement_text(sql).to_string();
        let run = || {
            let began = (mode == Mode::Execute).then(|| self.begins(session));
            let done = self
                .statement(session, sql, binds, mode, turn)
                .map_err(|mut failed| {
                    failed.error.message = snowmock_sql::written_names(&failed.error.message);
                    failed
                });
            if let Some(began) = began {
                self.results.keep(session, &done, self.clock.now());
                self.ran(session, began, &done);
            }
            done
        };
        if is_large {
            on_own_stack(stack_size(sql), run)?
        } else {
            on_stack(stack_size(sql), run)?
        }
    }

    /// What `AT (STATEMENT => …)` has to know of a statement that begins now.
    fn begins(&self, session: &mut Session) -> Option<Ran> {
        session.naming = Naming::Takes;
        let of_temporary = session.temporary.tables.last_moment();
        // A store that can't be read: then the statement is one that nobody knows.
        Some(Ran {
            naming: Naming::Takes,
            versions: [self.catalog.last_moment().ok()?, of_temporary.ok()?],
            at: self.clock.now(),
            session: session.temporary.tables.id(),
            transaction: session.txn.mark().ok()?,
        })
    }

    /// Notes a statement that has ended.
    fn ran(&self, session: &Session, began: Option<Ran>, done: &Result<QueryOutcome, QueryError>) {
        if let Some((mark, versions)) = session.txn.take_committed() {
            self.results.statements.ended(mark, versions);
        }
        let id = match done {
            Ok(outcome) => Some(outcome.query_id.as_str()),
            Err(error) => error.query_id.as_deref(),
        };
        let id = id.and_then(|id| uuid::Uuid::parse_str(id).ok());
        let (Some(id), Some(began)) = (id, began) else {
            return;
        };
        let transaction = match session.naming {
            // A `BEGIN` has it afterwards, a `COMMIT` had it before.
            Naming::Begin | Naming::Transaction => {
                began.transaction.or(session.txn.mark().ok().flatten())
            }
            _ => None,
        };
        let ran = Ran {
            naming: session.naming,
            transaction,
            ..began
        };
        self.results.statements.add(id, ran);
    }

    /// The failure of a statement before it is compiled. It counts as one of the
    /// session.
    fn failed_early(&self, session: &mut Session, error: SfError, mode: Mode) -> QueryError {
        let failed = QueryError {
            error,
            query_id: Some(session.next_id.take().unwrap_or_else(new_query_id)),
            after_others: false,
        };
        if mode == Mode::Execute {
            let began = self.begins(session);
            let failed = Err(failed.clone());
            self.results.keep(session, &failed, self.clock.now());
            self.ran(session, began, &failed);
        }
        failed
    }

    /// `SET v = (SELECT …)`.
    fn set_from_query<'a>(
        &'a self,
        s: &mut Session,
        (names, query): (Vec<String>, snowmock_sql::SqlQuery),
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
        turn: Option<Turn<'a>>,
    ) -> SfResult<StatementOutput> {
        let (session, now) = (s, self.clock.now());
        let by = txn::By::nobody(&self.clock);
        let store = txn::Recording::new(&self.catalog, &session.txn, &session.temporary, by);
        let exec = catalog_exec::CatalogExec {
            store: &store,
            temporary: &session.temporary.tables,
            engine: &self.engine,
            numbers: None,
            binds,
            context: &mut session.context,
            facts: context::facts!(session),
            session_parameters: &session.parameters,
            texts: snowmock_exec::Texts::Session,
            variables: &session.variables,
            history: history(&self.results, &session.queries, &session.user),
            now,
            large: &self.large,
            turn: Cell::new(turn),
            held: RefCell::default(),
            versions: RefCell::default(),
            staging: Some(Staging::new(&session.user, &self.stages, mode)),
            copy_grants: false,
            table_options: snowmock_sql::TableOptions::default(),
            streams: streams::Reads::Within.into(),
        };
        let evaluated = exec.set_values(query, names.len(), mode)?;
        drop(exec);
        if let Some(values) = evaluated {
            for (name, (value, ty)) in names.into_iter().zip(values) {
                variables::set(&mut session.variables, name, value, ty, now);
            }
        }
        let out = catalog_exec::Output::status("Statement executed successfully.");
        Ok((out.columns, out.rows, None))
    }

    /// Puts the text of each `GET_DDL` in its place, when executing.
    fn get_ddls(
        &self,
        session: &mut Session,
        items: &mut [ConstItem],
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
    ) -> SfResult<()> {
        if !items
            .iter()
            .any(|i| matches!(i.expr, ConstExpr::GetDdl { .. }))
        {
            return Ok(());
        }
        let by = txn::By::nobody(&self.clock);
        let store = txn::Recording::new(&self.catalog, &session.txn, &session.temporary, by);
        let mut exec = catalog_exec::CatalogExec {
            store: &store,
            temporary: &session.temporary.tables,
            engine: &self.engine,
            numbers: None,
            binds,
            context: &mut session.context,
            facts: context::facts!(session),
            session_parameters: &session.parameters,
            texts: snowmock_exec::Texts::Session,
            variables: &session.variables,
            history: history(&self.results, &session.queries, &session.user),
            now: self.clock.now(),
            large: &self.large,
            turn: Cell::new(None),
            held: RefCell::default(),
            versions: RefCell::default(),
            staging: None,
            copy_grants: false,
            table_options: snowmock_sql::TableOptions::default(),
            // `GET_DDL` of a view can ask for its columns.
            streams: streams::Reads::Within.into(),
        };
        for item in items {
            if let ConstExpr::GetDdl {
                object_type,
                name,
                full,
            } = &item.expr
            {
                let text = match (name, mode) {
                    (Some(name), Mode::Execute) => Some(exec.get_ddl(object_type, name, *full)?),
                    _ => None,
                };
                // As recorded, nullable only with the third argument.
                item.expr = ConstExpr::Computed {
                    value: Value::opt_text(text),
                    nullable: *full,
                };
            }
        }
        Ok(())
    }

    /// Puts the answers of `GET_DDL` and of the functions that cancel in their places.
    fn calls_of(
        &self,
        session: &mut Session,
        items: &mut [ConstItem],
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
    ) -> SfResult<()> {
        self.get_ddls(session, items, binds, mode)?;
        self.cancel_now(session, items.iter_mut().map(|item| &mut item.expr), mode)
    }

    /// Puts in place of a `SYSTEM$CANCEL_QUERY` or `SYSTEM$CANCEL_ALL_QUERIES` its
    /// answer, after cancelling when executing. snowmock checks no privileges, so the
    /// statements of every session can be cancelled.
    fn cancel_now<'a>(
        &self,
        session: &Session,
        exprs: impl Iterator<Item = &'a mut ConstExpr>,
        mode: Mode,
    ) -> SfResult<()> {
        for expr in exprs {
            self.cancel_one(session, expr, mode)?;
        }
        Ok(())
    }

    fn cancel_one(&self, session: &Session, expr: &mut ConstExpr, mode: Mode) -> SfResult<()> {
        let execute = mode == Mode::Execute;
        let answer = match expr {
            ConstExpr::CancelQuery(None) => None,
            ConstExpr::CancelQuery(Some(id)) => Some(match uuid::Uuid::parse_str(id) {
                Err(_) => "invalid UUID".to_string(),
                Ok(id)
                    if execute
                        && (session.ahead.query(&id.to_string())
                            || self.running.cancel_query(&id.to_string())) =>
                {
                    format!("query [{id}] terminated.")
                }
                Ok(_) => "Identified SQL statement is not currently executing.".to_string(),
            }),
            ConstExpr::CancelAllQueries(None) => Some("invalid session identifier".to_string()),
            ConstExpr::CancelAllQueries(Some(id)) => {
                let sessions = self
                    .sessions
                    .read()
                    .map_err(|_| SfError::internal("session store poisoned"))?;
                // One that logs out has left the sessions while its statement ends.
                let known = sessions.values().any(|s| s.id == *id) || self.running.has(*id);
                Some(if !known {
                    "invalid session id".to_string()
                } else if execute {
                    let cancelled = session
                        .ahead
                        .session(*id)
                        .unwrap_or_else(|| self.running.cancel_session(*id, &session.running));
                    format!("{cancelled} cancelled.")
                } else {
                    String::new()
                })
            }
            _ => return Ok(()),
        };
        *expr = ConstExpr::Computed {
            value: Value::opt_text(answer.filter(|_| execute)),
            nullable: true,
        };
        Ok(())
    }

    /// Runs a statement, a large one in its `turn`, which ends with the statement, or when
    /// the engine has evaluated its plan for a while.
    fn statement(
        &self,
        s: &mut Session,
        sql: &str,
        binds: &BTreeMap<usize, Bind>,
        mode: Mode,
        turn: Option<Turn<'_>>,
    ) -> Result<QueryOutcome, QueryError> {
        let query_id = s.next_id.take().unwrap_or_else(new_query_id);
        let with_id = |error: SfError| QueryError {
            error,
            query_id: Some(query_id.clone()),
            after_others: false,
        };
        // Parses the text once more if it has placeholders, so while a large
        // statement has its turn, and before the compiled one is held (#1227).
        let bind_count = snowmock_sql::bind_count(sql);
        let compiled = snowmock_sql::compile(sql).map_err(with_id)?;
        s.naming = naming(&compiled);
        decide_transaction(sql, &compiled, mode).map_err(with_id)?;
        let (compiled, options) = without_options(compiled);
        let array_bind_supported = compiled.supports_array_binding();
        // From the statement, not its output: a describe-only request reports
        // the same kind as running the statement would.
        let kind = StatementKind::of(&compiled);
        let mut transfer = None;
        let changes_rows = mode == Mode::Execute && changes_rows(kind, &compiled);
        let now = self.clock.now();
        let (columns, rows, scan) = match compiled {
            Compiled::ConstSelect(mut items) => {
                self.calls_of(s, &mut items, binds, mode).map_err(with_id)?;
                const_select((s, self.catalog.as_ref()), items, binds, mode).map_err(with_id)?
            }
            Compiled::SetVariables(mut assignments) => {
                self.cancel_now(s, assignments.iter_mut().map(|(_, expr)| expr), mode)
                    .map_err(with_id)?;
                let from = (&mut *s, self.catalog.as_ref());
                let out = set_variables(from, assignments, binds, mode, now).map_err(with_id)?;
                (out.0, out.1, None)
            }
            Compiled::SetVariablesFromQuery { names, query } => self
                .set_from_query(s, (names, query), binds, mode, turn)
                .map_err(with_id)?,
            Compiled::UnsetVariables(names) => unset_variables(s, &names, mode),
            Compiled::AlterSession(c) => {
                alter_session(s, (&self.catalog, &self.clock), c, mode).map_err(with_id)?
            }
            Compiled::ShowVariables(filter) => show_variables(s, &filter, mode),
            other => {
                let ran =
                    self.run_compiled(s, (sql, &query_id), (other, options), (binds, mode), turn);
                if changes_rows {
                    record_own_transaction(&s.txn, ran.as_ref().err(), now);
                }
                let (out, asked) = ran.map_err(with_id)?;
                transfer = asked;
                (out.columns, out.rows, out.scan)
            }
        };
        Ok(QueryOutcome {
            query_id,
            kind,
            columns,
            rows,
            context: s.context.clone(),
            finished_at: self.clock.now(),
            scan,
            bind_count,
            array_bind_supported,
            time_zone: s.time_zone(),
            output_formats: output_formats(&s.parameters),
            autocommit: s.autocommit(),
            transfer,
            statements: Vec::new(),
        })
    }

    /// Runs a statement against the catalog, from its text (`written`, with the
    /// query's id) once more when it has waited for another one that consumed a
    /// stream it reads ([`stream_turns`]).
    fn run_compiled(
        &self,
        s: &mut Session,
        written: (&str, &str),
        compiled: (Compiled, (bool, snowmock_sql::TableOptions)),
        (binds, mode): (&BTreeMap<usize, Bind>, Mode),
        turn: Option<Turn<'_>>,
    ) -> SfResult<(catalog_exec::Output, Option<stage_exec::Transfer>)> {
        let (sql, query_id) = written;
        let mut next = Some(compiled);
        let is_large = turn.is_some();
        let (mut turn, mut again) = (turn, consuming::Again::default());
        loop {
            let (other, (copy_grants, table_options)) = match next.take() {
                Some(first) => first,
                None => without_options(snowmock_sql::compile(sql)?),
            };
            let session = &mut *s;
            let by = txn::By {
                clock: &self.clock,
                statement: Some(query_id),
                nameable: naming(&other) != Naming::Refuses,
            };
            let store = txn::Recording::new(&self.catalog, &session.txn, &session.temporary, by);
            let reads = streams::Reads::of(&other).when(mode);
            let mut exec = catalog_exec::CatalogExec {
                store: &store,
                temporary: &session.temporary.tables,
                engine: &self.engine,
                numbers: None,
                binds,
                context: &mut session.context,
                facts: context::facts!(session),
                session_parameters: &session.parameters,
                texts: snowmock_exec::Texts::Session,
                variables: &session.variables,
                history: history(&self.results, &session.queries, &session.user),
                now: self.clock.now(),
                large: &self.large,
                turn: Cell::new(turn),
                held: RefCell::default(),
                versions: RefCell::default(),
                staging: Some(Staging::new(&session.user, &self.stages, mode)),
                copy_grants,
                table_options,
                streams: consuming::Use::with(reads, std::mem::take(&mut again)),
            };
            let txn = (&session.txn, &self.clock);
            let around = (session.user.as_str(), &self.stages, txn);
            let ran = match other {
                // Nothing runs, so no transaction begins or ends.
                Compiled::Explain { format, statement } => exec
                    .explain(format, *statement, mode == Mode::Describe)
                    .map(|out| (out, None)),
                other @ Compiled::Unload(_) => {
                    unload::run(&mut exec, other, around, mode, query_id)
                }
                other => grant_exec::run(&mut exec, other, around, mode, &session.account),
            };
            // Another statement consumes a stream that this one read.
            let waits_for = ran.is_err().then(|| exec.streams.start_over()).flatten();
            let Some((streams, along)) = waits_for else {
                return ran;
            };
            // That one can need a turn as a large one. This one can have given
            // its turn up while it was evaluated, and needs one again.
            let had_turn = exec.turn.take().map(drop).is_some() || is_large;
            drop(exec);
            again = along;
            // Nothing of it is written, so it can be cancelled while it waits,
            // also when it has committed a transaction before.
            snowmock_core::cancel::current().next_statement();
            again.turns = stream_turns::StreamTurn::wait_for(streams)?;
            turn = if had_turn {
                Some(self.large.enter()?)
            } else {
                None
            };
        }
    }
}

/// A `CREATE` apart from its `COPY GRANTS` and its settings of the table.
fn without_options(compiled: Compiled) -> (Compiled, (bool, snowmock_sql::TableOptions)) {
    let (compiled, copy_grants) = match compiled {
        Compiled::CopyGrants(create) => (*create, true),
        other => (other, false),
    };
    match compiled {
        Compiled::WithOptions(create, options) => (*create, (copy_grants, options)),
        other => (other, (copy_grants, snowmock_sql::TableOptions::default())),
    }
}

/// A transaction is begun or ended as a whole, so a cancel is decided before it starts.
fn decide_transaction(sql: &str, compiled: &Compiled, mode: Mode) -> SfResult<()> {
    let word = snowmock_sql::first_word(sql);
    // The text can have an empty statement in front (`; rollback`).
    let ends = matches!(compiled, Compiled::Begin | Compiled::EndTransaction { .. });
    if mode == Mode::Execute
        && (ends
            || matches!(
                word.as_deref(),
                Some("BEGIN" | "START" | "COMMIT" | "ROLLBACK")
            ))
    {
        snowmock_core::cancel::commit()?;
    }
    Ok(())
}

/// What `AT (STATEMENT => …)` can do with a statement: it takes one that reads or
/// writes rows or is in a transaction's text, and no DDL, `SHOW`, `DESCRIBE`,
/// `EXPLAIN` or `LIST` and none that is about the session (recorded 2027-01-01 and
/// 2027-01-02). Blocks and calls don't come here, and are taken.
fn naming(compiled: &Compiled) -> Naming {
    match compiled {
        Compiled::Begin => Naming::Begin,
        // Also one that changed no row (recorded 2027-01-02).
        Compiled::EndTransaction { .. }
        | Compiled::Insert { .. }
        | Compiled::InsertOverwrite { .. }
        | Compiled::MultiInsert(_)
        | Compiled::Merge(_)
        | Compiled::CopyInto(_) => Naming::Transaction,
        Compiled::Query(_)
        | Compiled::ConstSelect(_)
        | Compiled::InferSchema(_)
        | Compiled::Truncate { .. }
        | Compiled::Unload(_) => Naming::Takes,
        _ => Naming::Refuses,
    }
}

/// The name that a login asks for, if it does.
fn canonical(name: Option<&String>) -> Option<String> {
    let name = name.filter(|name| !name.is_empty())?;
    Some(Ident::normalize(name).as_str().to_string())
}

/// Whether a statement changes rows, which outside a transaction is one of
/// its own.
fn changes_rows(kind: StatementKind, compiled: &Compiled) -> bool {
    matches!(
        kind,
        StatementKind::Insert
            | StatementKind::MultiInsert
            | StatementKind::Update
            | StatementKind::Delete
            | StatementKind::Merge
            | StatementKind::Truncate
            | StatementKind::CopyInto
    ) || matches!(compiled, Compiled::CreateTableAs { .. })
}

/// Records that such a statement was a transaction, unless one is still open.
/// As recorded, one that fails as it runs counts, and one that doesn't compile
/// doesn't: the codes of the first begin `10`.
fn record_own_transaction(txn: &txn::Transaction, failed: Option<&SfError>, now: Timestamp) {
    if !txn.is_open() && failed.is_none_or(|e| e.code.starts_with("10")) {
        txn.passed(now);
    }
}

fn history<'a>(
    results: &'a results::Kept,
    queries: &'a [uuid::Uuid],
    user: &'a str,
) -> results::History<'a> {
    results::History {
        results,
        queries,
        user,
    }
}

/// Evaluates a constant SELECT (literals, context functions, binds) to its
/// columns and its one row, or no row when describing. A missing bind is
/// `002049` when executing; when describing it is a NULL of type TEXT.
fn const_select(
    from: (&Session, &dyn MetadataStore),
    items: Vec<ConstItem>,
    binds: &BTreeMap<usize, Bind>,
    mode: Mode,
) -> SfResult<StatementOutput> {
    let mut columns = Vec::with_capacity(items.len());
    let mut row = Vec::with_capacity(items.len());
    for item in items {
        let (value, ty, nullable) = const_item(from, item.expr, binds, mode)?;
        columns.push(Column {
            name: item.name,
            ty,
            nullable,
        });
        row.push(value);
    }
    let rows = match mode {
        Mode::Execute => vec![row],
        Mode::Describe => Vec::new(),
    };
    Ok((columns, rows, None))
}

/// One constant expression's value, type and wire nullability.
fn const_item(
    (s, catalog): (&Session, &dyn MetadataStore),
    expr: ConstExpr,
    binds: &BTreeMap<usize, Bind>,
    mode: Mode,
) -> SfResult<(Value, SfType, bool)> {
    // Boolean literals, binds and variables are nullable on the wire, as on
    // Snowflake (#109, #114); a bare NULL literal is a zero-length VARCHAR.
    let boolean_nullable = matches!(
        expr,
        ConstExpr::Literal(Value::Boolean(_)) | ConstExpr::Bind { .. } | ConstExpr::Variable { .. }
    );
    let (value, known_type) = match expr {
        ConstExpr::RoleInSession(name) => {
            let held = context::role_in_session(&s.context, catalog, &name)?;
            return Ok((Value::Boolean(held), SfType::Boolean, false));
        }
        // `Service::cancel_now` has put their answers in their place.
        ConstExpr::CancelAllQueries(_) | ConstExpr::CancelQuery(_) => {
            return Err(SfError::not_supported("SYSTEM$CANCEL here"));
        }
        ConstExpr::Context(f) if context::has_long_type(f) => {
            let value = context::of_session(s, catalog, f)?;
            let length = 134_217_728;
            let nullable = f != ContextFunction::Schemas;
            return Ok((value, SfType::Varchar { length }, nullable));
        }
        ConstExpr::GetDdl { .. } => return Err(SfError::not_supported("GET_DDL here")),
        ConstExpr::Computed { value, nullable } => {
            let length = 134_217_728;
            return Ok((value, SfType::Varchar { length }, nullable));
        }
        ConstExpr::Literal(Value::Null) => (Value::Null, Some(SfType::Varchar { length: 0 })),
        ConstExpr::Literal(v) => (v, None),
        ConstExpr::Typed { value, ty } => (value, Some(ty)),
        ConstExpr::Context(f) => (context::of_session(s, catalog, f)?, None),
        ConstExpr::Bind {
            position,
            placeholder,
        } => match (binds.get(&position), mode) {
            (Some(bind), _) => {
                let (ty, v) = bind.to_value()?;
                (v, Some(ty))
            }
            (None, Mode::Execute) => return Err(placeholder.missing_bind()),
            (None, Mode::Describe) => (Value::Null, Some(SfType::TEXT)),
        },
        ConstExpr::Variable { name, at } => match s.variables.get(&name) {
            Some(v) => (v.value.clone(), Some(v.ty)),
            None => return Err(at.missing_variable(&name)),
        },
        // The name is matched as given: `'a'` does not find `A`.
        ConstExpr::GetVariable(name) => {
            let text = s
                .variables
                .get(&name)
                .and_then(|v| variables::getvariable_text(&v.value));
            return Ok((
                Value::opt_text(text),
                SfType::Varchar {
                    length: 134_217_728,
                },
                true,
            ));
        }
    };
    let ty = known_type
        .or_else(|| value.literal_type())
        .unwrap_or(SfType::TEXT);
    let nullable = (boolean_nullable && ty == SfType::Boolean) || matches!(value, Value::Null);
    Ok((value, ty, nullable))
}

/// `SET`: evaluates every value first, so a failure sets nothing. Describing
/// only checks the values.
fn set_variables(
    (s, catalog): (&mut Session, &dyn MetadataStore),
    assignments: Vec<(String, ConstExpr)>,
    binds: &BTreeMap<usize, Bind>,
    mode: Mode,
    now: Timestamp,
) -> SfResult<(Vec<Column>, Vec<Vec<Value>>)> {
    let mut evaluated = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let (value, ty, _) = const_item((s, catalog), expr, binds, mode)?;
        evaluated.push((name, value, ty));
    }
    if mode == Mode::Execute {
        for (name, value, ty) in evaluated {
            variables::set(&mut s.variables, name, value, ty, now);
        }
    }
    let out = catalog_exec::Output::status("Statement executed successfully.");
    Ok((out.columns, out.rows))
}

/// A statement's columns and rows, and what it scanned.
type StatementOutput = (Vec<Column>, Vec<Vec<Value>>, Option<ScanStats>);

/// The rows of a `SHOW VARIABLES`, or only its columns when describing.
fn show_variables(
    s: &Session,
    filter: &snowmock_catalog::show::ShowFilter,
    mode: Mode,
) -> StatementOutput {
    let rows = match mode {
        Mode::Execute => variables::show_rows(&s.variables, s.id, filter),
        Mode::Describe => Vec::new(),
    };
    (variables::show_columns(), rows, None)
}

/// `UNSET`: a variable that is not set is no error. Describing removes nothing.
fn unset_variables(s: &mut Session, names: &[String], mode: Mode) -> StatementOutput {
    if mode == Mode::Execute {
        for name in names {
            s.variables.remove(name);
        }
    }
    let out = catalog_exec::Output::status("Statement executed successfully.");
    (out.columns, out.rows, None)
}

/// `ALTER SESSION SET` and `UNSET`: every change is checked before any is
/// made. Describing checks the names and is then refused, as on Snowflake
/// (recorded, #255).
fn alter_session(
    s: &mut Session,
    (catalog, clock): (&Arc<dyn MetadataStore>, &Arc<dyn Clock>),
    change: SessionChange,
    mode: Mode,
) -> SfResult<StatementOutput> {
    let changes: Vec<(String, Option<SessionValue>)> = match change {
        SessionChange::Set(set) => set.into_iter().map(|(n, v)| (n, Some(v))).collect(),
        SessionChange::Unset(names) => names.into_iter().map(|n| (n, None)).collect(),
    };
    parameters::check_unique(changes.iter().map(|(name, _)| name.as_str()))?;
    // Every name is checked, and every variable read, before any value is.
    let mut read = Vec::with_capacity(changes.len());
    for (name, value) in changes {
        let param = parameters::session_parameter(&name)?;
        let literal = match value {
            None | Some(SessionValue::Default) => None,
            Some(SessionValue::Literal(literal)) => Some(literal),
            Some(SessionValue::Variable(_)) if mode == Mode::Describe => None,
            Some(SessionValue::Variable(variable)) => {
                Some(variable_literal(&s.variables, &variable, &name)?)
            }
        };
        read.push((param, literal));
    }
    if mode == Mode::Describe {
        return Err(SfError::new(
            "000007",
            "0A000",
            "Statement provided can not be prepared.",
        ));
    }
    for (name, value) in parameters::session_changes(read)? {
        // Turning AUTOCOMMIT on commits the transaction that was opened
        // without it (ADR 0013).
        if name == "AUTOCOMMIT" && value.as_deref() != Some("false") {
            // The session's store, which has its temporary tables too.
            let by = txn::By::nobody(clock);
            let store = txn::Recording::new(catalog, &s.txn, &s.temporary, by);
            s.txn.commit(&store, clock.as_ref())?;
        }
        // It stays, whatever the request set for this statement.
        s.overridden.remove(name);
        match value {
            Some(value) => s.parameters.insert(name.to_string(), value),
            None => s.parameters.remove(name),
        };
    }
    let out = catalog_exec::Output::status("Statement executed successfully.");
    Ok((out.columns, out.rows, None))
}

/// The literal a session variable stands for as the value of `parameter`.
fn variable_literal(
    variables: &variables::Variables,
    variable: &str,
    parameter: &str,
) -> SfResult<Literal> {
    let Some(v) = variables.get(variable) else {
        // Snowflake gives no position here.
        return Err(SfError::new(
            "002211",
            "02000",
            format!(
                "SQL compilation error: error line -1 at position -1\nSession variable '${variable}' does not exist"
            ),
        ));
    };
    let kind = match v.value {
        Value::Null => {
            return Err(SfError::new(
                "001110",
                "42601",
                format!(
                    "SQL compilation error:\nUnsupported type NULL for parameter {parameter} specified with session variable"
                ),
            ));
        }
        Value::Text(_) => LiteralKind::Text,
        Value::Boolean(_) => LiteralKind::Boolean,
        Value::Number { .. } => LiteralKind::Number,
        _ => {
            return Err(SfError::not_supported(
                "ALTER SESSION SET from a variable of this type",
            ));
        }
    };
    let text = variables::text(&v.value).unwrap_or_default();
    Ok(Literal {
        kind,
        value: text.clone(),
        written: text,
    })
}

fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_query_id() -> String {
    uuid::Uuid::new_v4().hyphenated().to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use snowmock_core::{VirtualClock, stack};

    fn service() -> Service {
        Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            0,
        ))))
    }

    /// A service where ANALYTICS."Raw" exists, so the default login sees it.
    fn seeded() -> Service {
        let svc = service();
        let token = svc
            .login(
                &Credentials {
                    account: None,
                    user: Some("setup".into()),
                },
                &RequestedContext::default(),
            )
            .unwrap()
            .session_token;
        for sql in ["create database analytics", "create schema \"Raw\""] {
            svc.execute(&token, sql).unwrap();
        }
        svc.close(&token).unwrap();
        svc
    }

    #[test]
    fn statement_kind_follows_the_compiled_statement() {
        let kind = |sql: &str| StatementKind::of(&snowmock_sql::compile(sql).unwrap());
        assert_eq!(kind("select 1"), StatementKind::Select);
        assert_eq!(
            kind("alter table t add column a int"),
            StatementKind::AlterTableAddColumn
        );
        assert_eq!(
            kind("alter table t add column a int unique"),
            StatementKind::AlterTableAddColumn
        );
        assert_eq!(
            kind("alter table t drop column a"),
            StatementKind::AlterTableDropColumn
        );
        assert_eq!(kind("alter table t rename to u"), StatementKind::AlterOther);
        assert_eq!(
            kind("alter table t rename column a to b"),
            StatementKind::AlterTableRenameColumn
        );
        assert_eq!(kind("create role r"), StatementKind::CreateRole);
        assert_eq!(
            kind("create or replace secure view v as select 1 as a"),
            StatementKind::CreateView
        );
        assert_eq!(
            kind("create materialized view v as select 1 as a"),
            StatementKind::CreateOther
        );
        assert_eq!(kind("create database role r"), StatementKind::CreateOther);
        assert_eq!(kind("undrop dynamic table t"), StatementKind::Undrop);
        assert_eq!(kind("commit"), StatementKind::Commit);
        assert_eq!(kind("rollback"), StatementKind::Rollback);
    }

    /// Statements of every kind that are far too long or too deep, with the code each
    /// fails with.
    fn too_deep() -> Vec<(String, &'static str)> {
        let chain = |count: usize, op: &str, item: &str| vec![item; count].join(op);
        let ors = chain(50_000, " or ", "a = 1");
        let pairs = chain(50_000, " or ", "(a = 1 and b = 2)");
        let sum = chain(20_000, " + ", "1");
        let nested = |open: &str, inner: &str, close: &str| {
            format!("{}{inner}{}", open.repeat(5000), close.repeat(5000))
        };
        let brackets = nested("(", "1", ")");
        let unsupported = "SNOWMOCK-0001";
        vec![
            (format!("select a from deep where {ors}"), "001796"),
            (format!("select a from deep where {pairs}"), "001796"),
            (
                format!("insert into deep select 1, 2 where {ors}"),
                "001796",
            ),
            (format!("set v = (select {ors} from deep)"), "001796"),
            (format!("select {sum}"), unsupported),
            (
                format!("select {}", chain(20_000, " || ", "'a'")),
                unsupported,
            ),
            (format!("select 1{}", "::int".repeat(20_000)), unsupported),
            (format!("insert into deep values ({sum}, 1)"), unsupported),
            (
                format!("insert into deep values ({brackets}, 1)"),
                unsupported,
            ),
            (format!("set v = {brackets}"), unsupported),
            (format!("create table d (a int default {sum})"), unsupported),
            (format!("explain select {brackets}"), unsupported),
            (format!("select {brackets}"), unsupported),
            (
                format!("select {}", nested("not ", "true", "")),
                unsupported,
            ),
            (format!("select {}", nested("abs(", "1", ")")), unsupported),
            (
                format!("select {}", nested("case when true then ", "1", " end")),
                unsupported,
            ),
            (nested("select * from (", "select 1", ")"), unsupported),
            (chain(20_000, " union all ", "select 1"), unsupported),
            (chain(20_000, " except ", "select 1"), unsupported),
            (
                format!("select 1 from {}", chain(20_000, " cross join ", "deep")),
                unsupported,
            ),
            (
                format!("select 1 from {}", chain(20_000, ", ", "deep")),
                unsupported,
            ),
        ]
    }

    #[test]
    fn a_statement_that_is_too_deep_fails_alone() {
        let svc = seeded();
        let (one, other) = (login(&svc).session_token, login(&svc).session_token);
        run(&svc, &one, "create table deep (a int, b int)");
        run(&svc, &one, "insert into deep values (1, 2)");
        for (sql, code) in too_deep() {
            let start = &sql[..sql.len().min(60)];
            for describe in [false, true] {
                let result = if describe {
                    svc.describe(&one, &sql, &BTreeMap::new())
                } else {
                    svc.execute(&one, &sql)
                };
                let Err(QueryError { error, .. }) = result else {
                    panic!("{start}: works, describe {describe}")
                };
                assert_eq!(error.code, code, "{start}: {error}");
            }
            for token in [&one, &other] {
                let out = run(&svc, token, "select 1 + 1");
                assert_eq!(out.rows.len(), 1, "{start}");
            }
        }
        // The text of a view is stored without being parsed.
        let sum = vec!["1"; 20_000].join(" + ");
        run(&svc, &one, &format!("create view v as select {sum} as a"));
        // Nor have the others left anything.
        assert_eq!(run(&svc, &one, "select * from deep").rows.len(), 1);
    }

    /// The sides of an `OR` in brackets join those around it. Kept apart, the engine
    /// converts a text that `b < 9` saves.
    #[test]
    fn an_or_in_brackets_is_one_with_the_or_around_it() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table deep (a int, b int, s varchar)");
        let rows: Vec<_> = (0..200)
            .map(|i| match i % 7 {
                0 => format!("({}, {}, 'x')", i % 37, i % 5),
                _ => format!("({}, {}, '{}')", i % 37, i % 5, i % 13),
            })
            .collect();
        let insert = format!("insert into deep values {}", rows.join(", "));
        run(&svc, &token, &insert);
        let sql = "select a from deep where ((s::int = 20 or a in (10, 3)) and a <> 15) \
                   or (s::int = 9 or b < 9)";
        assert_eq!(run(&svc, &token, sql).rows.len(), 200);
    }

    /// The rewrite of `USING` adds to what was parsed: a key of a full join is read from
    /// each table.
    #[test]
    fn long_chains_of_merged_joins_run_or_fail_alone() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table deep (a int, b int)");
        run(&svc, &token, "insert into deep values (1, 1), (2, 2)");
        let chain = |join: &str, count: usize| {
            let joins: String = (0..count)
                .map(|i| join.replace("deep", &format!("deep t{i}")))
                .collect();
            format!("from deep{joins}")
        };
        for (join, count) in [
            (" join deep using (a)", 200),
            (" natural join deep", 200),
            (" full join deep using (a)", 60),
        ] {
            let out = run(&svc, &token, &format!("select * {}", chain(join, count)));
            assert_eq!(out.rows.len(), 2, "{join}");
        }
        let nested =
            "(select * from ".repeat(20) + "deep" + &" x join deep using (a, b))".repeat(20);
        assert_eq!(
            run(&svc, &token, &format!("select * from {nested}"))
                .rows
                .len(),
            2
        );

        // The columns of these sources aren't known, so a wildcard lists the keys to leave out.
        let f = "table(generator(rowcount => 1))";
        let list = (0..79)
            .map(|i| format!("k{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let joins: Vec<_> = (0..157)
            .map(|i| format!(" join {f} f{i} using ({list})"))
            .collect();
        let joins = joins.concat();
        let wildcards = |count| format!("select {} 1 from {f} f{joins}", "*, ".repeat(count));
        let e = svc.execute(&token, &wildcards(40)).unwrap_err().error;
        assert!(e.message.contains("wildcards"), "{}", e.message);

        let full = chain(" full join deep using (a)", 400);
        let keys = "a, ".repeat(10_000);
        for sql in [
            format!("select a {full}"),
            format!("select 1 {}", chain(" join deep using (a)", 1001)),
            format!("select {keys} 1 {}", chain(" full join deep using (a)", 10)),
        ] {
            let e = svc.execute(&token, &sql).unwrap_err().error;
            assert_eq!(e.code, "SNOWMOCK-0001", "{}", &sql[..60]);
            run(&svc, &token, "select 1");
        }
    }

    /// Each of these ended the process at the size in the comment or a little above it, in a
    /// debug build.
    #[test]
    fn joins_and_unions_run_or_fail_alone() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table deep (a int, b int)");
        run(&svc, &token, "insert into deep values (1, 1), (2, 2)");
        let each = |count: usize, item: &dyn Fn(usize) -> String| -> String {
            (0..count).map(item).collect()
        };
        // 260
        let joins = |count| {
            let joins = each(count, &|i| format!(" join deep t{i} on t{i}.a = t.a"));
            format!("select t.a from deep t{joins}")
        };
        // 39
        let right_nested = |count| {
            let open = each(count, &|i| format!("deep t{i} join ("));
            let close = each(count, &|i| format!(") on t{}.a = t.a", count - 1 - i));
            format!("select t.a from {open}deep t{close}")
        };
        // 14
        let nested = |count| {
            let (open, close) = ("(select x.a from ", " x join deep y on x.a = y.a)");
            format!(
                "select a from {}deep{}",
                open.repeat(count),
                close.repeat(count)
            )
        };
        // 97
        let unions = |count| {
            let query = "select x.a from deep x join deep y on x.a = y.a";
            vec![query; count].join(" union all ")
        };
        for (sql, rows) in [
            (joins(300), 2),
            (right_nested(39), 2),
            (nested(20), 2),
            (unions(200), 400),
        ] {
            assert_eq!(run(&svc, &token, &sql).rows.len(), rows, "{}", &sql[..60]);
        }
        for sql in [joins(2600), right_nested(390), nested(140), unions(1001)] {
            let e = svc.execute(&token, &sql).unwrap_err().error;
            assert_eq!(e.code, "SNOWMOCK-0001", "{}", &sql[..60]);
            run(&svc, &token, "select 1");
        }
    }

    /// The size of the stack comes from the text of a statement, but a DEFAULT can be deeper
    /// than the `INSERT` that reads it.
    #[test]
    fn a_short_insert_reads_a_deep_default() {
        let svc = seeded();
        let token = login(&svc).session_token;
        let casts = "::int".repeat(900);
        let create = format!("create table deep (a int, b int default 7{casts})");
        run(&svc, &token, &create);
        run(&svc, &token, "insert into deep (a) values (1)");
        let out = run(&svc, &token, "select b from deep where b = 7");
        assert_eq!(out.rows.len(), 1);
        run(&svc, &token, "update deep set b = 8");
        run(&svc, &token, "update deep set b = default");
        let out = run(&svc, &token, "select b from deep where b = 7");
        assert_eq!(out.rows.len(), 1);
        // Here the keyword would put the deep tree into the query.
        let sql = "insert into deep values (2, default)";
        let refused = svc.execute(&token, sql).map(|_| ()).unwrap_err();
        assert_eq!(refused.error.code, "SNOWMOCK-0001");
    }

    /// Chains that are each too short to be balanced. 16 of them ended a debug build.
    #[test]
    fn conditions_inside_each_other_run() {
        let svc = seeded();
        let token = login(&svc).session_token;
        let condition = (0..16).fold("1 = 0".to_string(), |inner, level| {
            let op = if level % 2 == 0 { " and " } else { " or " };
            let chain: Vec<_> = (0..498).map(|i| format!("1 <> {i}")).collect();
            format!("({inner}){op}{}", chain.join(op))
        });
        run(&svc, &token, "create table deep (a int)");
        let having = format!("select count(*) from deep having {condition}");
        let out = run(&svc, &token, &having);
        assert_eq!(out.rows.len(), 1);
        run(&svc, &token, &format!("set v = {condition}"));
    }

    #[test]
    fn long_conditions_run() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table deep (a int, b int)");
        run(
            &svc,
            &token,
            "insert into deep values (1, 1), (9999, 9999), (20000, 1), (null, 1)",
        );
        let chain = |op: &str, item: &dyn Fn(usize) -> String| {
            let items: Vec<_> = (0..10_000).map(item).collect();
            items.join(op)
        };
        let ids = |sql: &str, binds: &BTreeMap<usize, Bind>| {
            let out = svc.execute_with_binds(&token, sql, binds).unwrap();
            let rows = out.rows.iter().map(|row| match row[0] {
                Value::Number { unscaled, .. } => unscaled.to_string(),
                ref other => panic!("{other:?}"),
            });
            rows.collect::<Vec<_>>()
        };
        let none = BTreeMap::new();
        let any = chain(" or ", &|i| format!("a = {i}"));
        let query = format!("select a from deep where {any} order by a");
        assert_eq!(ids(&query, &none), ["1", "9999"]);
        let pairs = chain(" or ", &|i| format!("(a = {i} and b = {i})"));
        let query = format!("select a from deep where {pairs} order by a");
        assert_eq!(ids(&query, &none), ["1", "9999"]);
        let all = chain(" and ", &|i| format!("a <> {i}"));
        let query = format!("select a from deep where {all}");
        assert_eq!(ids(&query, &none), ["20000"]);
        let query = format!("select count(*) from deep where not ({any})");
        assert_eq!(ids(&query, &none), ["1"]);

        let bound = chain(" or ", &|i| {
            if i == 9999 {
                "a = ?".into()
            } else {
                format!("a = -{i}")
            }
        });
        let binds = BTreeMap::from([(1, Bind::new("FIXED", Some("20000")))]);
        let query = format!("select a from deep where {bound}");
        assert_eq!(ids(&query, &binds), ["20000"]);
        run(
            &svc,
            &token,
            &format!("insert into deep select a, 7 from deep where {any}"),
        );
        assert_eq!(
            ids("select a from deep where b = 7 order by a", &none),
            ["1", "9999"]
        );
    }

    #[test]
    fn a_short_statement_runs_while_large_ones_wait() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table t (a int, b varchar)");
        let rows: Vec<_> = (0..1000).map(|i| format!("({i}, 'b')")).collect();
        let rows = format!("insert into t values {}", rows.join(", "));
        let sum = format!("insert into t select {}, 'c'", ["1"; 100].join(" + "));
        let waiting = [login(&svc).session_token, login(&svc).session_token];
        std::thread::scope(|scope| {
            let turns = [(); 3].map(|()| svc.large.enter());
            let started: Vec<_> = (0..6)
                .map(|i| {
                    // Three in each session, which one of them locks as it waits.
                    let (token, sql) = [(&waiting[0], &rows), (&waiting[1], &sum)][i % 2];
                    let svc = &svc;
                    scope.spawn(move || svc.execute(token, sql).map(|out| out.rows))
                })
                .collect();
            while svc.large.present() < 5 {
                std::thread::yield_now();
            }
            run(&svc, &token, "insert into t values (1, 'a')");
            svc.heartbeat(&waiting[0]).unwrap();
            svc.heartbeat(&waiting[1]).unwrap();
            let out = run(&svc, &token, "select a from t");
            assert_eq!(out.rows.len(), 1);
            assert!(started.iter().all(|statement| !statement.is_finished()));
            drop(turns);
            for statement in started {
                statement.join().unwrap().unwrap();
            }
        });
        assert_eq!(run(&svc, &token, "select a from t").rows.len(), 3004);
        assert_eq!(svc.large.present(), 0);
    }

    /// More of each than have a turn at once, so that one kept would stop the test.
    #[test]
    fn every_statement_gives_its_turn_back() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table t (a int, b varchar)");
        run(&svc, &token, "insert into t values (1, 'x')");
        let pad = " ".repeat(1000);
        for sql in [
            "select 1",
            "select a from t",
            "select a from t where a not in (1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1)",
            "select a from t where b = getvariable(upper('v'))",
            "insert into t select a, b from t",
            "set v = (select max(b) from t)",
            "unset v",
            "show tables",
            "alter session set timezone = 'UTC'",
            "select 'x",
            "select c from t",
            "select b::int from t",
            "insert into t values ('x', 1)",
        ] {
            for sql in [sql.to_string(), format!("{sql}{pad}")] {
                for _ in 0..10 {
                    let _ = svc.execute(&token, &sql);
                    let _ = svc.describe(&token, &sql, &BTreeMap::new());
                    assert_eq!(svc.large.present(), 0, "{sql}");
                }
            }
        }
    }

    /// The server's threads stay, and the allocator keeps much of what each frees, so none of
    /// them may plan, though they have the stack for an ordinary statement.
    #[test]
    fn no_statement_is_planned_on_the_thread_that_brought_it() {
        let svc = seeded();
        let token = login(&svc).session_token;
        let columns: Vec<_> = (0..600).map(|i| format!("c{i} int")).collect();
        let list = columns.join(", ");
        run(&svc, &token, &format!("create table w ({list})"));
        run(&svc, &token, "create table t (c0 int)");
        run(&svc, &token, "insert into t values (1)");
        let sum = vec!["1"; 90].join(" + ");
        run(
            &svc,
            &token,
            &format!("create table long_default (a int, b int default {sum})"),
        );
        let (engine, own) = ("snowmock-exec", "snowmock-statement");
        let text = format!("select '{}'", "x".repeat(2000));
        let cases = [
            ("select 1", engine),
            ("select * from w", engine),
            ("select * from w a join w b on a.c0 = b.c0", engine),
            ("select * from t a join t b using (c0)", engine),
            ("select c0 from t", engine),
            ("insert into t (c0) values (2)", engine),
            ("select * exclude (c3) from w", own),
            (
                "select a.* exclude (c3) from w a join t b on a.c0 = b.c0",
                own,
            ),
            ("select * rename (c3 as x) from w", own),
            ("select * from w a join w b using (c0)", own),
            ("select a.c0 from w a natural join t b", own),
            ("set v = (select a.c0 from w a natural join t b)", own),
            ("insert into long_default (a) values (1)", own),
            (&format!("select {sum}"), own),
            (&text, own),
        ];
        std::thread::scope(|scope| {
            let server = std::thread::Builder::new()
                .name("server".into())
                .stack_size(stack::ORDINARY);
            let run_all = || {
                stack::this_is_ordinary();
                for (sql, thread) in cases {
                    for describe in [false, true] {
                        let result = if describe {
                            svc.describe(&token, sql, &BTreeMap::new())
                        } else {
                            svc.execute(&token, sql)
                        };
                        assert!(result.is_ok(), "{sql}: {:?}", result.err());
                        // An INSERT is described from its table alone.
                        if !(describe && sql.starts_with("insert")) {
                            let planned = svc.engine.planned_on();
                            assert_eq!(planned.as_deref(), Some(thread), "{sql} {describe}");
                        }
                    }
                }
            };
            server.spawn_scoped(scope, run_all).unwrap();
        });
    }

    /// Snowmock names the columns of such joins, so a short text becomes a large one.
    #[test]
    fn a_join_that_is_written_out_to_many_columns_takes_a_turn() {
        let svc = seeded();
        let token = login(&svc).session_token;
        let columns: Vec<_> = (0..1500).map(|i| format!("c{i} int")).collect();
        run(
            &svc,
            &token,
            &format!("create table w ({})", columns.join(", ")),
        );
        run(&svc, &token, "insert into w (c0) values (1)");
        run(&svc, &token, "create table t (c0 int)");
        run(&svc, &token, "insert into t values (1)");
        let wide = [
            ("select * from w a join w b using (c0)", 2999),
            ("select a.c0 from w a natural join w b", 1),
            ("select * exclude (c0) from w", 1499),
        ];
        std::thread::scope(|scope| {
            let turns = [(); 3].map(|()| svc.large.enter());
            let started = wide.map(|(sql, columns)| {
                let (svc, token) = (&svc, login(&svc).session_token);
                (scope.spawn(move || svc.execute(&token, sql)), columns)
            });
            while svc.large.present() < 6 {
                std::thread::yield_now();
            }
            for sql in [
                "select * from w a join w b on a.c0 = b.c0",
                "select * from t a join t b using (c0)",
            ] {
                assert_eq!(run(&svc, &token, sql).rows.len(), 1, "{sql}");
            }
            assert!(
                started
                    .iter()
                    .all(|(statement, _)| !statement.is_finished())
            );
            drop(turns);
            for (statement, columns) in started {
                assert_eq!(statement.join().unwrap().unwrap().columns.len(), columns);
            }
        });
        assert!(
            svc.execute(&token, "select * from w a join w b using (d)")
                .is_err()
        );
        assert_eq!(svc.large.present(), 0);
    }

    /// In a filter each condition is guarded for each row, elsewhere by those before it.
    #[test]
    fn long_conditions_outside_a_filter_keep_their_order() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table t (id int, s varchar)");
        let rows: Vec<_> = (0..100)
            .map(|i| {
                format!(
                    "({i}, '{}')",
                    if i % 2 == 0 {
                        "x".into()
                    } else {
                        i.to_string()
                    }
                )
            })
            .collect();
        run(
            &svc,
            &token,
            &format!("insert into t values {}", rows.join(", ")),
        );
        for count in [10, 499, 500, 1500] {
            let middle: Vec<_> = (0..count - 3)
                .map(|i| format!("id = {}", 1000 + i))
                .collect();
            let condition = format!(
                "s = 'x' or {} or s <> 'x' or s::int > 5",
                middle.join(" or ")
            );
            for sql in [
                format!("select id, ({condition}) from t"),
                format!(
                    "select id, sum(case when {condition} then 1 else 0 end) from t group by id"
                ),
                format!("select id from t where ({condition}) is not null"),
                format!("select id from t order by ({condition})"),
            ] {
                let out = run(&svc, &token, &sql);
                assert_eq!(out.rows.len(), 100, "{count}: {}", &sql[..60]);
            }
        }
    }

    /// A filter guards each of its conditions, and elsewhere those before one decide.
    #[test]
    fn a_thousand_conditions_that_can_fail_keep_their_order() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table t (id int, s varchar)");
        run(
            &svc,
            &token,
            "insert into t values (1, 'w'), (2, 'x'), (3, 'y'), (4, 'w')",
        );
        for (fail, columns) in [(499, 1), (501, 1), (540, 2), (997, 1)] {
            let conversions: Vec<_> = (0..fail).map(|i| format!("s::int > id * {i}")).collect();
            let condition = format!(
                "(s = 'w' or s = 'x' or s = 'y' or {})",
                conversions.join(" or ")
            );
            let sql = format!("select {} from t", vec![condition; columns].join(", "));
            let out = run(&svc, &token, &sql);
            assert_eq!(out.rows, vec![vec![Value::Boolean(true); columns]; 4]);
        }
    }

    /// The engine evaluates a part in brackets only on the rows that the first condition
    /// leaves open, if they are few. Without the brackets, the second condition of the part
    /// would run on all rows, as the first is NULL for some.
    #[test]
    fn conditions_in_brackets_stay_together() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(
            &svc,
            &token,
            "create table p (id int, kind varchar, val varchar, n int)",
        );
        let mut rows: Vec<_> = (1..=16)
            .map(|i| format!("({i}, 'text', 'word {i}', {i})"))
            .collect();
        rows.push("(17, 'num', '5', null), (18, 'num', null, 3), (19, 'num', '70', 4)".into());
        run(
            &svc,
            &token,
            &format!("insert into p values {}", rows.join(", ")),
        );
        // What each is true for, of the last three rows.
        let cases = [
            ("or", "val::int not between 1 and 10", [0, 0, 1]),
            ("or", "n not between 0 and val::int", [0, 0, 0]),
            ("or", "(n > 3 or val::int > 10)", [0, 0, 1]),
            ("or", "(val::int = 5 or val::int = 6)", [1, 0, 0]),
            ("and", "val::int between 1 and 10", [1, 0, 0]),
            ("and", "(n < 5 and val::int > 10)", [0, 0, 1]),
            ("and", "(val::int <> 5 and val::int <> 6)", [0, 0, 1]),
        ];
        for (op, part, last) in cases {
            // Long ones take seconds in a debug build.
            for (count, places) in [(2, 7), (3, 7), (500, 2)] {
                let (first, other, text) = match op {
                    "or" => ("kind = 'text'", "id = -", 1),
                    _ => ("kind <> 'text'", "id <> -", 0),
                };
                let more: Vec<_> = (2..count).map(|i| format!(" {op} {other}{i}")).collect();
                let c = format!("{first} {op} {part}{}", more.concat());
                let expected = [vec![text; 16], last.to_vec()].concat();
                let numbers = |numbers: &[i64]| {
                    let row = |n: &i64| vec![Value::Text(n.to_string())];
                    numbers.iter().map(row).collect::<Vec<_>>()
                };
                let trues = expected.iter().sum::<i64>();
                let where_true: Vec<_> = (1..)
                    .zip(&expected)
                    .filter(|(_, k)| **k == 1)
                    .map(|(id, _)| id)
                    .collect();
                let mut sizes = vec![19 - trues, trues];
                sizes.retain(|n| *n > 0);
                sizes.sort_unstable();
                // The first row with each result.
                let mut firsts: Vec<_> = [0, 1]
                    .iter()
                    .filter_map(|k| (1..).zip(&expected).find(|(_, e)| *e == k))
                    .map(|(id, _)| id)
                    .collect();
                firsts.sort_unstable();
                for (sql, expected) in [
                    (
                        format!(
                            "select case ({c}) when true then '1' else '0' end from p order by id"
                        ),
                        expected.clone(),
                    ),
                    (
                        format!("select iff({c}, '1', '0') from p order by id"),
                        expected.clone(),
                    ),
                    (
                        format!("select case when {c} then '1' else '0' end from p order by id"),
                        expected.clone(),
                    ),
                    (
                        format!("select sum(iff({c}, 1, 0))::varchar from p"),
                        vec![trues],
                    ),
                    (
                        format!(
                            "select count(*)::varchar from p group by iff({c}, 1, 0) order by count(*)"
                        ),
                        sizes,
                    ),
                    (
                        format!(
                            "select id::varchar from p qualify row_number() over \
                             (partition by iff({c}, 1, 0) order by id) = 1 order by id"
                        ),
                        firsts,
                    ),
                    (
                        format!("select id::varchar from p where iff({c}, 1, 0) = 1 order by id"),
                        where_true,
                    ),
                ]
                .into_iter()
                .take(places)
                {
                    let sql_start: String = sql.chars().take(200).collect();
                    let out = run(&svc, &token, &sql);
                    assert_eq!(out.rows, numbers(&expected), "{count}: {sql_start}");
                }
            }
        }
    }

    /// A list of keys begins with a bracket, and so does a long condition once it is grouped.
    #[test]
    fn long_conditions_can_be_keys_of_grouping_sets() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table t (id int)");
        run(&svc, &token, "insert into t values (1), (2), (null)");
        for (operator, link) in [("=", " or "), ("<>", " and ")] {
            let chain = |count| {
                let conditions = (0..count).map(|i| format!("id {operator} {}", i + 2));
                conditions.collect::<Vec<_>>().join(link)
            };
            for sql in [
                "group by rollup(?)",
                "group by cube(?)",
                "group by rollup((?))",
                "group by rollup(((id = 7) or (?)))",
                "group by rollup(?, id)",
                "group by cube(id, ?)",
                "group by grouping sets (?, ())",
                "group by grouping sets ((?, id), (id))",
            ] {
                let rows = |count| {
                    let keys = sql.replace('?', &chain(count));
                    let sql = format!("select count(*) c, sum(id) from t {keys} order by 1, 2");
                    run(&svc, &token, &sql).rows
                };
                assert_eq!(rows(550), rows(3), "{sql}");
            }
        }
    }

    /// `n = 77` is NULL in a row that nothing before it decides, so the engine evaluates what
    /// comes after it on all rows. The engine drops a second copy of a condition, and does
    /// so wherever it is in a long chain.
    #[test]
    fn a_repeated_condition_is_not_evaluated_again() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(&svc, &token, "create table t (id int, s varchar, n int)");
        run(
            &svc,
            &token,
            "insert into t values (1, 'x', 0), (2, '7', 3), (3, '9', null), (4, 'x', 2),
                (5, null, 1), (6, '3', 0), (7, '100', 5), (8, 'zz', null)",
        );
        for count in [10, 499, 510, 1500] {
            let rest: Vec<_> = (0..count - 6)
                .map(|i| format!("id = {}", 100_000 + i))
                .collect();
            for seven in ["s::int = 7", "7 = s::int", "s::int = 3 + 4"] {
                let c = format!(
                    "s = 'x' or s = 'zz' or n is not null or s::int = 7 or n = 77 or {seven} or {}",
                    rest.join(" or ")
                );
                for (sql, rows) in [
                    (format!("select id, ({c}) q from t"), 8),
                    (format!("select ({c}) q, count(*) from t group by q"), 2),
                    (format!("select sum(case when {c} then 1 end) from t"), 1),
                    (format!("select id from t where ({c}) is not null"), 7),
                    (
                        format!("select id, count(*) over (partition by ({c})) from t"),
                        8,
                    ),
                ] {
                    let out = run(&svc, &token, &sql);
                    assert_eq!(out.rows.len(), rows, "{count} {seven}: {}", &sql[..40]);
                }
            }
        }
    }

    fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
        svc.execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn status(svc: &Service, token: &str, sql: &str) -> String {
        let out = run(svc, token, sql);
        assert!(
            !matches!(
                out.kind,
                StatementKind::Select
                    | StatementKind::Insert
                    | StatementKind::Update
                    | StatementKind::Delete
                    | StatementKind::Show
                    | StatementKind::Describe
            ),
            "{sql}: {:?}",
            out.kind
        );
        match &out.rows[0][0] {
            Value::Text(t) => t.clone(),
            other => panic!("{sql}: status is {other:?}"),
        }
    }

    fn texts_or_null(out: &QueryOutcome, column: usize) -> Option<String> {
        match &out.rows[0][column] {
            Value::Text(t) => Some(t.clone()),
            Value::Null => None,
            other => panic!("{other:?}"),
        }
    }

    fn texts(out: &QueryOutcome, column: &str) -> Vec<String> {
        let i = out.columns.iter().position(|c| c.name == column).unwrap();
        out.rows
            .iter()
            .map(|r| match &r[i] {
                Value::Text(t) => t.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn login(svc: &Service) -> LoginOutcome {
        svc.login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("alice".into()),
            },
            &RequestedContext {
                database: Some("analytics".into()),
                schema: Some("\"Raw\"".into()),
                ..RequestedContext::default()
            },
        )
        .unwrap()
    }

    /// Session variables, as recorded on Snowflake (#114).
    #[test]
    fn session_variables_are_set_read_listed_and_unset() {
        let svc = service();
        let logged_in = login(&svc);
        let token = logged_in.session_token;
        let ok = "Statement executed successfully.";
        assert_eq!(status(&svc, &token, "set a = 1"), ok);
        assert_eq!(status(&svc, &token, "set (b, c) = ('hi', null)"), ok);
        assert_eq!(status(&svc, &token, "set d = true"), ok);
        assert_eq!(status(&svc, &token, "set e = 1.50"), ok);

        let out = run(&svc, &token, "select $a, $A as x, $b, $c, $d, $e");
        let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["$A", "X", "$B", "$C", "$D", "$E"]);
        let types: Vec<SfType> = out.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types[0],
            SfType::Number {
                precision: 1,
                scale: 0
            }
        );
        assert_eq!(types[2], SfType::Varchar { length: 2 });
        assert_eq!(types[3], SfType::Varchar { length: 0 });
        assert_eq!(
            types[5],
            SfType::Number {
                precision: 2,
                scale: 1
            }
        );
        let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(nullable, [false, false, false, true, true, false]);
        let shown = run(&svc, &token, "show variables");
        assert_eq!(shown.kind, StatementKind::Show);
        let cols: Vec<&str> = shown.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            cols,
            [
                "session_id",
                "created_on",
                "updated_on",
                "name",
                "value",
                "type",
                "comment"
            ]
        );
        assert_eq!(texts(&shown, "name"), ["A", "B", "C", "D", "E"]);
        assert_eq!(shown.rows[3][4], Value::Text("TRUE".into()));
        assert_eq!(
            texts(&shown, "type")[..4],
            ["fixed", "text", "text", "boolean"]
        );
        assert_eq!(texts(&shown, "value")[4], "1.5");
        assert_eq!(shown.rows[2][4], Value::Null);
        assert_eq!(shown.rows[0][6], Value::Text(String::new()));
        assert_eq!(
            shown.rows[0][0],
            Value::Number {
                unscaled: logged_in.session_id.into(),
                scale: 0
            }
        );

        let like = run(&svc, &token, "show variables like 'b'");
        assert_eq!(texts(&like, "name"), ["B"]);

        assert_eq!(status(&svc, &token, "unset a"), ok);
        assert_eq!(status(&svc, &token, "unset (b, nope)"), ok);
        assert_eq!(status(&svc, &token, "unset nope"), ok);
        assert_eq!(
            texts(&run(&svc, &token, "show variables"), "name"),
            ["C", "D", "E"]
        );
    }

    /// Recorded on Snowflake (#233): a variable inside an expression is its
    /// value as a literal of the stored type.
    #[test]
    fn variables_work_inside_expressions() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "set a = 1");
        run(&svc, &token, "set s = 'hi'");
        let out = run(
            &svc,
            &token,
            "select $a + 1, $a + $a, $s || 'x', -$a, $a = 1, cast($a as varchar), getvariable('S') || '!'",
        );
        let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "$A + 1",
                "$A + $A",
                "$S || 'X'",
                "-$A",
                "$A = 1",
                "CAST($A AS VARCHAR)",
                "GETVARIABLE('S') || '!'"
            ]
        );
        let number = |precision| SfType::Number {
            precision,
            scale: 0,
        };
        assert_eq!(out.columns[0].ty, number(2));
        assert_eq!(out.columns[1].ty, number(2));
        assert_eq!(out.columns[2].ty, SfType::Varchar { length: 3 });
        assert_eq!(out.columns[4].ty, SfType::Boolean);
        let n = |v: i128| Value::Number {
            unscaled: v,
            scale: 0,
        };
        assert_eq!(out.rows[0][0], n(2));
        assert_eq!(out.rows[0][1], n(2));
        assert_eq!(out.rows[0][2], Value::Text("hix".into()));
        assert_eq!(out.rows[0][3], n(-1));
        assert_eq!(out.rows[0][4], Value::Boolean(true));
        assert_eq!(out.rows[0][5], Value::Text("1".into()));
        assert_eq!(out.rows[0][6], Value::Text("hi!".into()));
        // A clause that is not the select list.
        let out = run(&svc, &token, "select $a + 1 as x where $a = 1");
        assert_eq!(out.rows, [[n(2)]]);
        // `getvariable` matches the name exactly.
        let out = run(&svc, &token, "select getvariable('s') || 'x'");
        assert_eq!(out.rows[0][0], Value::Null);
    }

    /// Backslashes and quotes in a value survive the trip into a query.
    #[test]
    fn variable_values_with_backslashes_and_quotes_reach_queries_intact() {
        let svc = service();
        let token = login(&svc).session_token;
        for (set, expected) in [
            ("set a = 'x\\\\y'", "x\\y"),
            ("set a = 'a\\\\'", "a\\"),
            ("set a = 'a\\\\''b'", "a\\'b"),
            ("set a = 'a\\\\$$b'", "a\\$$b"),
            ("set a = 'a\\\\$'", "a\\$"),
        ] {
            run(&svc, &token, set);
            let out = run(&svc, &token, "select getvariable('A') || 'z', $a || 'z'");
            let want = Value::Text(format!("{expected}z"));
            assert_eq!(out.rows[0][0], want, "{set}");
            assert_eq!(out.rows[0][1], want, "{set}");
        }
    }

    /// Recorded on Snowflake (#233): a FLOAT variable stays FLOAT in
    /// expressions.
    #[test]
    fn float_variables_stay_float_inside_expressions() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "set a = 1.5::float");
        let out = run(&svc, &token, "select $a + 1, $a * 2, $a");
        assert_eq!(out.columns[0].ty, SfType::Float);
        assert_eq!(out.columns[1].ty, SfType::Float);
        assert_eq!(out.rows[0][0], Value::Float(2.5));
        assert_eq!(out.rows[0][1], Value::Float(3.0));
    }

    #[test]
    fn a_missing_variable_in_an_expression_points_at_the_dollar() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "set a = 1");
        let e = svc
            .execute(&token, "select $a + $missing")
            .unwrap_err()
            .error;
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002211", "02000"));
        assert!(e.message.contains("line 1 at position 12"), "{}", e.message);
        assert!(e.message.contains("'$MISSING'"), "{}", e.message);
        let e = svc
            .describe(&token, "select $a + $missing", &BTreeMap::new())
            .unwrap_err()
            .error;
        assert_eq!(e.code, "002211");
    }

    /// Recorded on Snowflake (#233).
    #[test]
    fn set_takes_expressions_functions_and_queries() {
        let svc = service();
        let token = login(&svc).session_token;
        let n = |v: i128| Value::Number {
            unscaled: v,
            scale: 0,
        };
        run(&svc, &token, "set a = 1 + 2");
        run(&svc, &token, "set (b, c) = (select 7, 'x')");
        run(&svc, &token, "set d = (select 12::number(10, 2))");
        run(&svc, &token, "set e = (select 1 where false)");
        run(&svc, &token, "set f = 'abc'::varchar(10)");
        let out = run(&svc, &token, "select $a, $b, $c, $d, $e, $f");
        assert_eq!(out.rows[0][0], n(3));
        assert_eq!(out.rows[0][1], n(7));
        assert_eq!(out.rows[0][2], Value::Text("x".into()));
        // Trailing zeros of the fraction are dropped: a number has the type
        // its digits give it.
        assert_eq!(out.rows[0][3], n(12));
        assert_eq!(
            out.columns[3].ty,
            SfType::Number {
                precision: 2,
                scale: 0
            }
        );
        assert_eq!(out.rows[0][4], Value::Null);
        assert_eq!(out.columns[4].ty, SfType::Varchar { length: 0 });
        assert_eq!(out.columns[5].ty, SfType::Varchar { length: 10 });
        // Reads another variable.
        run(&svc, &token, "set g = $a * 2");
        assert_eq!(run(&svc, &token, "select $g").rows[0][0], n(6));
        // Wrong number of values, and too many rows.
        let e = svc
            .execute(&token, "set (x, y) = (select 1)")
            .unwrap_err()
            .error;
        assert_eq!(e.code, "002123");
        let e = svc
            .execute(&token, "set x = (select 1 union all select 2)")
            .unwrap_err()
            .error;
        assert_eq!(e.code, "090150", "{}", e.message);
        assert!(!texts(&run(&svc, &token, "show variables"), "name").contains(&"X".to_string()));
        // Describing sets nothing.
        svc.describe(&token, "set z = 1 + 1", &BTreeMap::new())
            .unwrap();
        assert!(!texts(&run(&svc, &token, "show variables"), "name").contains(&"Z".to_string()));
    }

    /// Recorded on Snowflake (#233): types and texts of date and time
    /// variables.
    #[test]
    fn date_time_and_binary_variables() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "set c = '2026-12-18'::date",
            "set d = '2020-01-02 03:04:05.123'::timestamp_ntz",
            "set e = '414243'::binary",
            "set g = '01:02:03'::time",
            "set k = '2020-01-02 03:04:05 -0330'::timestamp_tz",
            "set l = '2020-01-02 03:04:05 +0000'::timestamp_ltz",
        ] {
            run(&svc, &token, sql);
        }
        let shown = run(&svc, &token, "show variables");
        assert_eq!(
            texts(&shown, "type"),
            [
                "date",
                "timestamp_ntz",
                "binary",
                "time",
                "timestamp_tz",
                "timestamp_ltz"
            ]
        );
        assert_eq!(
            texts(&shown, "value"),
            [
                "2026-12-18",
                "2020-01-02 03:04:05.123000000Z",
                "414243",
                "01:02:03.000000000",
                "2020-01-02 06:34:05.000000000Ztz=1230",
                "2020-01-02 03:04:05.000000000Z"
            ]
        );
        let out = run(
            &svc,
            &token,
            "select getvariable('C'), getvariable('E'), getvariable('K')",
        );
        assert_eq!(texts(&out, "GETVARIABLE('E')"), ["X'414243'"]);
        // Read back with the stored types.
        let out = run(&svc, &token, "select $c, $d, $e, $g, $k, $l");
        assert_eq!(
            out.columns.iter().map(|c| c.ty).collect::<Vec<_>>(),
            [
                SfType::Date,
                SfType::TimestampNtz { scale: 9 },
                SfType::Binary { length: 67_108_864 },
                SfType::Time { scale: 9 },
                SfType::TimestampTz { scale: 9 },
                SfType::TimestampLtz { scale: 9 },
            ]
        );
        assert_eq!(out.rows[0][0], Value::Date(20_805));
        // Inside an expression they keep their value and type.
        let out = run(&svc, &token, "select $c + 1, $d = $d, $e = $e, $k, $l, $g");
        assert_eq!(out.rows[0][0], Value::Date(20_806));
        assert_eq!(out.rows[0][1], Value::Boolean(true));
        assert_eq!(out.rows[0][2], Value::Boolean(true));
        assert_eq!(
            out.rows[0][3],
            Value::TimestampTz {
                nanos: 1_577_934_245_000_000_000 + 210 * 60_000_000_000,
                offset_minutes: -210
            }
        );
        assert_eq!(
            out.rows[0][4],
            Value::TimestampLtz(1_577_934_245_000_000_000)
        );
        assert_eq!(out.rows[0][5], Value::Time(3_723_000_000_000));
    }

    #[test]
    fn variables_work_in_queries_over_tables() {
        let svc = seeded();
        let token = login(&svc).session_token;
        run(
            &svc,
            &token,
            "create table t (c number(10, 2), s varchar, d date)",
        );
        run(
            &svc,
            &token,
            "insert into t values (1, 'a', null), (2, 'b', null)",
        );
        run(&svc, &token, "set y = 12::number(10, 2)");
        run(&svc, &token, "set x = 'abc'");
        run(&svc, &token, "set dd = '2026-12-18'::date");
        let out = run(
            &svc,
            &token,
            "select c + $y, s || $x, $dd from t order by c",
        );
        assert_eq!(texts(&out, "S || $X"), ["aabc", "babc"]);
        assert_eq!(out.rows[0][2], Value::Date(20_805));
        run(&svc, &token, "insert into t select $y, $x, $dd");
        let out = run(&svc, &token, "select count(*) from t where d = $dd");
        assert_eq!(
            out.rows[0][0],
            Value::Number {
                unscaled: 1,
                scale: 0
            }
        );
        let e = svc
            .execute(&token, "select * from t where c = $nope")
            .unwrap_err()
            .error;
        assert_eq!(e.code, "002211");
        // Describing resolves them too.
        let d = svc
            .describe(&token, "select c + $y from t", &BTreeMap::new())
            .unwrap();
        assert_eq!(d.columns.len(), 1);
    }

    #[test]
    fn set_again_keeps_created_on_and_moves_updated_on() {
        let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
        let svc = Service::new(clock.clone());
        let token = login(&svc).session_token;
        run(&svc, &token, "set a = 1");
        clock.advance_micros(5_000_000);
        run(&svc, &token, "set a = 'x'");
        let shown = run(&svc, &token, "show variables");
        assert_eq!(shown.rows[0][1], Value::TimestampLtz(0));
        assert_eq!(shown.rows[0][2], Value::TimestampLtz(5_000_000_000));
        assert_eq!(shown.rows[0][4], Value::Text("x".into()));
        assert_eq!(shown.rows[0][5], Value::Text("text".into()));
    }

    #[test]
    fn variables_belong_to_one_session() {
        let svc = service();
        let one = login(&svc).session_token;
        let two = login(&svc).session_token;
        run(&svc, &one, "set a = 1");
        assert_eq!(run(&svc, &two, "show variables").rows.len(), 0);
        let e = svc.execute(&two, "select $a").unwrap_err().error;
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002211", "02000"));
        assert_eq!(
            e.message,
            "SQL compilation error: error line 1 at position 7\nSession variable '$A' does not exist"
        );
    }

    #[test]
    fn variables_feed_other_variables_binds_and_getvariable() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "set a = 1");
        run(&svc, &token, "set b = $a");
        run(&svc, &token, "set \"lower\" = 'q'");
        let mut binds = BTreeMap::new();
        binds.insert(1, Bind::new("FIXED", Some("7")));
        svc.execute_with_binds(&token, "set c = ?", &binds).unwrap();
        let out = run(
            &svc,
            &token,
            "select $b, $c, getvariable('B'), getvariable('b'), getvariable('lower'), getvariable('lower')",
        );
        assert_eq!(
            out.rows[0][0],
            Value::Number {
                unscaled: 1,
                scale: 0
            }
        );
        assert_eq!(
            out.rows[0][1],
            Value::Number {
                unscaled: 7,
                scale: 0
            }
        );
        assert_eq!(out.rows[0][2], Value::Text("1".into()));
        // GETVARIABLE matches the name exactly, so an unquoted lower-case
        // name finds nothing.
        assert_eq!(out.rows[0][3], Value::Null);
        assert_eq!(out.rows[0][4], Value::Text("q".into()));
        assert_eq!(
            out.columns[2].ty,
            SfType::Varchar {
                length: 134_217_728
            }
        );
        assert!(out.columns[2].nullable);
        assert_eq!(out.columns[2].name, "GETVARIABLE('B')");
    }

    #[test]
    fn set_failures_change_nothing_and_describe_does_not_run() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "set a = 1");
        assert!(svc.execute(&token, "set (a, b) = (2, $missing)").is_err());
        assert!(svc.execute(&token, "set (a, b) = (2)").is_err());
        assert_eq!(texts(&run(&svc, &token, "show variables"), "value"), ["1"]);
        let described = svc
            .describe(&token, "set a = 99", &BTreeMap::new())
            .unwrap();
        assert_eq!(described.kind, StatementKind::SetVariable);
        svc.describe(&token, "unset a", &BTreeMap::new()).unwrap();
        assert_eq!(texts(&run(&svc, &token, "show variables"), "value"), ["1"]);
    }

    #[test]
    fn show_schema_variables_lists_the_stored_objects() {
        let svc = seeded();
        let token = login(&svc).session_token;
        assert_eq!(run(&svc, &token, "show schema variables").rows.len(), 0);
        run(&svc, &token, "set a = 1");
        assert_eq!(run(&svc, &token, "show schema variables").rows.len(), 0);
        assert_eq!(texts(&run(&svc, &token, "show variables"), "name"), ["A"]);
        // Recorded on Snowflake (#241): the columns are not those of SHOW VARIABLES.
        run(&svc, &token, "create variable v comment = 'c'");
        let shown = run(&svc, &token, "show schema variables");
        let names: Vec<&str> = shown.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "created_on",
                "name",
                "database_name",
                "schema_name",
                "data_type",
                "value",
                "default",
                "is_constant",
                "owner",
                "comment",
                "owner_role_type"
            ]
        );
        assert_eq!(texts(&shown, "name"), ["V"]);
        assert_eq!(texts(&shown, "comment"), ["c"]);
    }

    #[test]
    fn wildcard_rename_names_the_result_columns() {
        // Recorded on Snowflake (#145): unquoted new names are upper-cased,
        // quoted ones kept.
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int, b int, c int)",
            "insert into t values (1, 2, 3)",
        ] {
            run(&svc, &token, sql);
        }
        let names = |sql: &str| -> Vec<String> {
            run(&svc, &token, sql)
                .columns
                .iter()
                .map(|c| c.name.clone())
                .collect()
        };
        assert_eq!(names("select * rename a as z from t"), ["Z", "B", "C"]);
        assert_eq!(
            names(r#"select * rename (a as z, b as "y") from t"#),
            ["Z", "y", "C"]
        );
        assert_eq!(names("select t.* rename c as k from t"), ["A", "B", "K"]);
        let out = run(&svc, &token, "select * rename a as z from t");
        assert_eq!(out.rows[0].len(), 3);
    }

    #[test]
    fn login_normalises_names_and_defaults_the_role() {
        let svc = seeded();
        let out = login(&svc);
        assert_eq!(out.user, "ALICE");
        assert_eq!(out.context.role, "PUBLIC");
        assert_eq!(out.context.database.as_deref(), Some("ANALYTICS"));
        assert_eq!(out.context.schema.as_deref(), Some("Raw"));
        assert_ne!(out.session_token, out.master_token);
        assert_eq!(svc.open_sessions(), 1);
    }

    #[test]
    fn login_ignores_a_database_that_does_not_exist() {
        let out = login(&service());
        assert_eq!(out.context.database, None);
        assert_eq!(out.context.schema, None);
    }

    #[test]
    fn ddl_round_trip_with_context_side_effects() {
        let svc = service();
        let token = login(&svc).session_token;
        assert_eq!(
            svc.execute(&token, "create table t (id int)")
                .unwrap_err()
                .error
                .code,
            "090105"
        );
        assert_eq!(
            status(&svc, &token, "create database shop"),
            "Database SHOP successfully created."
        );
        assert_eq!(
            status(&svc, &token, "create database if not exists shop"),
            "SHOP already exists, statement succeeded."
        );
        assert_eq!(
            svc.execute(&token, "create database shop")
                .unwrap_err()
                .error
                .code,
            "002002"
        );
        let ctx = run(&svc, &token, "select current_database(), current_schema()");
        assert_eq!(
            ctx.rows[0],
            vec![Value::text("SHOP"), Value::text("PUBLIC")]
        );

        assert_eq!(
            status(&svc, &token, "create schema raw"),
            "Schema RAW successfully created."
        );
        assert_eq!(
            run(&svc, &token, "select current_schema()").rows[0][0],
            Value::text("RAW")
        );
        assert_eq!(
            status(
                &svc,
                &token,
                "create table orders (id int primary key, note string)"
            ),
            "Table ORDERS successfully created."
        );
        assert_eq!(
            status(
                &svc,
                &token,
                "alter table orders add column amount number(10,2)"
            ),
            "Statement executed successfully."
        );

        let desc = run(&svc, &token, "describe table shop.raw.orders");
        assert_eq!(desc.kind, StatementKind::Describe);
        assert_eq!(texts(&desc, "name"), ["ID", "NOTE", "AMOUNT"]);
        assert_eq!(
            texts(&desc, "type"),
            ["NUMBER(38,0)", "VARCHAR(16777216)", "NUMBER(10,2)"]
        );
        assert_eq!(texts(&desc, "null?"), ["N", "Y", "Y"]);

        let tables = run(&svc, &token, "show tables");
        assert_eq!(texts(&tables, "name"), ["ORDERS"]);
        assert_eq!(texts(&tables, "owner"), ["PUBLIC"]);
        let schemas = run(&svc, &token, "show schemas");
        assert_eq!(
            texts(&schemas, "name"),
            ["INFORMATION_SCHEMA", "PUBLIC", "RAW"]
        );

        assert_eq!(
            status(&svc, &token, "alter table orders rename to orders_v2"),
            "Statement executed successfully."
        );
        assert_eq!(
            status(&svc, &token, "drop table orders_v2"),
            "ORDERS_V2 successfully dropped."
        );
        assert_eq!(
            status(&svc, &token, "drop table if exists orders_v2"),
            "Drop statement executed successfully (ORDERS_V2 already dropped)."
        );
        assert_eq!(
            svc.execute(&token, "drop table orders_v2")
                .unwrap_err()
                .error
                .code,
            "002003"
        );
    }

    #[test]
    fn added_columns_read_their_default_in_existing_rows() {
        // Recorded on Snowflake (#153).
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int)",
            "insert into t values (1)",
            "alter table t add column b int",
            "alter table t add column c int default 5",
            "alter table t add column d int not null default 7",
            "alter table t add column f varchar(3) default 'x'",
            "insert into t (a) values (2)",
        ] {
            run(&svc, &token, sql);
        }
        let int = |v| Value::Number {
            unscaled: v,
            scale: 0,
        };
        let out = run(&svc, &token, "select * from t order by a");
        let both = [Value::Null, int(5), int(7), Value::text("x")];
        assert_eq!(out.rows[0][1..], both);
        assert_eq!(out.rows[1][1..], both);
        let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(nullable, [true, true, true, false, true]);
        // A column dropped and added again doesn't bring its data back.
        for sql in [
            "create table u (a int, z int)",
            "insert into u values (1, 9)",
            "alter table u drop column z",
            "alter table u add column z int",
        ] {
            run(&svc, &token, sql);
        }
        let out = run(&svc, &token, "select z from u where z is null");
        assert_eq!(out.rows, [vec![Value::Null]]);
        // A parenthesised literal is a literal; the value takes the column's
        // scale in old rows.
        run(&svc, &token, "alter table t add column g int default (1)");
        run(
            &svc,
            &token,
            "alter table t add column h number(3,1) default 12.345",
        );
        let out = run(&svc, &token, "select g, h from t order by a");
        assert_eq!(
            out.rows[0],
            [
                int(1),
                Value::Number {
                    unscaled: 123,
                    scale: 1
                }
            ]
        );
    }

    #[test]
    fn casts_round_and_type_as_snowflake_does() {
        // Recorded on Snowflake (#109).
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int not null, n number(10,2), s varchar)",
            "insert into t values (5, 1.25, '12')",
        ] {
            run(&svc, &token, sql);
        }
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        let out = run(
            &svc,
            &token,
            "select 1.5::int, -2.5::int, 2.5::float::int, -2.50::number(10,2), \
             cast('12.345' as number(5,2)), a::number(10,2), n::number(4,1), s::number, \
             '1.1'::float, try_cast('abc' as number) from t",
        );
        assert_eq!(
            out.rows[0],
            [
                num(2, 0),
                num(-3, 0),
                num(3, 0),
                num(-250, 2),
                num(1235, 2),
                num(500, 2),
                num(13, 1),
                num(12, 0),
                Value::Float(1.1),
                Value::Null,
            ]
        );
        let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(
            types,
            [
                "NUMBER(38,0)",
                "NUMBER(38,0)",
                "NUMBER(38,0)",
                "NUMBER(10,2)",
                "NUMBER(5,2)",
                "NUMBER(10,2)",
                "NUMBER(4,1)",
                "NUMBER(38,0)",
                "FLOAT",
                "NUMBER(38,0)",
            ]
        );
        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        };
        assert_eq!(
            code("select 'abc'::int"),
            (
                "100038".into(),
                "22018".into(),
                "Numeric value 'abc' is not recognized".into()
            )
        );
        assert_eq!(
            code("select 123456::number(3,0)"),
            (
                "100046".into(),
                "22003".into(),
                "Number out of representable range: type FIXED[SB4](3,0){not null}, value 123456"
                    .into()
            )
        );
        assert_eq!(
            code("select n::number(2,2) from t").2,
            "Number out of representable range: type FIXED[SB1](2,2){nullable}, value 1.25"
        );
        assert_eq!(code("select (s || 'x')::date from t").0, "100040");
    }

    #[test]
    fn number_cast_overflowing_the_target_scale_fails_with_100046() {
        // #176: the engine's "Cannot cast to Decimal128(p, s). Overflowing on"
        // is Snowflake's "out of representable range".
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "select 99999999999999999999999999999999999999::number(38,1)",
            "select iff(true, 99999999999999999999999999999999999999, 0.5)",
        ] {
            let e = svc.execute(&token, sql).unwrap_err().error;
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                ("100046", "22003"),
                "{sql}: {}",
                e.message
            );
            assert!(
                e.message
                    .starts_with("Number out of representable range: type FIXED[SB16]("),
                "{}",
                e.message
            );
        }
    }

    #[test]
    fn number_literal_types_match_snowflake() {
        // Recorded on Snowflake (#219): a literal is as wide as its digits
        // (a zero before the point counts as one digit, extra leading zeros
        // and trailing zeros after the point don't).
        let svc = service();
        let token = login(&svc).session_token;
        let cases = [
            ("0.5", "NUMBER(2,1)"),
            ("0.05", "NUMBER(3,2)"),
            ("1.50", "NUMBER(2,1)"),
            ("100.5", "NUMBER(4,1)"),
            ("0.0", "NUMBER(1,0)"),
            ("0.000", "NUMBER(1,0)"),
            ("00.5", "NUMBER(2,1)"),
            ("1e2", "NUMBER(3,0)"),
            ("1.5e-3", "NUMBER(5,4)"),
            ("1e-5", "NUMBER(6,5)"),
            ("1E0", "NUMBER(1,0)"),
            (".5", "NUMBER(2,1)"),
            ("5.", "NUMBER(1,0)"),
            ("5.0", "NUMBER(1,0)"),
            ("-0.5", "NUMBER(2,1)"),
            ("-1.50", "NUMBER(2,1)"),
            ("0.5 + 0.5", "NUMBER(3,1)"),
            ("0.5 * 0.5", "NUMBER(4,2)"),
            ("0.5 / 0.5", "NUMBER(9,7)"),
            ("1.50 + 1", "NUMBER(4,1)"),
            ("trunc(0.5)", "NUMBER(3,0)"),
            ("round(0.5)", "NUMBER(3,0)"),
            ("round(0.55, 1)", "NUMBER(4,1)"),
            ("round(1.50, 1)", "NUMBER(2,1)"),
            ("trunc(1.50, 1)", "NUMBER(2,1)"),
            ("-(0.5)", "NUMBER(2,1)"),
            ("1.5e0", "NUMBER(2,1)"),
            ("100.250", "NUMBER(5,2)"),
            ("00123", "NUMBER(3,0)"),
            ("0.123456789012345678901234567890123456789", "FLOAT"),
            ("1.5e38", "FLOAT"),
        ];
        for (expr, want) in cases {
            let out = run(&svc, &token, &format!("select {expr}"));
            assert_eq!(out.columns[0].ty.to_string(), want, "select {expr}");
        }
    }

    #[test]
    fn abs_sign_ceil_floor_literal_types_match_snowflake() {
        // Recorded on Snowflake (#239): ABS and unary plus add a digit when
        // the value is narrower than its scale plus two; SIGN is NUMBER(2,0);
        // CEIL and FLOOR drop the scale and add a digit when there was one.
        let svc = service();
        let token = login(&svc).session_token;
        let cases = [
            ("abs(0.5)", "NUMBER(3,1)"),
            ("abs(-0.5)", "NUMBER(3,1)"),
            ("abs(12.5)", "NUMBER(3,1)"),
            ("abs(5)", "NUMBER(2,0)"),
            ("+0.5", "NUMBER(3,1)"),
            ("+5", "NUMBER(2,0)"),
            ("+1.50", "NUMBER(3,1)"),
            ("+(0.5)", "NUMBER(3,1)"),
            ("1 + +0.5", "NUMBER(4,1)"),
            ("+(+5)", "NUMBER(2,0)"),
            ("-(+5)", "NUMBER(2,0)"),
            ("abs(abs(0.5))", "NUMBER(3,1)"),
            ("ceil(abs(0.5))", "NUMBER(4,0)"),
            ("sign(abs(0.5))", "NUMBER(2,0)"),
            ("sign(0.5)", "NUMBER(2,0)"),
            ("sign(-5)", "NUMBER(2,0)"),
            ("ceil(0.5)", "NUMBER(3,0)"),
            ("floor(0.5)", "NUMBER(3,0)"),
            ("ceil(1.55)", "NUMBER(4,0)"),
            ("floor(-1.55)", "NUMBER(4,0)"),
            ("ceil(5)", "NUMBER(1,0)"),
            ("abs(null)", "NUMBER(2,0)"),
            ("ceil(null)", "NUMBER(18,0)"),
            // A negative scale, and one from a cast (#264).
            ("ceil(1.55::number(5,2), -1)", "NUMBER(6,0)"),
            ("floor(1.55::number(5,2), 1::int)", "NUMBER(18,2)"),
            ("ceil(null, -1)", "NUMBER(19,0)"),
            // Recorded on Snowflake 2026-12-21 (#278).
            ("ceil(1.55, 1.5)", "NUMBER(18,2)"),
            ("ceil(1.55, 1e0)", "NUMBER(4,1)"),
            ("ceil(1.55, 1.5e0)", "NUMBER(18,2)"),
            ("ceil(1.55, '1')", "NUMBER(18,2)"),
            ("ceil(1.55, null)", "NUMBER(18,2)"),
            ("ceil(5, null)", "NUMBER(18,0)"),
            ("ceil('1.55', null)", "FLOAT"),
            ("ceil('1.55', '1.5')", "FLOAT"),
            ("ceil(null::varchar, 1)", "NUMBER(18,0)"),
            ("ceil(1.55, 1.5::float)", "FLOAT"),
            ("ceil(1.55, 1::float)", "FLOAT"),
            ("ceil(1.55::float, null)", "FLOAT"),
        ];
        for (expr, want) in cases {
            let out = run(&svc, &token, &format!("select {expr}"));
            assert_eq!(out.columns[0].ty.to_string(), want, "select {expr}");
        }
        let out = run(
            &svc,
            &token,
            "select ceil(1.55, 1.4), ceil(1.55, 0.4), floor(155.55, -1.5), ceil(1.55, '1.5'), \
             ceil(1.55, 1e0), ceil(1.55, null), ceil(1.55, 1::float)",
        );
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            out.rows[0],
            vec![
                num(160, 2),
                num(200, 2),
                num(10_000, 2),
                num(155, 2),
                num(16, 1),
                Value::Null,
                Value::Float(1.6),
            ]
        );
    }

    #[test]
    fn abs_sign_ceil_floor_nullability_follows_arguments() {
        // #152 for #239's functions: NOT NULL in, NOT NULL out.
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a number(5,2) not null, b number(5,2))",
            "insert into t values (1.5, 2.5)",
        ] {
            run(&svc, &token, sql);
        }
        for f in ["abs", "sign", "ceil", "floor", "+"] {
            let nullable = |arg: &str| {
                let sql = if f == "+" {
                    format!("select +({arg}) from t")
                } else {
                    format!("select {f}({arg}) from t")
                };
                run(&svc, &token, &sql).columns[0].nullable
            };
            assert!(!nullable("a"), "{f}(a)");
            assert!(nullable("b"), "{f}(b)");
            assert!(!nullable("5"), "{f}(5)");
            assert!(!nullable("-5"), "{f}(-5)");
        }
        // Not a rewrite of LIMIT and OFFSET counts: a sign there is a syntax
        // error, as on Snowflake (recorded 2026-12-30, #1487).
        let error = svc.execute(&token, "select a from t limit 1 offset +0");
        assert_eq!(error.unwrap_err().error.code, "001003");
    }

    #[test]
    fn arithmetic_types_and_rounds_as_snowflake_does() {
        // Recorded on Snowflake (#109).
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int not null, b number(10,2), c number(38,10), f float, i int)",
            "insert into t values (7, 2.50, 1.1234567890, 1.5, 2)",
        ] {
            run(&svc, &token, sql);
        }
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        let out = run(
            &svc,
            &token,
            "select 1 + 1, 1.50 + 1, 2 * 3.5, 10 / 4, 2 / 3 * 3, -7 % 3, 1.123456789 * 1.123456789, \
             0.5, a / 3, b / i, c * c, a * b, b % 2, f + a, 1 + null from t",
        );
        assert_eq!(
            out.rows[0],
            [
                num(2, 0),
                num(25, 1),
                num(70, 1),
                num(2_500_000, 6),
                num(2_000_001, 6),
                num(-1, 0),
                num(1_262_155_156_750, 12),
                num(5, 1),
                num(2_333_333, 6),
                num(125_000_000, 8),
                num(1_262_155_156_750, 12),
                num(1750, 2),
                num(50, 2),
                Value::Float(8.5),
                Value::Null,
            ]
        );
        let types: Vec<(String, bool)> = out
            .columns
            .iter()
            .map(|c| (c.ty.to_string(), c.nullable))
            .collect();
        let t = |ty: &str, nullable| (ty.to_string(), nullable);
        assert_eq!(
            types,
            [
                t("NUMBER(2,0)", false),
                t("NUMBER(4,1)", false),
                t("NUMBER(3,1)", false),
                t("NUMBER(8,6)", false),
                t("NUMBER(8,6)", false),
                t("NUMBER(2,0)", false),
                t("NUMBER(14,12)", false),
                t("NUMBER(2,1)", false),
                t("NUMBER(38,6)", false),
                t("NUMBER(16,8)", true),
                t("NUMBER(38,12)", true),
                t("NUMBER(38,2)", true),
                t("NUMBER(10,2)", true),
                t("FLOAT", true),
                t("NUMBER(19,0)", true),
            ]
        );
        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        };
        assert_eq!(
            code("select a / (i - 2) from t"),
            ("100051".into(), "22012".into(), "Division by zero".into())
        );
        assert_eq!(code("select 7 % 0").0, "100051");
        assert_eq!(
            code("select 99999999999999999999999999999999999999 * 10"),
            (
                "100046".into(),
                "22003".into(),
                "Number out of representable range: type FIXED[SB16](38,0){not null}, value 1e+39"
                    .into()
            )
        );
    }

    #[test]
    fn arithmetic_on_strings_and_booleans_is_as_snowflake_does() {
        // Recorded on Snowflake (#159).
        let svc = service();
        let token = login(&svc).session_token;
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        let out = run(
            &svc,
            &token,
            "select '1' + 1, '1.5' + 1, 1 + '2', '7' % 2, 10 / '4', '1' * '2'",
        );
        assert_eq!(
            out.rows[0],
            [
                num(2, 0),
                num(25, 1),
                num(3, 0),
                num(1, 0),
                num(2_500_000, 6),
                Value::Float(2.0),
            ]
        );
        let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(
            types,
            [
                "NUMBER(19,0)",
                "NUMBER(19,1)",
                "NUMBER(19,0)",
                "NUMBER(2,0)",
                "NUMBER(8,6)",
                "FLOAT"
            ]
        );
        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        };
        assert_eq!(
            code("select 'a' + 1"),
            (
                "100038".into(),
                "22018".into(),
                "Numeric value 'a' is not recognized".into()
            )
        );
        for sql in [
            "select '1' / '0'",
            "select '1e0' / 0",
            "select 1.5 % '0'",
            "select '1' % 0e0",
        ] {
            assert_eq!(code(sql).0, "100051", "{sql}");
        }
        let out = run(
            &svc,
            &token,
            "select '12345' % 100, '0.0000000000000000001' * 1",
        );
        assert_eq!(out.rows[0][0], num(45, 0));
        assert_eq!(out.columns[0].ty.to_string(), "NUMBER(5,0)");
        assert_eq!(out.columns[1].ty.to_string(), "NUMBER(20,19)");
        assert_eq!(
            code("select true + 1"),
            (
                "001044".into(),
                "42P13".into(),
                "Invalid argument types for function '+': (BOOLEAN, NUMBER(1,0))".into()
            )
        );
    }

    /// Recorded on Snowflake (#241): errors in a `SET` value point into the
    /// `SET` text.
    #[test]
    fn set_errors_point_into_the_set_text() {
        let svc = service();
        let token = login(&svc).session_token;
        let message = |sql: &str| svc.execute(&token, sql).unwrap_err().error.message;
        assert!(message("set b = ?").contains("error line 1 at position 8\n"));
        assert!(message("set  b = 1 + ?").contains("error line 1 at position 13\n"));
        assert!(message("set (a, b) = (1, ?)").contains("error line 1 at position 17\n"));
        assert!(message("set b = $nope").contains("error line 1 at position 8\n"));
    }

    /// Recorded on Snowflake (#241): the argument is evaluated, and the
    /// result is looked up as it is, so `'a'` does not find `A`.
    #[test]
    fn getvariable_takes_a_computed_argument() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "set s = 'A'",
            "set A = 7",
            "create database d",
            "create table t (a int)",
            "insert into t values (1)",
        ] {
            run(&svc, &token, sql);
        }
        let one = |sql: &str| -> Option<String> {
            let out = run(&svc, &token, sql);
            texts_or_null(&out, 0)
        };
        assert_eq!(one("select getvariable('S' || '')").as_deref(), Some("A"));
        assert_eq!(one("select getvariable($s)").as_deref(), Some("7"));
        assert_eq!(one("select getvariable(upper('a'))").as_deref(), Some("7"));
        assert_eq!(one("select getvariable(lower('A'))"), None);
        assert_eq!(one("select getvariable(null)"), None);
        assert_eq!(one("select getvariable('nope' || '') || 'x'"), None);
        assert_eq!(
            one("select getvariable('S' || '') || '!' from t").as_deref(),
            Some("A!")
        );
        let out = run(&svc, &token, "select getvariable('S' || '')");
        assert_eq!(out.columns[0].name, "GETVARIABLE('S' || '')");
        let err = svc
            .execute(&token, "select getvariable(1)")
            .unwrap_err()
            .error;
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("001015", "22023")
        );
        assert!(
            err.message
                .contains("argument 0 to function GETVARIABLE needs to be constant")
        );
    }

    #[test]
    fn literals_in_table_queries_have_their_lengths() {
        // Recorded on Snowflake (#109).
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int, name varchar(20))",
            "insert into t values (1, 'x')",
        ] {
            run(&svc, &token, sql);
        }
        let types = |sql: &str| -> Vec<(String, bool)> {
            run(&svc, &token, sql)
                .columns
                .iter()
                .map(|c| (c.ty.to_string(), c.nullable))
                .collect()
        };
        let t = |ty: &str, nullable| (ty.to_string(), nullable);
        assert_eq!(
            types(
                "select 'abc', x'4142', x'', '', null, 'abc' as name, date '2024-01-02', \
                 time '03:04:05', timestamp '2024-01-02 03:04:05' from t"
            ),
            [
                t("VARCHAR(3)", false),
                t("BINARY(2)", false),
                t("BINARY(1)", false),
                t("VARCHAR(1)", false),
                t("VARCHAR(0)", true),
                t("VARCHAR(3)", false),
                t("DATE", false),
                t("TIME(9)", false),
                t("TIMESTAMP_NTZ(9)", false),
            ]
        );
        assert_eq!(
            types("select x from (select 'ab' x from t)"),
            [t("VARCHAR(2)", false)]
        );
        assert_eq!(
            types("select 'abc' x, count(*) from t group by 1")[0],
            t("VARCHAR(3)", false)
        );
        // Rows of a recursive CTE grow past the anchor's literal.
        let out = run(
            &svc,
            &token,
            "with recursive r as (select 'a' s union all select s || 'b' from r \
             where length(s) < 3) select s from r",
        );
        assert_eq!(out.rows.len(), 3);
        assert_eq!(out.columns[0].ty.to_string(), "VARCHAR(134217728)");
    }

    #[test]
    fn recursive_ctes_widen_numbers_as_snowflake_does() {
        // Recorded on Snowflake (#163).
        let svc = service();
        let token = login(&svc).session_token;
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        for (sql, ty, rows) in [
            (
                "with recursive r(n) as (select 1 union all select n + 1 from r where n < 3) select * from r",
                "NUMBER(38,0)",
                vec![num(1, 0), num(2, 0), num(3, 0)],
            ),
            (
                "with recursive r as (select 1 n union all select n + 1 from r where n < 3) select * from r",
                "NUMBER(38,0)",
                vec![num(1, 0), num(2, 0), num(3, 0)],
            ),
            (
                "with recursive r as (select 1.5 n union all select n * 2 from r where n < 10) select * from r",
                "NUMBER(38,1)",
                vec![num(15, 1), num(30, 1), num(60, 1), num(120, 1)],
            ),
        ] {
            let out = run(&svc, &token, sql);
            assert_eq!(out.columns[0].ty.to_string(), ty, "{sql}");
            let mut got: Vec<Value> = out.rows.into_iter().map(|r| r[0].clone()).collect();
            got.sort_by_key(|v| match v {
                Value::Number { unscaled, .. } => *unscaled,
                _ => 0,
            });
            assert_eq!(got, rows, "{sql}");
        }
    }

    /// A session over the table the `IFF` tests read.
    fn iff_table() -> (Service, String) {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int not null, n int, b boolean, s varchar(20), d number(10,2), f float)",
            "insert into t values (0, null, null, 'x', 1.25, 1.5), (3, 4, true, 'y', 2.50, 2.5)",
        ] {
            run(&svc, &token, sql);
        }
        (svc, token)
    }

    #[test]
    fn iff_types_follow_snowflake() {
        // Recorded on Snowflake (#150).
        let (svc, token) = iff_table();
        let types = |sql: &str| -> Vec<(String, bool)> {
            run(&svc, &token, sql)
                .columns
                .iter()
                .map(|c| (c.ty.to_string(), c.nullable))
                .collect()
        };
        let t = |ty: &str, nullable| (ty.to_string(), nullable);
        assert_eq!(
            types(
                "select iff(a>0, 1, 2), iff(a>0, 1, null), iff(a>0, null, 1), iff(a>0, 1, 1.5), \
                 iff(a>0, 1, 123.45), iff(a>0, 1, d), iff(a>0, a, d), iff(a>0, a, n), \
                 iff(a>0, a, 2), iff(a>0, 1, f), iff(b, 1, 2), iff(null, 1, 2), \
                 iff(a>0, iff(a>1, 1, 22), 333), iff(n > 0, n, -1), iff(n is not null, n, 0) \
                 from t"
            ),
            [
                t("NUMBER(1,0)", false),
                t("NUMBER(1,0)", true),
                t("NUMBER(1,0)", true),
                t("NUMBER(2,1)", false),
                t("NUMBER(5,2)", false),
                t("NUMBER(10,2)", true),
                t("NUMBER(38,2)", true),
                t("NUMBER(38,0)", true),
                t("NUMBER(38,0)", false),
                t("FLOAT", true),
                t("NUMBER(1,0)", false),
                t("NUMBER(1,0)", false),
                t("NUMBER(3,0)", false),
                t("NUMBER(38,0)", true),
                t("NUMBER(38,0)", true),
            ]
        );
        assert_eq!(
            types(
                "select iff(a>0, 'a', 'bcd'), iff(a>0, 'a', null), iff(a>0, s, null), \
                 iff(a>0, null, null), iff(a>0, 'abc'::varchar(5), 'x'), \
                 iff(a>0, 'x', iff(a>1, 'yy', 'zzz')), iff(a>0, x'01', x'020304'), \
                 iff(a>0, x'01', null), iff(a>0, true, null), iff(a>0, current_date, null) from t"
            ),
            [
                t("VARCHAR(3)", false),
                t("VARCHAR(134217728)", true),
                t("VARCHAR(134217728)", true),
                t("VARCHAR(0)", true),
                t("VARCHAR(5)", false),
                t("VARCHAR(3)", false),
                t("BINARY(3)", false),
                t("BINARY(1)", true),
                t("BOOLEAN", true),
                t("DATE", true),
            ]
        );
    }

    #[test]
    fn round_and_trunc_over_string_columns_and_float_scales() {
        // The types come from the recordings in #218 and #220; the values and
        // errors of a string column were probed on Snowflake on 2026-12-19.
        let (svc, token) = iff_table();
        run(
            &svc,
            &token,
            "create table sv (v varchar(30), w varchar(30) not null)",
        );
        run(
            &svc,
            &token,
            "insert into sv values ('1.567', '1.567'), ('1.2345650', '1.2345650'), \
             ('-1.2345650', '-1.2345650'), (' 1.5 ', ' 1.5 '), ('1e2', '1e2'), (null, '2')",
        );
        let types = |sql: &str| -> Vec<(String, bool)> {
            run(&svc, &token, sql)
                .columns
                .iter()
                .map(|c| (c.ty.to_string(), c.nullable))
                .collect()
        };
        let t = |ty: &str, nullable| (ty.to_string(), nullable);
        assert_eq!(
            types(
                "select trunc(v, 1), trunc(v), round(v, 1), round(v), trunc(w, 1), trunc(w) from sv"
            ),
            [
                t("NUMBER(19,1)", true),
                t("FLOAT", true),
                t("NUMBER(19,1)", true),
                t("FLOAT", true),
                t("NUMBER(19,1)", false),
                t("FLOAT", false)
            ]
        );
        assert_eq!(
            types("select trunc(v, s0) from (select v, 0 s0 from sv)"),
            [t("NUMBER(38,5)", true)]
        );
        assert_eq!(
            types("select trunc(1.567, 1::float), round(1.567, 1::float), trunc(1.5, 1)"),
            [
                t("FLOAT", false),
                t("FLOAT", false),
                t("NUMBER(2,1)", false)
            ]
        );
        let rows = |sql: &str| -> Vec<String> {
            run(&svc, &token, sql)
                .rows
                .iter()
                .map(|r| format!("{:?}", r[0]))
                .collect()
        };
        // Whitespace, an exponent and a NULL are read as Snowflake reads them;
        // a value of 6 or 7 places is rounded half away from zero to 5.
        assert_eq!(
            rows("select trunc(w, s7) from (select w, 7 s7 from sv) order by 1"),
            [
                "Number { unscaled: -123457, scale: 5 }",
                "Number { unscaled: 123457, scale: 5 }",
                "Number { unscaled: 150000, scale: 5 }",
                "Number { unscaled: 156700, scale: 5 }",
                "Number { unscaled: 200000, scale: 5 }",
                "Number { unscaled: 10000000, scale: 5 }"
            ]
        );
        let out = run(
            &svc,
            &token,
            "select trunc(v, 1) from sv order by 1 limit 1",
        );
        assert_eq!(
            out.rows,
            [[Value::Number {
                unscaled: -12,
                scale: 1
            }]]
        );
        let code = |sql: &str| svc.execute(&token, sql).unwrap_err().error.to_string();
        assert!(code("select trunc(1.5, -38)").starts_with("100050"));
        assert!(code("select round(1.5, -39)").starts_with("001040"));
        assert!(code("select trunc(s, 1) from t").starts_with("100038"));
        run(&svc, &token, "create table bad (v varchar(30))");
        run(
            &svc,
            &token,
            "insert into bad values (''), ('abc'), ('12345678901234.5')",
        );
        assert!(code("select trunc(v, 1) from bad where v = ''").starts_with("100038"));
        assert!(code("select trunc(v, 1) from bad where v = 'abc'").starts_with("100038"));
        assert!(
            code("select trunc(v, 1) from bad where v like '1234%'").starts_with("100039"),
            "14 integer digits are out of range"
        );
        // A literal such as 1.6e0 is a number on Snowflake too, so it gives a
        // NUMBER, unlike a FLOAT scale (#251).
        assert_eq!(
            rows("select trunc(1.567, 1.6e0)"),
            ["Number { unscaled: 1560, scale: 3 }"]
        );
        // Snowflake gives a NUMBER of scale 3 here; its precision is unprobed.
        assert_eq!(types("select trunc(1.567, 1.6e0)")[0].0, "NUMBER(18,3)");
    }

    #[test]
    fn case_number_types_follow_iff() {
        // Recorded on Snowflake for `CASE WHEN c THEN 1 ELSE 2 END` (#175); the
        // other rows apply the rules recorded for `IFF` (#150).
        let (svc, token) = iff_table();
        let types: Vec<String> = run(
            &svc,
            &token,
            "select case when a>0 then 1 else 2 end, case when a>0 then 1 end, \
             case when a>0 then 1 else 1.5 end, case when a>0 then 1 else d end, \
             case when a>0 then a else d end, case when a>0 then 1 when a>1 then 22 else 333 end, \
             case a when 1 then 1 else 1.5 end, case when a>0 then 1 else f end, \
             case when a>0 then 1 else null end, case when a>0 then 'a' else 'bcd' end from t",
        )
        .columns
        .iter()
        .map(|c| c.ty.to_string())
        .collect();
        assert_eq!(
            types,
            [
                "NUMBER(1,0)",
                "NUMBER(1,0)",
                "NUMBER(2,1)",
                "NUMBER(10,2)",
                "NUMBER(38,2)",
                "NUMBER(3,0)",
                "NUMBER(2,1)",
                "FLOAT",
                "NUMBER(1,0)",
                "VARCHAR(3)",
            ]
        );
    }

    #[test]
    fn decode_is_a_conditional_typed_like_case() {
        // Recorded on Snowflake (#193): `DECODE(e, s1, r1, …, default)` is a
        // `CASE e WHEN s1 …` in which NULL matches NULL.
        let (svc, token) = iff_table();
        let type_of = |sql: &str| -> (String, bool) {
            let out = run(&svc, &token, sql);
            (out.columns[0].ty.to_string(), out.columns[0].nullable)
        };
        let t = |ty: &str, nullable| (ty.to_string(), nullable);
        assert_eq!(
            type_of("select decode(1, 1, 'a')"),
            t("VARCHAR(134217728)", true)
        );
        assert_eq!(
            type_of("select decode(1, 2, 'a', 'b')"),
            t("VARCHAR(1)", false)
        );
        assert_eq!(
            type_of("select decode(true, true, 'abc'::varchar(20), 'u'::varchar(5))"),
            t("VARCHAR(20)", false)
        );
        assert_eq!(
            type_of("select decode(1, 1, 1, 2, 1.5)"),
            t("NUMBER(2,1)", true)
        );
        assert_eq!(
            type_of("select decode(1, 1, 2, 3, 4, 5, 6)"),
            t("NUMBER(1,0)", true)
        );
        assert_eq!(
            type_of("select decode(1, 1, null, 2, null)"),
            t("VARCHAR(0)", true)
        );
        assert_eq!(
            type_of("select decode(a, 0, s, 'zz') from t").0,
            "VARCHAR(20)"
        );

        let texts = |sql: &str| -> Vec<Option<String>> {
            run(&svc, &token, sql)
                .rows
                .into_iter()
                .map(|r| match &r[0] {
                    Value::Text(s) => Some(s.clone()),
                    Value::Null => None,
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        let one = |s: &str| vec![Some(s.to_string())];
        assert_eq!(texts("select decode(1, 1, 'a')"), one("a"));
        assert_eq!(texts("select decode(1, 2, 'a')"), vec![None]);
        assert_eq!(texts("select decode(1, 2, 'a', 'b')"), one("b"));
        // NULL matches NULL, in the expression or in a search value.
        assert_eq!(texts("select decode(null, null, 'x', 'y')"), one("x"));
        assert_eq!(
            texts("select decode(null, 1, 'a', null, 'b', 'c')"),
            one("b")
        );
        assert_eq!(texts("select decode(1, null, 'a', 1, 'b')"), one("b"));
        assert_eq!(texts("select decode(1, 2, 'a', null, 'b', 'c')"), one("c"));
        // The first match wins; a search value is converted to the expression's type.
        assert_eq!(texts("select decode(1, '1', 'x', 'y')"), one("x"));
        assert_eq!(
            texts("select decode(to_date('2024-01-02'), '2024-01-02'::date, 'd', 'n')"),
            one("d")
        );
        assert_eq!(
            texts("select decode(a, 0, 'zero', 3, 'three', 'other') from t order by a"),
            vec![Some("zero".into()), Some("three".into())]
        );
        assert_eq!(
            texts("select decode(n, null, 'none', 'some') from t order by a"),
            vec![Some("none".into()), Some("some".into())]
        );
        // Only the result taken is evaluated.
        let out = run(&svc, &token, "select decode(2, 1, 1/0, 2, 5)");
        assert_eq!(
            out.rows[0][0],
            Value::Number {
                unscaled: 5_000_000,
                scale: 6
            }
        );
        assert_eq!(out.columns[0].ty.to_string(), "NUMBER(7,6)");

        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate)
        };
        // A string that isn't a number beside a number fails as on Snowflake.
        assert_eq!(code("select decode('a', 1, 'x', 'y')").0, "100038");

        // The column is named after the call.
        assert_eq!(
            run(&svc, &token, "select decode(1, 1, 'a')").columns[0].name,
            "DECODE(1, 1, 'A')"
        );

        // Fewer than three arguments fail as on Snowflake.
        for sql in ["select decode()", "select decode(1)", "select decode(1, 2)"] {
            assert_eq!(code(sql), ("000938".into(), "22023".into()), "{sql}");
        }
    }

    #[test]
    fn iff_evaluates_and_fails_as_snowflake_does() {
        // Recorded on Snowflake (#150). A NULL condition takes the ELSE
        // branch, and only the branch taken is evaluated.
        let (svc, token) = iff_table();
        let num = |unscaled, scale| Value::Number { unscaled, scale };
        let mut out = run(
            &svc,
            &token,
            "select a, iff(a>0, 1, 1.5), iff(b, 'yes', 'no'), iff(a = 0, null, 10 / a), \
             iff(n > 0, n, -1) from t",
        );
        out.rows.sort_by_key(|r| match r[0] {
            Value::Number { unscaled, .. } => unscaled,
            _ => 0,
        });
        assert_eq!(
            out.rows,
            [
                vec![
                    num(0, 0),
                    num(15, 1),
                    Value::Text("no".into()),
                    Value::Null,
                    num(-1, 0),
                ],
                vec![
                    num(3, 0),
                    num(10, 1),
                    Value::Text("yes".into()),
                    num(3_333_333, 6),
                    num(4, 0),
                ],
            ]
        );
        assert_eq!(
            run(&svc, &token, "select iff(1 > 0, 1, 1/0), iff(null, 1, 2)").rows[0],
            [num(1_000_000, 6), num(2, 0)]
        );
        // The planned CASE is the same wherever the call appears.
        let out = run(
            &svc,
            &token,
            "select iff(a > 0, 'p', 'z') k, count(*) from t where iff(b, true, a = 0) \
             group by iff(a > 0, 'p', 'z') order by iff(a > 0, 'p', 'z')",
        );
        assert_eq!(out.columns[0].ty.to_string(), "VARCHAR(1)");
        assert_eq!(
            out.rows,
            [
                vec![Value::Text("p".into()), num(1, 0)],
                vec![Value::Text("z".into()), num(1, 0)],
            ]
        );

        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        };
        assert_eq!(
            code("select iff(n, 1, 2) from t"),
            (
                "001044".into(),
                "42P13".into(),
                "SQL compilation error: error line 0 at position 0\nInvalid argument types for \
                 function 'IFF': (NUMBER(38,0), NUMBER(1,0), NUMBER(1,0))"
                    .into()
            )
        );
        assert_eq!(code("select iff('true', 'yes', 'no')").0, "001044");
        assert_eq!(code("select iff(current_date, 1, 2)").0, "001044");
        assert_eq!(
            code("select iff(true, 1)"),
            (
                "000938".into(),
                "22023".into(),
                "SQL compilation error: error line 0 at position 0\nnot enough arguments for \
                 function [IFF], expected 3, got 2"
                    .into()
            )
        );
        assert_eq!(
            code("select iff(true, 1, 2, 3)"),
            (
                "000939".into(),
                "22023".into(),
                "SQL compilation error: error line 0 at position 0\ntoo many arguments for \
                 function [IFF] expected 3, got 4"
                    .into()
            )
        );
    }

    #[test]
    fn a_length_can_be_above_255() {
        let svc = service();
        let token = login(&svc).session_token;
        let run = |sql: &str| svc.execute(&token, sql);
        run("create database d").unwrap();
        run("create table t (s varchar(256), c char(1000), b binary(300))").unwrap();
        run("insert into t select repeat('x', 256), 'c', '41'").unwrap();
        let e = run("insert into t (s) select repeat('x', 257)").unwrap_err();
        assert_eq!(e.error.code, "100078");
        let out = run("select s, c, b, s::varchar(256), b::binary(8388608) from t").unwrap();
        let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(
            types,
            [
                "VARCHAR(256)",
                "VARCHAR(1000)",
                "BINARY(300)",
                "VARCHAR(256)",
                "BINARY(8388608)"
            ]
        );
    }

    #[test]
    fn string_and_binary_casts_keep_their_length() {
        // Recorded on Snowflake (#109).
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (s varchar, c varchar(10) not null)",
            "insert into t values ('abcdef', 'xy')",
        ] {
            run(&svc, &token, sql);
        }
        let out = run(
            &svc,
            &token,
            "select c::varchar(3), c::varchar(20) as c, s::varchar, 'a'::char, \
             try_cast(s as varchar(3)), '4142'::binary, x'4142'::binary(5), x'41ab'::varchar from t",
        );
        let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(
            types,
            [
                "VARCHAR(3)",
                "VARCHAR(20)",
                "VARCHAR(134217728)",
                "VARCHAR(1)",
                "VARCHAR(3)",
                "BINARY(67108864)",
                "BINARY(5)",
                "VARCHAR(134217728)",
            ]
        );
        assert_eq!(
            out.rows[0],
            [
                Value::text("xy"),
                Value::text("xy"),
                Value::text("abcdef"),
                Value::text("a"),
                Value::Null,
                Value::Binary(b"AB".to_vec()),
                Value::Binary(b"AB".to_vec()),
                Value::text("41AB"),
            ]
        );
        let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(
            nullable,
            [false, false, true, false, true, false, false, false]
        );
        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        };
        assert_eq!(
            code("select s::varchar(3) from t"),
            (
                "100078".into(),
                "22000".into(),
                "String 'abcdef' is too long and would be truncated".into()
            )
        );
        assert_eq!(code("select 'ab'::char").0, "100078");
        assert_eq!(
            code("select x'41424344'::binary(2)").2,
            "Binary value '41424344' is too long and would be truncated"
        );
        assert_eq!(
            code("select 'abc'::binary").2,
            "The following string is not a legal hex-encoded value: 'abc'"
        );
    }

    #[test]
    fn added_column_defaults_follow_snowflake_rules() {
        // Recorded on Snowflake (#153).
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table t (a int)",
            "insert into t values (1)",
        ] {
            run(&svc, &token, sql);
        }
        let code = |sql: &str| {
            let e = svc.execute(&token, sql).unwrap_err().error;
            (e.code, e.sqlstate, e.message)
        };
        assert_eq!(
            code("alter table t add column e int not null"),
            (
                "002200".into(),
                "22023".into(),
                "SQL compilation error: Non-nullable column 'E' cannot be added to non-empty table 'T' unless it has a non-null default value.".into()
            )
        );
        assert_eq!(
            code("alter table t add column e int not null default null").0,
            "002200"
        );
        assert_eq!(
            code("alter table t add column g int default 1+1"),
            (
                "002263".into(),
                "22000".into(),
                "SQL compilation error:\nInvalid column default expression [1 + 1]".into()
            )
        );
        // An empty table takes a NOT NULL column without a default.
        run(&svc, &token, "create table e (a int)");
        run(&svc, &token, "alter table e add column b int not null");
        run(&svc, &token, "alter table e add column c int default -5");
        assert_eq!(
            code("alter table t add column i date default date '2024-01-01'").0,
            "002263"
        );
        assert_eq!(
            code("alter table t add column i int default +3").0,
            "002263"
        );
        // The literal's type must fit the column's.
        assert_eq!(
            code("alter table t add column i int default 'abc'"),
            (
                "002023".into(),
                "22000".into(),
                "SQL compilation error:\nExpression type does not match column data type, expecting NUMBER(38,0) but got VARCHAR(3) for column I".into()
            )
        );
        for (i, (ty, default, fits)) in [
            ("float", "1", true),
            ("int", "1.5", true),
            ("varchar(2)", "'toolong'", true),
            ("variant", "'x'", true),
            ("date", "null", true),
            ("varchar(2)", "-1.5", false),
            ("boolean", "1", false),
            ("varchar(3)", "true", false),
            ("timestamp_ntz", "'2024-01-01'", false),
        ]
        .into_iter()
        .enumerate()
        {
            let sql = format!("alter table e add column x{i} {ty} default {default}");
            let result = svc.execute(&token, &sql);
            assert_eq!(result.is_ok(), fits, "{sql}");
            if !fits {
                assert_eq!(result.unwrap_err().error.code, "002023", "{sql}");
            }
        }
        assert_eq!(
            code("alter table t add column i binary default 'ab'"),
            (
                "002260".into(),
                "22000".into(),
                "SQL compilation error: Default values are not allowed on 'BINARY' columns.".into()
            )
        );
    }

    #[test]
    fn generic_objects_lifecycle() {
        let svc = service();
        let token = login(&svc).session_token;
        assert_eq!(
            status(
                &svc,
                &token,
                "create warehouse compute_wh warehouse_size = 'XSMALL' comment = 'etl'"
            ),
            "Warehouse COMPUTE_WH successfully created."
        );
        let whs = run(&svc, &token, "show warehouses like 'compute%'");
        assert_eq!(texts(&whs, "name"), ["COMPUTE_WH"]);
        assert_eq!(texts(&whs, "comment"), ["etl"]);
        status(
            &svc,
            &token,
            "alter warehouse compute_wh set warehouse_size = 'SMALL'",
        );
        status(&svc, &token, "alter warehouse compute_wh suspend");
        let whs = run(&svc, &token, "show warehouses");
        assert_eq!(texts(&whs, "size"), ["Small"]);
        assert_eq!(texts(&whs, "state"), ["SUSPENDED"]);

        // Schema-level objects resolve against the session context.
        assert_eq!(
            svc.execute(&token, "create stage s1")
                .unwrap_err()
                .error
                .code,
            "090105"
        );
        status(&svc, &token, "create database shop");
        assert_eq!(
            status(&svc, &token, "create file format csv_ff type = csv"),
            "File format CSV_FF successfully created."
        );
        let ffs = run(&svc, &token, "show file formats in schema shop.public");
        assert_eq!(texts(&ffs, "name"), ["CSV_FF"]);
        assert_eq!(texts(&ffs, "schema_name"), ["PUBLIC"]);

        // DROP, UNDROP and rename.
        status(&svc, &token, "create tag cost_center");
        assert_eq!(
            status(&svc, &token, "drop tag cost_center"),
            "COST_CENTER successfully dropped."
        );
        assert_eq!(
            svc.execute(&token, "describe stage nope")
                .unwrap_err()
                .error
                .code,
            "002003"
        );
        assert_eq!(
            status(&svc, &token, "undrop tag cost_center"),
            "Tag COST_CENTER successfully restored."
        );
        assert_eq!(
            svc.execute(&token, "undrop tag cost_center")
                .unwrap_err()
                .error
                .code,
            "002002"
        );
        status(&svc, &token, "alter tag cost_center rename to cc");
        assert_eq!(texts(&run(&svc, &token, "show tags"), "name"), ["CC"]);
    }

    /// Scopes recorded from real Snowflake (#98).
    #[test]
    fn generic_object_scopes_match_snowflake() {
        let svc = service();
        let token = login(&svc).session_token;

        // Event routing tables are account-level: no database is needed.
        assert_eq!(
            status(&svc, &token, "create event routing table ert"),
            "Event routing table ERT successfully created."
        );
        let ert = run(&svc, &token, "show event routing tables");
        assert_eq!(texts(&ert, "name"), ["ERT"]);

        // Gateways, external agents and restricted session scopes live in a
        // schema, so a one-part name needs a current schema.
        for ty in ["gateway", "external agent", "restricted session scope"] {
            assert_eq!(
                svc.execute(&token, &format!("create {ty} g"))
                    .unwrap_err()
                    .error
                    .code,
                "090105",
                "{ty}"
            );
        }
        status(&svc, &token, "create database db");
        status(&svc, &token, "create schema db.s");
        status(&svc, &token, "create database other");
        for (ty, plural) in [
            ("gateway", "gateways"),
            ("external agent", "external agents"),
            ("restricted session scope", "restricted session scopes"),
        ] {
            status(&svc, &token, &format!("create {ty} db.s.g"));
            let shown = run(&svc, &token, &format!("show {plural} in schema db.s"));
            assert_eq!(texts(&shown, "name"), ["G"], "{ty}");
            assert_eq!(texts(&shown, "database_name"), ["DB"], "{ty}");
            assert_eq!(texts(&shown, "schema_name"), ["S"], "{ty}");
            let elsewhere = run(
                &svc,
                &token,
                &format!("show {plural} in schema other.public"),
            );
            assert!(elsewhere.rows.is_empty(), "{ty}");
            status(&svc, &token, &format!("drop {ty} db.s.g"));
        }
    }

    #[test]
    fn warehouses_are_validated_normalised_and_shown_like_snowflake() {
        let svc = service();
        let token = login(&svc).session_token;
        status(
            &svc,
            &token,
            "create warehouse wh warehouse_size = 'x-small' auto_resume = false initially_suspended = true",
        );
        let show = run(&svc, &token, "show warehouses like 'WH'");
        let col = |name: &str| texts(&show, name)[0].clone();
        assert_eq!(col("size"), "X-Small");
        assert_eq!(col("state"), "SUSPENDED");
        assert_eq!(col("type"), "STANDARD");
        assert_eq!(col("auto_resume"), "false");
        assert_eq!(col("scaling_policy"), "STANDARD");
        assert_eq!(col("generation"), "1");
        // Suspended from the start, yet resumed_on is not NULL (Go drivers scan it
        // into a non-null time; found by the Terraform e2e).
        let resumed = show
            .columns
            .iter()
            .position(|c| c.name == "resumed_on")
            .unwrap();
        assert_ne!(show.rows[0][resumed], Value::Null);
        assert_eq!(col("resource_constraint"), "STANDARD_GEN_1");
        assert!(col("uuid").parse::<u64>().is_ok());
        let numbers: Vec<Value> = [
            "auto_suspend",
            "min_cluster_count",
            "query_acceleration_max_scale_factor",
        ]
        .iter()
        .map(|c| {
            let i = show.columns.iter().position(|x| x.name == *c).unwrap();
            show.rows[0][i].clone()
        })
        .collect();
        assert_eq!(
            numbers,
            [600, 1, 8].map(|n| Value::Number {
                unscaled: n,
                scale: 0
            })
        );

        status(&svc, &token, "alter warehouse wh resume");
        status(&svc, &token, "use warehouse wh");
        status(
            &svc,
            &token,
            "alter warehouse wh set warehouse_size = '2X-LARGE' max_cluster_count = 3",
        );
        let show = run(&svc, &token, "show warehouses");
        assert_eq!(texts(&show, "state"), ["STARTED"]);
        assert_eq!(texts(&show, "size"), ["2X-Large"]);
        assert_eq!(texts(&show, "is_current"), ["Y"]);

        for (bad, code) in [
            ("alter warehouse wh set warehouse_size = 'HUGE'", "001421"),
            ("alter warehouse wh set auto_resume = maybe", "001008"),
            ("alter warehouse wh set min_cluster_count = 5", "090075"),
            ("create warehouse wh2 warehouse_type = 'gpu'", "001420"),
        ] {
            assert_eq!(
                svc.execute(&token, bad).unwrap_err().error.code,
                code,
                "{bad}"
            );
        }
        let desc = run(&svc, &token, "describe warehouse wh");
        assert_eq!(texts(&desc, "kind"), ["WAREHOUSE"]);
    }

    /// Invalid property values and the errors recorded for them on a real
    /// account (#36, #118): statement, code, SQLSTATE, message. Messages name
    /// keys upper-cased; Snowflake echoes some as the statement spelled them.
    const INVALID_PROPERTY_VALUES: &[(&str, &str, &str, &str)] = &[
        (
            "create warehouse w warehouse_size = 'HUGE' initially_suspended = true",
            "001421",
            "22023",
            "SQL compilation error:\ninvalid type of property 'HUGE' for 'WAREHOUSE_SIZE'",
        ),
        (
            "create warehouse w warehouse_type = 'bogus' initially_suspended = true",
            "001420",
            "22023",
            "SQL compilation error:\ninvalid property 'bogus' for 'WAREHOUSE_TYPE'",
        ),
        (
            "create warehouse w auto_suspend = 'abc' initially_suspended = true",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value ['abc'] for parameter 'AUTO_SUSPEND'",
        ),
        (
            "create warehouse w auto_suspend = 1.5 initially_suspended = true",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [1.5] for parameter 'AUTO_SUSPEND'",
        ),
        (
            "create warehouse w auto_suspend = 2147483648 initially_suspended = true",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [2147483648] for parameter 'AUTO_SUSPEND'",
        ),
        (
            "create warehouse w auto_resume = 'maybe' initially_suspended = true",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value ['maybe'] for parameter 'AUTO_RESUME'",
        ),
        (
            "create warehouse w scaling_policy = 'fast' initially_suspended = true",
            "001422",
            "22023",
            "SQL compilation error:\ninvalid value 'fast' for property 'SCALING_POLICY'",
        ),
        (
            "create warehouse w generation = '3' initially_suspended = true",
            "001422",
            "22023",
            "SQL compilation error:\ninvalid value 'GENERATION' for property '3'",
        ),
        (
            "create warehouse w min_cluster_count = 0 initially_suspended = true",
            "001422",
            "22023",
            "SQL compilation error:\ninvalid value '0' for property 'MIN_CLUSTER_COUNT'",
        ),
        (
            "create warehouse w query_acceleration_max_scale_factor = 101 initially_suspended = true",
            "001422",
            "22023",
            "SQL compilation error:\ninvalid value '101' for property 'QUERY_ACCELERATION_MAX_SCALE_FACTOR'",
        ),
        (
            "create warehouse w max_cluster_count = 400 initially_suspended = true",
            "090074",
            "22000",
            "Maximum number of clusters for warehouse 'W' exceeded, requested 400 and limit is 300.",
        ),
        (
            "create warehouse w min_cluster_count = 3 max_cluster_count = 2 initially_suspended = true",
            "090075",
            "22000",
            "Maximum cluster count of warehouse 'W' cannot be lower than minimum cluster count",
        ),
        (
            "create warehouse w max_concurrency_level = -1 initially_suspended = true",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [-1] for parameter 'MAX_CONCURRENCY_LEVEL'",
        ),
        (
            "create warehouse w statement_timeout_in_seconds = 999999999 initially_suspended = true",
            "001817",
            "42601",
            "SQL compilation error: \nparameter value out of range: 999,999,999. Must be between 0 and 604,800.",
        ),
        (
            "alter user pu set timezone = 'Not/AZone'",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [Not/AZone] for parameter 'TIMEZONE'",
        ),
        (
            "alter user pu set lock_timeout = 'abc'",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value ['abc'] for parameter 'LOCK_TIMEOUT'",
        ),
        (
            "alter user pu set type = 'robot'",
            "001422",
            "22023",
            "SQL compilation error:\ninvalid value 'robot' for property 'TYPE'",
        ),
        // Parameter rules, shared with login (#102).
        (
            "alter user pu set client_prefetch_threads = 11",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [11] for parameter 'CLIENT_PREFETCH_THREADS'",
        ),
        (
            "alter user pu set two_digit_century_start = 1000",
            "001008",
            "22023",
            "SQL compilation error:\ninvalid value [1,000] for parameter 'TWO_DIGIT_CENTURY_START'",
        ),
        (
            "alter user pu set statement_timeout_in_seconds = -1",
            "001817",
            "42601",
            "SQL compilation error: \nparameter value out of range: -1. Must be between 0 and 604,800.",
        ),
    ];

    #[test]
    fn invalid_property_values_fail_as_on_snowflake() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "create user pu");
        for &(sql, code, sqlstate, message) in INVALID_PROPERTY_VALUES {
            let err = svc.execute(&token, sql).unwrap_err().error;
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                (code, sqlstate, message),
                "{sql}"
            );
        }
        // Accepted on Snowflake (recorded).
        run(
            &svc,
            &token,
            "create warehouse neg auto_suspend = -5 initially_suspended = true",
        );
        let show = run(&svc, &token, "show warehouses like 'NEG'");
        assert_eq!(show.rows.len(), 1);
        run(&svc, &token, "alter user pu set days_to_expiry = -1");
        run(&svc, &token, "alter user pu set lock_timeout = -1");
        run(&svc, &token, "alter user pu set timezone = 'Etc/GMT+9'");
    }

    // Recorded (#36, #118).
    #[test]
    fn adding_an_existing_column_fails_as_on_snowflake() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in ["create database d", "create table t (note string)"] {
            run(&svc, &token, sql);
        }
        let err = svc
            .execute(&token, "alter table t add column note varchar")
            .unwrap_err()
            .error;
        assert_eq!(
            (
                err.code.as_str(),
                err.sqlstate.as_str(),
                err.message.as_str()
            ),
            (
                "001430",
                "42601",
                "SQL compilation error:\ncolumn 'NOTE' already exists"
            )
        );
    }

    #[test]
    fn users_and_roles_read_back_like_snowflake() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create role analyst comment = 'reads'");
        status(&svc, &token, "use role analyst");
        let roles = run(&svc, &token, "show roles");
        assert_eq!(texts(&roles, "name"), ["ANALYST"]);
        assert_eq!(texts(&roles, "is_current"), ["Y"]);
        assert_eq!(texts(&roles, "owner"), ["PUBLIC"]);

        status(
            &svc,
            &token,
            "create user bob password = 'not-real' default_role = analyst must_change_password = TRUE default_secondary_roles = ('ALL')",
        );
        let users = run(&svc, &token, "show users");
        let col = |name: &str| texts(&users, name)[0].clone();
        assert_eq!(col("login_name"), "BOB");
        assert_eq!(col("display_name"), "BOB");
        assert_eq!(col("default_role"), "ANALYST");
        assert_eq!(col("must_change_password"), "true");
        assert_eq!(col("has_password"), "true");
        assert_eq!(col("default_secondary_roles"), r#"["ALL"]"#);
        assert_eq!(col("owner"), "ANALYST");

        let desc = run(&svc, &token, "describe user bob");
        let props: HashMap<String, String> = texts(&desc, "property")
            .into_iter()
            .zip(texts(&desc, "value"))
            .collect();
        assert_eq!(props["PASSWORD"], "********");
        assert_eq!(props["DISABLED"], "false");
        assert_eq!(props["EMAIL"], "null");
        assert_eq!(props["MUST_CHANGE_PASSWORD"], "true");
        assert_eq!(
            svc.execute(&token, "alter user bob set disabled = sometimes")
                .unwrap_err()
                .error
                .code,
            "001008"
        );
    }

    // Column names and order recorded from a real account (#36, #97). Clients
    // such as the Terraform provider read SHOW output by position, so order matters.
    const SHOW_DATABASES: &[&str] = &[
        "created_on",
        "name",
        "is_default",
        "is_current",
        "origin",
        "owner",
        "comment",
        "options",
        "retention_time",
        "kind",
        "owner_role_type",
        "object_visibility",
        "data_quality_monitoring_settings",
        "resharing_settings",
    ];
    const SHOW_SCHEMAS: &[&str] = &[
        "created_on",
        "name",
        "is_default",
        "is_current",
        "database_name",
        "owner",
        "comment",
        "options",
        "retention_time",
        "owner_role_type",
        "classification_profile_database",
        "classification_profile_schema",
        "classification_profile",
        "object_visibility",
        "is_nested",
    ];
    const SHOW_TABLES: &[&str] = &[
        "created_on",
        "name",
        "database_name",
        "schema_name",
        "kind",
        "comment",
        "cluster_by",
        "rows",
        "bytes",
        "owner",
        "retention_time",
        "automatic_clustering",
        "change_tracking",
        "search_optimization",
        "search_optimization_progress",
        "search_optimization_bytes",
        "is_external",
        "enable_schema_evolution",
        "owner_role_type",
        "is_event",
        "is_hybrid",
        "is_iceberg",
        "is_dynamic",
        "is_immutable",
        "is_interactive",
        "row_timestamp",
        "error_logging",
        "is_cluster_by_auto",
    ];
    const DESCRIBE_TABLE: &[&str] = &[
        "name",
        "type",
        "kind",
        "null?",
        "default",
        "primary key",
        "unique key",
        "check",
        "expression",
        "comment",
        "policy name",
        "privacy domain",
        "write default",
    ];
    const SHOW_USERS: &[&str] = &[
        "name",
        "created_on",
        "login_name",
        "display_name",
        "first_name",
        "last_name",
        "email",
        "mins_to_unlock",
        "days_to_expiry",
        "comment",
        "disabled",
        "must_change_password",
        "snowflake_lock",
        "default_warehouse",
        "default_namespace",
        "default_role",
        "default_secondary_roles",
        "ext_authn_duo",
        "ext_authn_uid",
        "mins_to_bypass_mfa",
        "owner",
        "last_success_login",
        "expires_at_time",
        "locked_until_time",
        "has_password",
        "has_rsa_public_key",
        "type",
        "has_mfa",
        "has_pat",
        "has_workload_identity",
        "allowed_interfaces",
        "is_from_organization_user",
    ];
    const SHOW_ROLES: &[&str] = &[
        "created_on",
        "name",
        "is_default",
        "is_current",
        "is_inherited",
        "assigned_to_users",
        "granted_to_roles",
        "granted_roles",
        "owner",
        "comment",
        "is_from_organization_user_group",
    ];
    const SHOW_WAREHOUSES: &[&str] = &[
        "name",
        "state",
        "type",
        "size",
        "min_cluster_count",
        "max_cluster_count",
        "started_clusters",
        "running",
        "queued",
        "is_default",
        "is_current",
        "auto_suspend",
        "auto_resume",
        "available",
        "provisioning",
        "quiescing",
        "other",
        "created_on",
        "resumed_on",
        "updated_on",
        "owner",
        "comment",
        "enable_query_acceleration",
        "query_acceleration_max_scale_factor",
        "resource_monitor",
        "actives",
        "pendings",
        "failed",
        "suspended",
        "uuid",
        "scaling_policy",
        "owner_role_type",
        "resource_constraint",
        "generation",
        "query_throughput_multiplier",
        "max_query_performance_level",
        "disabled_reasons",
        "tables",
    ];

    #[test]
    fn show_and_describe_return_the_recorded_columns_in_order() {
        let svc = seeded();
        let token = login(&svc).session_token;
        for sql in [
            "create table t (id int)",
            "create warehouse wh initially_suspended = true",
            "create role analyst",
            "create user bob",
        ] {
            status(&svc, &token, sql);
        }
        let mut outputs = HashMap::new();
        for (sql, expected) in [
            ("show databases like 'ANALYTICS'", SHOW_DATABASES),
            ("show schemas like 'Raw'", SHOW_SCHEMAS),
            ("show tables like 'T'", SHOW_TABLES),
            ("describe table t", DESCRIBE_TABLE),
            ("show users like 'BOB'", SHOW_USERS),
            ("show roles like 'ANALYST'", SHOW_ROLES),
            ("show warehouses like 'WH'", SHOW_WAREHOUSES),
        ] {
            let out = run(&svc, &token, sql);
            let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, expected, "{sql}");
            assert!(out.columns.iter().all(|c| c.nullable), "{sql}");
            assert_eq!(out.rows.len(), 1, "{sql}");
            assert_eq!(out.rows[0].len(), expected.len(), "{sql}");
            outputs.insert(sql, out);
        }

        // Values for the columns this change adds (see the internals notes).
        let value = |sql: &str, column: &str| {
            let out = &outputs[sql];
            let i = out.columns.iter().position(|c| c.name == column).unwrap();
            out.rows[0][i].clone()
        };
        let nulls = [
            ("show databases like 'ANALYTICS'", "resharing_settings"),
            ("show schemas like 'Raw'", "classification_profile_database"),
            ("show schemas like 'Raw'", "classification_profile_schema"),
            ("show schemas like 'Raw'", "classification_profile"),
            ("describe table t", "write default"),
            ("show warehouses like 'WH'", "query_throughput_multiplier"),
            ("show warehouses like 'WH'", "max_query_performance_level"),
            ("show warehouses like 'WH'", "disabled_reasons"),
        ];
        for (sql, column) in nulls {
            assert_eq!(value(sql, column), Value::Null, "{sql}: {column}");
        }
        let texts = [
            ("show schemas like 'Raw'", "is_nested", "false"),
            ("show users like 'BOB'", "allowed_interfaces", "[ALL]"),
            ("show tables like 'T'", "is_dynamic", "N"),
            ("show tables like 'T'", "row_timestamp", "OFF"),
            ("show tables like 'T'", "is_cluster_by_auto", "N"),
            (
                "show roles like 'ANALYST'",
                "is_from_organization_user_group",
                "N",
            ),
        ];
        for (sql, column, text) in texts {
            assert_eq!(value(sql, column), Value::text(text), "{sql}: {column}");
        }
    }

    #[test]
    fn show_users_upper_cases_allowed_interfaces() {
        // Recorded: `('streamlit')` shows as `[STREAMLIT]`.
        let svc = seeded();
        let token = login(&svc).session_token;
        status(
            &svc,
            &token,
            "create user carol allowed_interfaces = ('streamlit')",
        );
        let out = run(&svc, &token, "show users like 'CAROL'");
        let i = out
            .columns
            .iter()
            .position(|c| c.name == "allowed_interfaces")
            .unwrap();
        assert_eq!(out.rows[0][i], Value::text("[STREAMLIT]"));
    }

    #[test]
    fn parameters_sent_at_login_show_at_session_level() {
        let svc = service();
        let sent = [
            ("TIMEZONE", "Europe/Paris"),
            ("timezone", "Asia/Tokyo"),
            ("AUTOCOMMIT", "no"),
            ("CLIENT_PREFETCH_THREADS", "abc"),
            ("NOT_A_PARAMETER_XYZ", "x"),
        ];
        let token = svc
            .login(
                &Credentials {
                    account: None,
                    user: Some("alice".into()),
                },
                &RequestedContext {
                    parameters: sent
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    ..RequestedContext::default()
                },
            )
            .unwrap()
            .session_token;
        for sql in ["show parameters in session", "show parameters"] {
            let out = run(&svc, &token, sql);
            let (keys, values, levels) = (
                texts(&out, "key"),
                texts(&out, "value"),
                texts(&out, "level"),
            );
            let shown = |key: &str| {
                let i = keys.iter().position(|k| k == key).unwrap();
                (values[i].as_str(), levels[i].as_str())
            };
            assert_eq!(shown("TIMEZONE"), ("Asia/Tokyo", "SESSION"), "{sql}");
            assert_eq!(shown("AUTOCOMMIT"), ("false", "SESSION"), "{sql}");
            assert_eq!(shown("CLIENT_PREFETCH_THREADS"), ("4", ""), "{sql}");
            assert!(!keys.contains(&"NOT_A_PARAMETER_XYZ".to_string()));
        }
        // Other sessions and other scopes keep their defaults.
        let other = login(&svc).session_token;
        let out = run(&svc, &other, "show parameters like 'TIMEZONE' in session");
        assert_eq!(texts(&out, "level"), [""]);
        for scope in ["in account", "in user"] {
            let out = run(
                &svc,
                &token,
                &format!("show parameters like 'TIMEZONE' {scope}"),
            );
            assert_eq!(texts(&out, "value"), ["America/Los_Angeles"], "{scope}");
            assert_eq!(texts(&out, "level"), [""], "{scope}");
        }
    }

    #[test]
    fn show_parameters_reports_the_level_a_value_was_set_at() {
        let svc = service();
        let token = login(&svc).session_token;
        status(
            &svc,
            &token,
            "create warehouse pw statement_timeout_in_seconds = 60",
        );
        let out = run(
            &svc,
            &token,
            "show parameters like 'STATEMENT_%' in warehouse pw",
        );
        assert_eq!(
            texts(&out, "key"),
            [
                "STATEMENT_QUEUED_TIMEOUT_IN_SECONDS",
                "STATEMENT_TIMEOUT_IN_SECONDS"
            ]
        );
        assert_eq!(texts(&out, "value"), ["0", "60"]);
        assert_eq!(texts(&out, "default"), ["0", "172800"]);
        assert_eq!(texts(&out, "level"), ["", "WAREHOUSE"]);

        status(
            &svc,
            &token,
            "create user pu timezone = 'Asia/Tokyo' autocommit = FALSE",
        );
        let out = run(&svc, &token, "show parameters like 'TIMEZONE' for user pu");
        assert_eq!(
            (texts(&out, "value"), texts(&out, "level")),
            (vec!["Asia/Tokyo".to_string()], vec!["USER".to_string()])
        );
        let out = run(&svc, &token, "show parameters like 'AUTOCOMMIT' in user pu");
        assert_eq!(texts(&out, "value"), ["false"]);
        status(&svc, &token, "alter user pu unset timezone");
        let out = run(&svc, &token, "show parameters like 'TIMEZONE' in user pu");
        assert_eq!(texts(&out, "level"), [""]);

        assert_eq!(
            svc.execute(&token, "show parameters in warehouse nope")
                .unwrap_err()
                .error
                .code,
            "002003"
        );
        assert_eq!(
            svc.execute(&token, "alter user pu set lock_timeout = soon")
                .unwrap_err()
                .error
                .code,
            "001008"
        );
        let session = run(&svc, &token, "show parameters");
        assert!(texts(&session, "key").contains(&"TIMEZONE".to_string()));
    }

    #[test]
    fn current_time_functions_follow_the_service_clock() {
        // 2024-03-01 12:34:56.789012 UTC.
        let start = Timestamp::from_micros(1_709_296_496_789_012);
        let clock = VirtualClock::starting_at(start);
        let svc = Service::new(Arc::new(clock.clone()));
        let token = login(&svc).session_token;
        let ltz = |ts: Timestamp| Value::TimestampLtz(i128::from(ts.as_micros()) * 1000);
        let day = |ts: Timestamp| {
            Value::Date(i32::try_from(ts.as_micros().div_euclid(86_400_000_000)).unwrap())
        };
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (id int, at timestamp_ltz default current_timestamp())",
        );
        run(&svc, &token, "insert into t (id) values (1)");
        let later = start.add_micros(86_400_000_000 + 1);
        clock.set(later);
        run(&svc, &token, "insert into t select 2, current_timestamp()");
        let out = run(
            &svc,
            &token,
            "select current_timestamp(), sysdate(), current_date()",
        );
        assert_eq!(
            out.rows,
            [vec![
                ltz(later),
                Value::TimestampNtz(i128::from(later.as_micros()) * 1000),
                day(later),
            ]]
        );
        let out = run(&svc, &token, "select id, at from t order by id");
        assert_eq!(
            out.rows,
            [
                vec![
                    Value::Number {
                        unscaled: 1,
                        scale: 0
                    },
                    ltz(start)
                ],
                vec![
                    Value::Number {
                        unscaled: 2,
                        scale: 0
                    },
                    ltz(later)
                ],
            ]
        );
        let out = run(
            &svc,
            &token,
            "select id from t where at < current_timestamp()",
        );
        assert_eq!(
            out.rows,
            [vec![Value::Number {
                unscaled: 1,
                scale: 0
            }]]
        );
    }

    #[test]
    fn trunc_to_week_reads_the_session_week_start() {
        // Recorded on Snowflake (#223): 2024-05-17 is a Friday.
        let svc = service();
        let login = |parameters: Vec<(String, String)>| {
            svc.login(
                &Credentials {
                    account: None,
                    user: Some("alice".into()),
                },
                &RequestedContext {
                    parameters,
                    ..RequestedContext::default()
                },
            )
            .unwrap()
            .session_token
        };
        let week = |token: &str| {
            let out = run(
                &svc,
                token,
                "select trunc(to_date('2024-05-17'), 'week')::varchar as \"d\"",
            );
            texts(&out, "d")
        };
        assert_eq!(week(&login(vec![])), ["2024-05-13"]);
        for (n, want) in [
            ("0", "2024-05-13"),
            ("1", "2024-05-13"),
            ("2", "2024-05-14"),
            ("3", "2024-05-15"),
            ("4", "2024-05-16"),
            ("5", "2024-05-17"),
            ("6", "2024-05-11"),
            ("7", "2024-05-12"),
        ] {
            let token = login(vec![("WEEK_START".into(), n.into())]);
            assert_eq!(week(&token), [want], "WEEK_START {n}");
        }
    }

    #[test]
    fn week_functions_follow_the_session_week_parameters() {
        // Recorded on Snowflake (#255): 2024-12-31 is a Tuesday.
        let svc = service();
        let token = login(&svc).session_token;
        let read = |want: [&str; 4]| {
            let out = run(
                &svc,
                &token,
                "select dayofweek(d)::varchar, week(d)::varchar, yearofweek(d)::varchar, \
                 date_trunc(week, d)::varchar from (select to_date('2024-12-31') as d, 1 as week)",
            );
            assert_eq!(
                out.columns
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                [
                    "DAYOFWEEK(D)::VARCHAR",
                    "WEEK(D)::VARCHAR",
                    "YEAROFWEEK(D)::VARCHAR",
                    "DATE_TRUNC(WEEK, D)::VARCHAR",
                ]
            );
            assert_eq!(out.rows, [want.map(|w| Value::Text(w.into())).to_vec()]);
        };
        read(["2", "1", "2025", "2024-12-30"]);
        run(
            &svc,
            &token,
            "alter session set week_start = 2, week_of_year_policy = 1",
        );
        read(["1", "54", "2024", "2024-12-31"]);
        run(
            &svc,
            &token,
            "alter session unset week_start, week_of_year_policy",
        );
        read(["2", "1", "2025", "2024-12-30"]);
        // A column name and a comparison over the functions.
        let out = run(
            &svc,
            &token,
            "select date_trunc('Month', d) from (select to_date('2024-12-31') as d) \
             where week(d) = 1",
        );
        assert_eq!(out.columns[0].name, "DATE_TRUNC('MONTH', D)");
        for (sql, code) in [
            ("select dayofweek('2024-12-31')", "002016"),
            ("select date_trunc(bogus, to_date('2024-12-31'))", "002151"),
            ("select week()", "000938"),
        ] {
            assert_eq!(failure(&svc, &token, sql).0, code, "{sql}");
        }
    }

    /// Recorded on Snowflake (#255): any column, qualified or not and also
    /// one of an outer query, names the part by its last name.
    #[test]
    fn date_trunc_reads_the_part_from_a_column_name() {
        let svc = service();
        let token = login(&svc).session_token;
        let w = "with w as (select to_date('2024-01-01') as d, 1 as week) ";
        let x = "from (select to_date('2024-12-31') as d2) as x";
        for sql in [
            format!("{w}select (select max(date_trunc(week, x.d2))::varchar {x}) as \"r\" from w"),
            format!(
                "{w}select (select max(date_trunc(w.week, x.d2))::varchar {x}) as \"r\" from w"
            ),
            format!(
                "{w}select '2024-12-30' as \"r\" from w where exists \
                 (select 1 {x} where date_trunc(week, x.d2) = to_date('2024-12-30'))"
            ),
            format!(
                "select date_trunc(t.week, x.d2)::varchar as \"r\" {x}, (select 1 as week) as t"
            ),
            format!("select date_trunc(t.week, x.d2)::varchar as \"r\" {x}, (select 1 as a) as t"),
            format!("select date_trunc(zz.week, x.d2)::varchar as \"r\" {x}"),
            format!("select date_trunc(a.b.week, x.d2)::varchar as \"r\" {x}"),
        ] {
            let out = run(&svc, &token, &sql);
            assert_eq!(texts(&out, "r"), ["2024-12-30"], "{sql}");
        }
        // With the arguments swapped the value's name is taken as the part.
        for (sql, code) in [
            (
                "select date_trunc(d, week) from (select to_date('2024-05-17') as d)",
                "000904",
            ),
            (
                "select date_trunc(d, week) from (select to_date('2024-05-17') as d, 1 as week)",
                "002016",
            ),
            (
                "select date_trunc(x, week) from (select to_date('2024-05-17') as x, 1 as week)",
                "002151",
            ),
            (
                "select date_trunc(t.bogus, to_date('2024-05-17')) from (select 1 as bogus) as t",
                "002151",
            ),
        ] {
            assert_eq!(failure(&svc, &token, sql).0, code, "{sql}");
        }
    }

    fn failure(svc: &Service, token: &str, sql: &str) -> (String, String, String) {
        let e = svc.execute(token, sql).unwrap_err().error;
        (e.code.clone(), e.sqlstate.clone(), e.message)
    }

    /// `key`'s value and level as `SHOW PARAMETERS` reports them.
    fn parameter(svc: &Service, token: &str, key: &str) -> (String, String) {
        let out = run(
            svc,
            token,
            &format!("show parameters like '{key}' in session"),
        );
        (
            texts(&out, "value").remove(0),
            texts(&out, "level").remove(0),
        )
    }

    fn set_to(value: &str) -> (String, String) {
        (value.to_string(), "SESSION".to_string())
    }

    /// Recorded on Snowflake (#255).
    #[test]
    fn alter_session_sets_and_unsets_parameters() {
        let svc = service();
        let token = login(&svc).session_token;
        let out = run(
            &svc,
            &token,
            "ALTER SESSION SET timezone = 'Asia/Tokyo' Week_Start = 007, query_tag == abc;",
        );
        assert_eq!(out.kind, StatementKind::AlterSession);
        assert_eq!(texts(&out, "status"), ["Statement executed successfully."]);
        assert_eq!(out.time_zone, "Asia/Tokyo");
        assert_eq!(parameter(&svc, &token, "TIMEZONE"), set_to("Asia/Tokyo"));
        assert_eq!(parameter(&svc, &token, "WEEK_START"), set_to("7"));
        assert_eq!(parameter(&svc, &token, "QUERY_TAG"), set_to("ABC"));

        let out = run(&svc, &token, "alter session unset timezone, week_start");
        assert_eq!(out.kind, StatementKind::AlterSession);
        assert_eq!(out.time_zone, "America/Los_Angeles");
        let default = ("0".to_string(), String::new());
        assert_eq!(parameter(&svc, &token, "WEEK_START"), default);
        assert_eq!(parameter(&svc, &token, "QUERY_TAG"), set_to("ABC"));
        for sql in [
            "alter session set query_tag = null",
            "alter session set query_tag = Default",
            "alter session unset query_tag",
        ] {
            run(&svc, &token, "alter session set query_tag = 'x'");
            run(&svc, &token, sql);
            assert_eq!(parameter(&svc, &token, "QUERY_TAG").1, "", "{sql}");
        }
        // Another session sees none of it.
        let other = login(&svc).session_token;
        run(&svc, &token, "alter session set query_tag = 'x'");
        assert_eq!(parameter(&svc, &other, "QUERY_TAG").1, "");
    }

    #[test]
    fn alter_session_reads_values_as_snowflake_does() {
        let svc = service();
        let token = login(&svc).session_token;
        for (value, key, want) in [
            ("query_tag = 'it''s'", "QUERY_TAG", "it's"),
            ("query_tag = 'a\\\\b'", "QUERY_TAG", "a\\b"),
            ("query_tag = \"a\"\"b\"", "QUERY_TAG", "a\"b"),
            ("query_tag = $$x y$$", "QUERY_TAG", "x y"),
            ("query_tag = \"AbC\"", "QUERY_TAG", "AbC"),
            ("query_tag = Ab.cD", "QUERY_TAG", "Ab.cD"),
            ("query_tag = \"Ab\".cD", "QUERY_TAG", "\"Ab\".cD"),
            ("query_tag = ?", "QUERY_TAG", "?"),
            ("query_tag = ''", "QUERY_TAG", ""),
            ("timezone = utc", "TIMEZONE", "UTC"),
            ("autocommit = fAlSe", "AUTOCOMMIT", "false"),
            ("lock_timeout = - 5", "LOCK_TIMEOUT", "-5"),
            (
                "statement_timeout_in_seconds = 0",
                "STATEMENT_TIMEOUT_IN_SECONDS",
                "0",
            ),
            // Two spellings are not a duplicate; the later value counts.
            ("Week_Start = 1 WEEK_START = 2", "WEEK_START", "2"),
        ] {
            run(&svc, &token, &format!("alter session set {value}"));
            assert_eq!(parameter(&svc, &token, key), set_to(want), "{value}");
        }
    }

    #[test]
    fn alter_session_reads_session_variables() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "set zone = 'Asia/Tokyo'",
            "set n = 3",
            "set b = false",
            "set s = '7'",
            "set d = 1.5",
            "set nn = null",
            "alter session set timezone = $zone week_start = $N autocommit = $b",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(parameter(&svc, &token, "TIMEZONE"), set_to("Asia/Tokyo"));
        assert_eq!(parameter(&svc, &token, "WEEK_START"), set_to("3"));
        assert_eq!(parameter(&svc, &token, "AUTOCOMMIT"), set_to("false"));
        let invalid = |v: &str, key: &str| {
            (
                "001008".to_string(),
                "22023".to_string(),
                format!("SQL compilation error:\ninvalid value [{v}] for parameter '{key}'"),
            )
        };
        for (value, v, key) in [
            ("week_start = $s", "7", "WEEK_START"),
            ("week_start = $d", "1.5", "WEEK_START"),
            ("query_tag = $n", "3", "QUERY_TAG"),
            ("query_tag = $b", "FALSE", "QUERY_TAG"),
        ] {
            let sql = format!("alter session set {value}");
            assert_eq!(failure(&svc, &token, &sql), invalid(v, key), "{sql}");
        }
        assert_eq!(
            failure(&svc, &token, "alter session set Query_Tag = $nn"),
            (
                "001110".into(),
                "42601".into(),
                "SQL compilation error:\nUnsupported type NULL for parameter Query_Tag specified with session variable".into()
            )
        );
        assert_eq!(
            failure(&svc, &token, "alter session set query_tag = $gone, nope = 1"),
            (
                "002211".into(),
                "02000".into(),
                "SQL compilation error: error line -1 at position -1\nSession variable '$GONE' does not exist".into()
            )
        );
        // The name is checked before the variable is read.
        assert_eq!(
            failure(&svc, &token, "alter session set nope = $gone").0,
            "001006"
        );
    }

    /// `TIMESTAMP` is always `TIMESTAMP_NTZ` here, so another mapping is
    /// refused rather than accepted without an effect (#814).
    #[test]
    fn another_timestamp_type_mapping_is_refused() {
        let svc = service();
        let token = login(&svc).session_token;
        let code = |change: &str| {
            let sql = format!("alter session {change}");
            svc.execute(&token, &sql)
                .map_or_else(|e| e.error.code.clone(), |_| "ok".into())
        };
        for (change, expected) in [
            ("set timestamp_type_mapping = 'TIMESTAMP_NTZ'", "ok"),
            ("set timestamp_type_mapping = timestamp_ntz", "ok"),
            ("unset timestamp_type_mapping", "ok"),
            (
                "set timestamp_type_mapping = 'TIMESTAMP_LTZ'",
                "SNOWMOCK-0001",
            ),
            (
                "set timestamp_type_mapping = 'timestamp_tz'",
                "SNOWMOCK-0001",
            ),
            ("set timestamp_type_mapping = 'DATE'", "001008"),
        ] {
            assert_eq!(code(change), expected, "{change}");
        }
        let at_login = |value: &str| {
            let credentials = Credentials {
                account: Some("acme".into()),
                user: Some("tester".into()),
            };
            let requested = RequestedContext {
                parameters: vec![("TIMESTAMP_TYPE_MAPPING".into(), value.into())],
                ..RequestedContext::default()
            };
            svc.login(&credentials, &requested)
                .map_or_else(|e| e.code.clone(), |_| "ok".into())
        };
        assert_eq!(at_login("TIMESTAMP_NTZ"), "ok");
        assert_eq!(at_login("TIMESTAMP_LTZ"), "SNOWMOCK-0001");
    }

    /// The parameters of a request count for its statement alone (#875).
    #[test]
    fn a_request_has_parameters_of_its_own() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "alter session set timezone = 'UTC'");
        let with = |sql: &str, sent: &[(&str, &str)]| {
            let sent: Vec<_> = sent
                .iter()
                .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
                .collect();
            svc.execute_request(&token, sql, &BTreeMap::new(), None, false, &sent)
                .map_or_else(
                    |e| e.error.code.clone(),
                    |out| format!("{:?}", out.rows[0][0]),
                )
        };
        let plain = |sql: &str| with(sql, &[]);
        let hour = "select '2024-01-01 12:00:00 +0000'::timestamp_tz::timestamp_ltz::varchar";
        let utc = plain(hour);
        let tokyo = [("timezone", "Asia/Tokyo"), ("NEW_SQL_FORMAT", "false")];
        let there = with(hour, &tokyo);
        assert!(there.contains("21:00:00.000 +0900"), "{there} {utc}");
        assert_eq!(plain(hour), utc);
        let date = [("DATE_OUTPUT_FORMAT", "DD.MM.YYYY")];
        assert_eq!(
            with("select '2024-01-02'::date::varchar", &date),
            r#"Text("02.01.2024")"#
        );
        for (name, value, code) in [
            ("TIMEZONE", "Nowhere", "001008"),
            ("WEEK_START", "x", "001008"),
            ("TIMESTAMP_TYPE_MAPPING", "TIMESTAMP_LTZ", "SNOWMOCK-0001"),
            ("AUTOCOMMIT", "false", "SNOWMOCK-0001"),
        ] {
            assert_eq!(with(hour, &[(name, value)]), code, "{name}");
        }
        assert!(!with(hour, &[("AUTOCOMMIT", "true")]).starts_with("SNOWMOCK"));
        // Two spellings of one name leave nothing behind.
        let both = [("TIMEZONE", "Asia/Tokyo"), ("timezone", "Europe/Paris")];
        with(hour, &both);
        assert_eq!(plain(hour), utc);
        // What the statement itself sets stays.
        with(
            "alter session set timezone = 'Asia/Tokyo'",
            &[("TIMEZONE", "UTC")],
        );
        assert!(plain(hour).contains("+0900"));
        with("alter session set query_tag = 'a'", &[("TIMEZONE", "UTC")]);
        assert!(plain(hour).contains("+0900"));
    }

    #[test]
    fn a_failed_alter_session_changes_nothing() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "alter session set query_tag = 'kept'");
        let value = |v: &str, key: &str| {
            (
                "001008",
                format!("SQL compilation error:\ninvalid value [{v}] for parameter '{key}'"),
            )
        };
        let unknown = |name: &str| {
            (
                "001006",
                format!("SQL compilation error:\ninvalid parameter '{name}'"),
            )
        };
        let session = (
            "001009",
            "SQL compilation error:\ncannot set parameter 'NETWORK_POLICY' at 'SESSION'"
                .to_string(),
        );
        let duplicate = |name: &str| {
            (
                "001424",
                format!("SQL compilation error:\nduplicate property '{name}';"),
            )
        };
        let timeout = (
            "001817",
            "SQL compilation error: \nparameter value out of range: 604,801. Must be between 0 and 604,800.".to_string(),
        );
        for (change, (code, message)) in [
            ("set week_start = 8", value("8", "WEEK_START")),
            ("set week_start = 1000", value("1,000", "WEEK_START")),
            ("set week_start = -1", value("-1", "WEEK_START")),
            ("set week_start = '3'", value("'3'", "WEEK_START")),
            ("set week_start = \"3\"", value("\"3\"", "WEEK_START")),
            ("set week_start = Abc", value("Abc", "WEEK_START")),
            ("set week_start = 2.0", value("2.0", "WEEK_START")),
            ("set week_start = 'it''s'", value("'it''s'", "WEEK_START")),
            ("set autocommit = 'it\\'s'", value("'it\\'s'", "AUTOCOMMIT")),
            ("set autocommit = $$it's$$", value("$$it's$$", "AUTOCOMMIT")),
            (
                "set week_start = \"a\"\"b\"",
                value("\"a\"\"b\"", "WEEK_START"),
            ),
            ("set timezone = 'it''s'", value("it's", "TIMEZONE")),
            ("set week_start = 1e0", value("1e0", "WEEK_START")),
            ("set week_start = true", value("true", "WEEK_START")),
            ("set week_start = ?", value("?", "WEEK_START")),
            ("set autocommit = 1", value("1", "AUTOCOMMIT")),
            ("set autocommit = 'false'", value("'false'", "AUTOCOMMIT")),
            ("set query_tag = 007", value("007", "QUERY_TAG")),
            ("set query_tag = TRUE", value("TRUE", "QUERY_TAG")),
            ("set timezone = 'utc'", value("utc", "TIMEZONE")),
            ("set statement_timeout_in_seconds = 604801", timeout),
            ("set nope = 1", unknown("nope")),
            ("set \"QUERY_TAG\" = 'q'", unknown("\"QUERY_TAG\"")),
            (
                "set max_concurrency_level = 4",
                unknown("MAX_CONCURRENCY_LEVEL"),
            ),
            (
                "set prevent_unload_to_internal_stages = true",
                unknown("PREVENT_UNLOAD_TO_INTERNAL_STAGES"),
            ),
            ("set network_policy = 'x'", session.clone()),
            ("set network_policy = null", session.clone()),
            ("set network_policy = 1", value("1", "NETWORK_POLICY")),
            ("unset network_policy", session.clone()),
            ("unset query_tag, nope", unknown("nope")),
            ("unset query_tag, query_tag", duplicate("query_tag")),
            // Several failures: duplicates, then names, then types, then
            // scope, then the parameters' own rules by name.
            (
                "set query_tag = 'a' query_tag = 'b' nope = 1",
                duplicate("query_tag"),
            ),
            ("set week_start = 'a' nope = 1", unknown("nope")),
            (
                "set network_policy = 'x', week_start = 'abc'",
                value("'abc'", "WEEK_START"),
            ),
            ("set week_start = 8, network_policy = 'x'", session.clone()),
            ("set week_start = 8, timezone = 'x'", value("x", "TIMEZONE")),
            (
                "set query_tag = 'new', week_start = 8",
                value("8", "WEEK_START"),
            ),
        ] {
            let sql = format!("alter session {change}");
            let got = failure(&svc, &token, &sql);
            assert_eq!((got.0.as_str(), got.2), (code, message), "{sql}");
            assert_eq!(
                parameter(&svc, &token, "QUERY_TAG"),
                set_to("kept"),
                "{sql}"
            );
        }
    }

    #[test]
    fn alter_session_syntax_errors_point_where_snowflake_does() {
        let svc = service();
        let token = login(&svc).session_token;
        for (sql, position, found) in [
            ("alter session", 13, "<EOF>"),
            ("alter session foo", 14, "foo"),
            ("alter session if exists set query_tag='x'", 14, "if"),
            ("alter session set", 17, "<EOF>"),
            ("alter session set query_tag", 27, "<EOF>"),
            ("alter session set query_tag =", 29, "<EOF>"),
            ("alter session set query_tag 'x'", 28, "'x'"),
            ("alter session set query_tag = 'x' junk", 38, "<EOF>"),
            ("alter session set query_tag = a b", 33, "<EOF>"),
            ("alter session set (query_tag = 'x')", 18, "("),
            ("alter session set = 1", 18, "="),
            ("alter session set 'query_tag' = 'x'", 18, "'query_tag'"),
            ("alter session set s.timezone = 'UTC'", 19, "."),
            ("alter session set query_tag = 'd',", 34, "<EOF>"),
            ("alter session set , query_tag = 'd'", 18, ","),
            ("alter session set query_tag = 'd',, week_start=1", 34, ","),
            ("alter session set week_start = +3", 31, "+"),
            ("alter session set week_start = 1 + 2", 33, "+"),
            ("alter session set week_start = - -3", 33, "-"),
            ("alter session set autocommit = on", 31, "on"),
            ("alter session set query_tag = select", 30, "select"),
            ("alter session set query_tag = current_user()", 42, "("),
            ("alter session unset", 19, "<EOF>"),
            ("alter session unset query_tag = 1", 30, "="),
            ("alter session unset (query_tag)", 20, "("),
            ("alter session unset query_tag,", 30, "<EOF>"),
            ("alter session unset query_tag week_start", 40, "<EOF>"),
            // An `L` suffix is read as the next parameter's name.
            ("alter session set lock_timeout = 3L", 35, "<EOF>"),
            ("alter session set lock_timeout = -3L", 36, "<EOF>"),
            ("alter session set lock_timeout = -3 L", 37, "<EOF>"),
            (
                "alter session set lock_timeout = 3L, week_start = 1",
                35,
                ",",
            ),
        ] {
            let message = format!(
                "SQL compilation error:\nsyntax error line 1 at position {position} unexpected '{found}'."
            );
            assert_eq!(
                failure(&svc, &token, sql),
                ("001003".into(), "42000".into(), message),
                "{sql}"
            );
        }
    }

    #[test]
    fn describing_alter_session_is_refused_and_changes_nothing() {
        let svc = service();
        let token = login(&svc).session_token;
        let describe = |sql: &str| {
            let e = svc
                .describe(&token, sql, &BTreeMap::new())
                .unwrap_err()
                .error;
            (e.code.clone(), e.message)
        };
        for sql in [
            "alter session set week_start = 9",
            "alter session unset week_start",
        ] {
            assert_eq!(
                describe(sql),
                (
                    "000007".into(),
                    "Statement provided can not be prepared.".into()
                )
            );
        }
        assert_eq!(describe("alter session set nope = 1").0, "001006");
        assert_eq!(parameter(&svc, &token, "WEEK_START").1, "");
    }

    #[test]
    fn alter_session_changes_what_later_statements_compute() {
        // 2024-05-19 20:00 UTC: Sunday in Los Angeles, Monday in Tokyo.
        let clock = VirtualClock::starting_at(Timestamp::from_micros(1_716_148_800_000_000));
        let svc = Service::new(Arc::new(clock));
        let token = login(&svc).session_token;
        let now = || {
            let out = run(
                &svc,
                &token,
                "select current_date()::varchar as \"d\", \
                 trunc(current_date(), 'week')::varchar as \"w\", \
                 current_time()::varchar as \"t\"",
            );
            ["d", "w", "t"].map(|column| texts(&out, column).remove(0))
        };
        assert_eq!(now(), ["2024-05-19", "2024-05-13", "13:00:00"]);
        run(&svc, &token, "alter session set week_start = 7");
        assert_eq!(now(), ["2024-05-19", "2024-05-19", "13:00:00"]);
        run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
        assert_eq!(now(), ["2024-05-20", "2024-05-19", "05:00:00"]);
        run(&svc, &token, "alter session unset week_start");
        assert_eq!(now(), ["2024-05-20", "2024-05-20", "05:00:00"]);
        run(&svc, &token, "alter session unset timezone");
        assert_eq!(now(), ["2024-05-19", "2024-05-13", "13:00:00"]);
    }

    #[test]
    fn current_time_is_in_the_session_time_zone() {
        // 2024-03-01 12:34:56.789012 UTC.
        let start = Timestamp::from_micros(1_709_296_496_789_012);
        let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
        let token_in = |zone: Option<&str>| {
            svc.login(
                &Credentials {
                    account: None,
                    user: Some("alice".into()),
                },
                &RequestedContext {
                    parameters: zone
                        .map(|z| ("TIMEZONE".to_string(), z.to_string()))
                        .into_iter()
                        .collect(),
                    ..RequestedContext::default()
                },
            )
            .unwrap()
            .session_token
        };
        let time =
            |h: i64, m: i64| Value::Time(((h * 60 + m) * 60 + 56) * 1_000_000_000 + 789_012_000);
        // The default zone is America/Los_Angeles (UTC-8 on this day).
        for (zone, expected) in [
            (None, time(4, 34)),
            (Some("Asia/Tokyo"), time(21, 34)),
            (Some("Asia/Kathmandu"), time(18, 19)),
        ] {
            let token = token_in(zone);
            let out = run(
                &svc,
                &token,
                "select current_time(), localtime, current_time(3)",
            );
            assert_eq!(out.rows, [vec![expected.clone(); 3]], "{zone:?}");
            let types: Vec<_> = out.columns.iter().map(|c| c.ty).collect();
            assert_eq!(
                types,
                [9, 9, 3].map(|scale| SfType::Time { scale }),
                "{zone:?}"
            );
        }
    }

    /// Recorded on Snowflake in #191: a UNION takes the largest scale and
    /// the longest length of its branches, in either order.
    #[test]
    fn unions_take_the_widest_branch() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (c boolean, s varchar(20) not null, u varchar(5), b binary(4), \
             b8 binary(8), t2 time(2), t5 time(5) not null, l3 timestamp_ltz(3), l6 timestamp_ltz(6))",
        );
        let ty = |sql: &str| {
            let out = run(&svc, &token, sql);
            let [c] = out.columns.as_slice() else {
                panic!("{sql}: {:?}", out.columns)
            };
            (c.ty, c.nullable)
        };
        let time = |scale| SfType::Time { scale };
        let ltz = |scale| SfType::TimestampLtz { scale };
        let varchar = |length| SfType::Varchar { length };
        let binary = |length| SfType::Binary { length };
        for (sql, expected) in [
            (
                "select t5 from t union all select t2 from t",
                (time(5), true),
            ),
            (
                "select t2 from t union all select t5 from t",
                (time(5), true),
            ),
            ("select t2 from t union select t5 from t", (time(5), true)),
            (
                "select current_time(5) union all select current_time(2)",
                (time(5), false),
            ),
            (
                "select current_time(2) union all select current_time(5)",
                (time(5), false),
            ),
            (
                "select t2 from t union all select current_time(0)",
                (time(2), true),
            ),
            (
                "select l3 from t union all select l6 from t",
                (ltz(6), true),
            ),
            (
                "select l6 from t union all select l3 from t",
                (ltz(6), true),
            ),
            (
                "select current_timestamp(3) union all select current_timestamp(6)",
                (ltz(6), false),
            ),
            (
                "select s from t union all select u from t",
                (varchar(20), true),
            ),
            (
                "select u from t union all select s from t",
                (varchar(20), true),
            ),
            (
                "select b from t union all select b8 from t",
                (binary(8), true),
            ),
            (
                "select b8 from t union all select b from t",
                (binary(8), true),
            ),
            // Literals and casts take the longest too (recorded in #109).
            (
                "select 'abcdef' union all select 'abc'",
                (varchar(6), false),
            ),
            (
                "select 'abc' union all select 'abcdef'",
                (varchar(6), false),
            ),
            (
                "select 'a'::varchar(10) union all select 'a'::varchar(3)",
                (varchar(10), false),
            ),
            ("select s from t union all select 'x'", (varchar(20), false)),
            // Through a subquery, and with a third branch.
            (
                "select x from (select t2 x from t union all select t5 from t) union all select current_time(0)",
                (time(5), true),
            ),
        ] {
            assert_eq!(ty(sql), expected, "{sql}");
        }
    }

    /// A session over the table the set operation tests read, and a function
    /// giving a query's one column as its type and nullability.
    fn set_operation_session() -> (Service, String) {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (n38 number(38,0), n10_2 number(10,2), n5_0 number(5,0), \
             nn number(5,0) not null, s varchar(5) not null)",
        );
        (svc, token)
    }

    /// The type and nullability of the one column `sql` returns.
    fn one_column(svc: &Service, token: &str, sql: &str) -> (String, bool) {
        let out = run(svc, token, sql);
        let [c] = out.columns.as_slice() else {
            panic!("{sql}: {:?}", out.columns)
        };
        (c.ty.to_string(), c.nullable)
    }

    /// Recorded on Snowflake in #165: a set operation's number column holds
    /// every branch's type (the most digits before the point and the largest
    /// scale, 38 digits at most, the scale kept), and is as long as the
    /// longest branch. `INTERSECT` and `EXCEPT` type their columns the same
    /// way; they are nullable when the left branch is.
    #[test]
    fn set_operations_type_numbers_as_snowflake_does() {
        let (svc, token) = set_operation_session();
        for (sql, expected) in [
            ("select 1 union all select 1.5", ("NUMBER(2,1)", false)),
            ("select 1.5 union all select 1", ("NUMBER(2,1)", false)),
            ("select 1 x union all select 100000", ("NUMBER(6,0)", false)),
            (
                "select 100000 union all select 1.25",
                ("NUMBER(8,2)", false),
            ),
            ("select 1 union select 1.5", ("NUMBER(2,1)", false)),
            ("select 1 intersect select 1.5", ("NUMBER(2,1)", false)),
            ("select 1.5 intersect select 1", ("NUMBER(2,1)", false)),
            ("select 1 except select 1.5", ("NUMBER(2,1)", false)),
            ("select 100000 intersect select 1", ("NUMBER(6,0)", false)),
            ("select 1 intersect select 100000", ("NUMBER(6,0)", false)),
            ("select 100000 except select 1", ("NUMBER(6,0)", false)),
            (
                "select 1 union all select 1.5 union all select 123.456",
                ("NUMBER(6,3)", false),
            ),
            (
                "select 1 from t union all select 1.5 from t",
                ("NUMBER(2,1)", false),
            ),
            ("select 1 union all select null", ("NUMBER(1,0)", true)),
            ("select null union all select 1", ("NUMBER(1,0)", true)),
            ("select 1 union all select 1::float", ("FLOAT", false)),
            (
                "select 1.5::number(5,2) union all select 100",
                ("NUMBER(5,2)", false),
            ),
            (
                "select 1::number(38,0) union all select 1.5::number(38,10)",
                ("NUMBER(38,10)", false),
            ),
            (
                "select n38 from t union all select 1",
                ("NUMBER(38,0)", true),
            ),
            (
                "select n38 from t union all select 1.5",
                ("NUMBER(38,1)", true),
            ),
            (
                "select n10_2 from t union all select n5_0 from t",
                ("NUMBER(10,2)", true),
            ),
            (
                "select n5_0 from t union all select 1.5",
                ("NUMBER(6,1)", true),
            ),
            (
                "select n10_2 from t intersect select n5_0 from t",
                ("NUMBER(10,2)", true),
            ),
            (
                "select n5_0 from t intersect select n10_2 from t",
                ("NUMBER(10,2)", true),
            ),
            (
                "select n10_2 from t except select n5_0 from t",
                ("NUMBER(10,2)", true),
            ),
            // Through a subquery, and under ORDER BY and LIMIT.
            (
                "select * from (select 1.5 a union all select 2) union all select 100000",
                ("NUMBER(7,1)", false),
            ),
            (
                "(select 1 a order by 1 limit 1) union all select 1.5",
                ("NUMBER(2,1)", false),
            ),
            (
                "select 1 x union all select 2 intersect select 3",
                ("NUMBER(1,0)", false),
            ),
        ] {
            assert_eq!(
                one_column(&svc, &token, sql),
                (expected.0.to_string(), expected.1),
                "{sql}"
            );
        }
    }

    /// Recorded on Snowflake in #165: a set operation's column is nullable
    /// when a branch's is; `INTERSECT` and `EXCEPT` follow the left branch.
    /// A string column is as long as the longest branch.
    #[test]
    fn set_operations_type_nullability_and_strings_as_snowflake_does() {
        let (svc, token) = set_operation_session();
        for (sql, expected) in [
            (
                "select nn from t union all select nn from t",
                ("NUMBER(5,0)", false),
            ),
            (
                "select nn from t union all select n5_0 from t",
                ("NUMBER(5,0)", true),
            ),
            (
                "select n5_0 from t union all select nn from t",
                ("NUMBER(5,0)", true),
            ),
            (
                "select nn from t union all select 1",
                ("NUMBER(5,0)", false),
            ),
            (
                "select nn from t union select n5_0 from t",
                ("NUMBER(5,0)", true),
            ),
            (
                "select nn from t intersect select n5_0 from t",
                ("NUMBER(5,0)", false),
            ),
            (
                "select n5_0 from t intersect select nn from t",
                ("NUMBER(5,0)", true),
            ),
            (
                "select nn from t except select n5_0 from t",
                ("NUMBER(5,0)", false),
            ),
            (
                "select n5_0 from t except select nn from t",
                ("NUMBER(5,0)", true),
            ),
            // Strings are as long as the longest branch.
            (
                "select 'abc' x from t union all select 'de' from t",
                ("VARCHAR(3)", false),
            ),
            ("select 'abc' intersect select 'de'", ("VARCHAR(3)", false)),
            ("select 'abc' except select 'de'", ("VARCHAR(3)", false)),
            ("select 'abc' union all select null", ("VARCHAR(3)", true)),
            (
                "select s from t union all select 'abcdefgh'",
                ("VARCHAR(8)", false),
            ),
        ] {
            assert_eq!(
                one_column(&svc, &token, sql),
                (expected.0.to_string(), expected.1),
                "{sql}"
            );
        }
    }

    /// Recorded on Snowflake in #165: a recursive CTE's column is as long as
    /// its anchor and its recursive step, `VARCHAR(134217728)` when the step
    /// makes a string longer than the anchor's, and nullable only when a
    /// term's column may be NULL.
    #[test]
    fn recursive_ctes_have_snowflakes_lengths_and_nullability() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (n5_0 number(5,0), nn number(5,0) not null, s varchar(5) not null, u varchar(7))",
        );
        let tys = |sql: &str| {
            let out = run(&svc, &token, sql);
            out.columns
                .iter()
                .map(|c| (c.ty.to_string(), c.nullable))
                .collect::<Vec<_>>()
        };
        let cte = |anchor: &str, step: &str| {
            format!(
                "with recursive r as (select {anchor} union all select {step} from r where n < 3) select * from r"
            )
        };
        let t = |ty: &str, nullable| (ty.to_string(), nullable);
        for (sql, expected) in [
            (cte("1 n", "n + 1"), vec![t("NUMBER(38,0)", false)]),
            (
                cte("1 n, 'a' s", "n + 1, s || 'b'"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(134217728)", false)],
            ),
            (
                cte("1 n, 'a' s", "n + 1, s"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(1)", false)],
            ),
            (
                cte("1 n, 'abc' s", "n + 1, 'zzzzzzzz'"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(8)", false)],
            ),
            (
                cte("1 n, 'abc' s", "n + 1, case when n > 1 then s end"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(134217728)", true)],
            ),
            (
                cte("1 n, 'abc' s", "n + 1, s || s"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(134217728)", false)],
            ),
            (
                cte("nn n, s from t", "n + 1, s"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(5)", false)],
            ),
            (
                cte("n5_0 n, u from t", "n + 1, u"),
                vec![t("NUMBER(38,0)", true), t("VARCHAR(7)", true)],
            ),
            (
                cte("1 n, null x", "n + 1, x"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(0)", true)],
            ),
            (
                cte("1 n, 'a' s", "n + 1, null"),
                vec![t("NUMBER(38,0)", false), t("VARCHAR(1)", true)],
            ),
            (
                cte("1 n, true b", "n + 1, b"),
                vec![t("NUMBER(38,0)", false), t("BOOLEAN", true)],
            ),
        ] {
            assert_eq!(tys(&sql), expected, "{sql}");
        }
    }

    /// A table with a column of each sized type, for the length and scale
    /// tests (the table recorded on Snowflake in #177 and #191), filled with
    /// values as long and as precise as each column allows.
    fn sized_table() -> (Service, String) {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (c boolean, s varchar(20) not null, u varchar(5), b binary(4), \
             b8 binary(8), t2 time(2), t5 time(5) not null, l3 timestamp_ltz(3), l6 timestamp_ltz(6))",
        );
        run(
            &svc,
            &token,
            "insert into t values \
             (true, 'abcdefghijklmnopqrst', 'vwxyz', x'01020304', x'0102030405060708', \
              '01:02:03.45', '04:05:06.78901', '2024-01-02 03:04:05.678', '2024-01-02 03:04:05.678901'), \
             (false, 'ABCDEFGHIJKLMNOPQRST', null, null, x'0807060504030201', \
              null, '07:08:09.12345', null, '2024-05-06 07:08:09.123456'), \
             (null, 'short', 'v', x'01', x'01', '10:11:12', '13:14:15', null, null)",
        );
        (svc, token)
    }

    /// Recorded on Snowflake in #177: a conditional is as long, or as precise,
    /// as its widest branch. A NULL branch beside a string makes it
    /// `VARCHAR(134217728)`; beside a time or binary value it doesn't count.
    #[test]
    fn conditionals_take_the_widest_branch() {
        let (svc, token) = sized_table();
        let time = |scale| SfType::Time { scale };
        let ltz = |scale| SfType::TimestampLtz { scale };
        let varchar = |length| SfType::Varchar { length };
        let binary = |length| SfType::Binary { length };
        let any_null = varchar(134_217_728);
        for (expr, expected) in [
            ("iff(c, s, 'x')", varchar(20)),
            ("iff(c, u, s)", varchar(20)),
            ("iff(c, s, null)", any_null),
            ("iff(c, b, b8)", binary(8)),
            ("iff(c, t2, t5)", time(5)),
            ("iff(c, t2, null)", time(2)),
            ("iff(c, t2::time(3), null)", time(3)),
            ("iff(c, t2, '01:02:03'::time)", time(9)),
            ("iff(c, l3, l6)", ltz(6)),
            ("iff(c, null, null)", varchar(0)),
            ("iff(c, coalesce(u, s), 'x')", varchar(20)),
            ("case when c then s else u end", varchar(20)),
            ("case when c then u end", any_null),
            (
                "case when c then s when not c then u else 'abc' end",
                varchar(20),
            ),
            ("case when c then 'a' else 'abc' end", varchar(3)),
            ("case when c then 'abc' end", any_null),
            ("case when c then null else 'abc' end", any_null),
            ("case when c then u when c is null then s end", any_null),
            ("case c when true then u else s end", varchar(20)),
            ("case when c then t2 else t5 end", time(5)),
            ("case when c then l3 else null end", ltz(3)),
            ("case when c then null end", varchar(0)),
            ("coalesce(s, u)", varchar(20)),
            ("coalesce(u, s)", varchar(20)),
            ("coalesce(u, 'abcdefghijklmnopqrstuvwxyz0123')", varchar(30)),
            ("coalesce(u, s, 'x')", varchar(20)),
            ("coalesce(u, null)", any_null),
            ("coalesce(null, u)", any_null),
            ("coalesce(u, 1::varchar)", any_null),
            ("coalesce(null, null)", varchar(0)),
            ("coalesce(b, b8)", binary(8)),
            ("coalesce(b, x'01')", binary(4)),
            ("coalesce(t2, t5)", time(5)),
            ("nvl(u, s)", varchar(20)),
            ("nvl(u, null)", any_null),
            ("ifnull(u, s)", varchar(20)),
            ("ifnull(null, u)", any_null),
            ("nvl(t2, t5)", time(5)),
            ("nvl(l3, l6)", ltz(6)),
            ("nvl2(c, s, u)", varchar(20)),
            ("nvl2(c, u, null)", any_null),
            ("nvl2(c, null, null)", varchar(0)),
            ("nvl2(c, t2, t5)", time(5)),
            ("nvl2(c, l3, null)", ltz(3)),
            ("lag(u, 1, 'abcdefghij') over (order by s)", varchar(10)),
            ("lag(u) over (order by s)", varchar(5)),
            (
                "lead(u, 1, 'abcdefghijklmnopqrstuvwxyz') over (order by s)",
                varchar(26),
            ),
            // Recorded on Snowflake in #194: any expression is a default.
            ("lead(u, 1, s) over (order by s)", varchar(20)),
            ("lag(t2, 1, t5) over (order by s)", time(5)),
            ("lag(b, 1, b8) over (order by s)", binary(8)),
        ] {
            let sql = format!("select {expr} from t");
            let out = run(&svc, &token, &sql);
            assert_eq!(out.columns[0].ty, expected, "{sql}");
        }
    }

    /// Recorded on Snowflake (#192): a string function's length comes from its
    /// arguments. A NULL or a non-string argument counts as
    /// `VARCHAR(134217728)`, and no result is longer than that.
    #[test]
    fn string_functions_have_lengths() {
        let (svc, token) = sized_table();
        let varchar = |length| SfType::Varchar { length };
        let any = varchar(134_217_728);
        for (expr, expected) in [
            ("upper(u)", varchar(15)),
            ("upper(s)", varchar(60)),
            ("lower(s)", varchar(20)),
            ("upper('abc')", varchar(9)),
            ("upper('')", varchar(3)),
            ("lower('ABC')", varchar(3)),
            ("lower('ab'::varchar(3))", varchar(3)),
            ("upper(repeat(u, 3))", any),
            ("upper(null)", any),
            ("lower(null)", any),
            ("upper(coalesce(u, s))", varchar(60)),
            ("coalesce(u, s) || 'x'", varchar(21)),
            ("u || s", varchar(25)),
            ("u || 'x'", varchar(6)),
            ("s || u || 'zz'", varchar(27)),
            ("concat(u, s)", varchar(25)),
            ("concat(u, s, 'abc')", varchar(28)),
            ("concat(u)", varchar(5)),
            ("concat(u, null)", any),
            ("u || null", any),
            ("concat(u, 1)", any),
            ("repeat(u, 3) || s", any),
            ("substr(s, 2)", varchar(20)),
            ("substr(s, 2, 3)", varchar(20)),
            ("substr(s, -3)", varchar(20)),
            ("substr('abcdef', 2, 3)", varchar(6)),
            ("substr(null, 1, 2)", any),
            ("left(s, 3)", varchar(20)),
            ("left('abc', 1)", varchar(3)),
            ("right(s, 30)", varchar(20)),
            ("left(null, 2)", any),
            ("lpad(u, 10)", any),
            ("lpad(u, 3, 'ab')", any),
            ("rpad(u, 10, 'abc')", any),
            ("rpad(s, 3)", any),
            ("replace(s, 'a', 'bcd')", any),
            ("replace(u, 'ab', 'xyzxyz')", any),
            ("repeat(u, 3)", any),
            ("repeat('ab', 4)", any),
            ("trim(s)", varchar(20)),
            ("trim(u, 'a')", varchar(5)),
            ("ltrim(s)", varchar(20)),
            ("ltrim(s, 'ab')", varchar(20)),
            ("rtrim(s)", varchar(20)),
            ("trim('  a  ')", varchar(5)),
            ("trim(null)", any),
            ("greatest(u, s)", varchar(20)),
            ("least(u, s)", varchar(20)),
            ("greatest(u, 'abc')", varchar(5)),
            ("least(s, 'xyzxyzxyzxyzxyzxyzxyzxyz')", varchar(24)),
            ("greatest('a', 'bcd')", varchar(3)),
            ("greatest(u, null)", any),
            ("least(null, null)", varchar(0)),
            ("nullif(u, s)", varchar(20)),
            ("nullif(s, u)", varchar(20)),
            ("nullif(u, 'q')", varchar(5)),
            ("nullif(u, u)", varchar(5)),
            ("nullif(u, null)", any),
            ("nullif(null, u)", varchar(0)),
            ("initcap(u)", varchar(15)),
            ("initcap(s)", varchar(60)),
            ("initcap('abc')", varchar(9)),
            ("reverse(u)", varchar(5)),
            ("reverse(s)", varchar(20)),
            ("reverse('abc')", varchar(3)),
            ("split_part(u, ',', 1)", varchar(5)),
            ("split_part(s, ',', 2)", varchar(20)),
            ("regexp_replace(u, 'a', 'bb')", any),
            ("regexp_replace(s, 'a', 'b', 1, 0, 'i')", any),
            ("translate(u, 'a', 'b')", any),
            ("upper(reverse(u))", varchar(15)),
        ] {
            let sql = format!("select {expr} from t");
            let out = run(&svc, &token, &sql);
            assert_eq!(out.columns[0].ty, expected, "{sql}");
        }
    }

    /// The length survives the shapes a function call can sit in: a group
    /// key, an unselected sort key, a subquery, a CTE and an aggregate's
    /// argument (which keeps the engine's type).
    #[test]
    fn string_function_lengths_survive_query_shapes() {
        let (svc, token) = sized_table();
        let varchar = |length| SfType::Varchar { length };
        for (sql, expected) in [
            ("select upper(u) from t group by upper(u)", varchar(15)),
            (
                "select upper(u) x from t group by 1 order by 1",
                varchar(15),
            ),
            ("select s || u from t group by s || u", varchar(25)),
            ("select lower(s) from t order by upper(s)", varchar(20)),
            ("select x from (select upper(u) x from t)", varchar(15)),
            (
                "with c as (select u || s x from t) select x || 'y' from c",
                varchar(26),
            ),
            ("select upper(x) from (select u || s x from t)", varchar(75)),
            ("select upper(u) from t union all select 'abc'", varchar(15)),
            ("select upper(u) from t where upper(u) = 'V'", varchar(15)),
            ("select max(upper(u)) from t", varchar(15)),
            ("select max(lower(u)) from t", varchar(16_777_216)),
            (
                "select upper(u) from t group by rollup(upper(u))",
                varchar(15),
            ),
        ] {
            let out = run(&svc, &token, sql);
            assert_eq!(out.columns[0].ty, expected, "{sql}");
        }
    }

    /// A default that is not a literal is used only where the offset falls
    /// outside the partition, never where the value at the offset is NULL.
    #[test]
    fn lag_and_lead_default_may_be_an_expression() {
        let (svc, token) = sized_table();
        // Ordered by `s`: ABCDEFGHIJKLMNOPQRST (u NULL), abcdefghijklmnopqrst
        // (u vwxyz), short (u v).
        for (expr, expected) in [
            ("lag(u, 1, s)", ["ABCDEFGHIJKLMNOPQRST", "Null", "vwxyz"]),
            ("lead(u, 1, s)", ["vwxyz", "v", "short"]),
            (
                "lag(u, 2, upper(s))",
                ["ABCDEFGHIJKLMNOPQRST", "ABCDEFGHIJKLMNOPQRST", "Null"],
            ),
        ] {
            let sql = format!("select {expr} over (order by s) x from t order by s");
            let out = run(&svc, &token, &sql);
            assert_eq!(texts(&out, "X"), expected, "{sql}");
        }
        // An explicit RESPECT NULLS is the default: the same rows as without it.
        let plain = run(
            &svc,
            &token,
            "select lag(u, 1, s) over (order by s) x from t order by s",
        );
        let respect = run(
            &svc,
            &token,
            "select lag(u, 1, s) respect nulls over (order by s) x from t order by s",
        );
        assert_eq!(texts(&respect, "X"), texts(&plain, "X"));
        // IGNORE NULLS skips the NULL, so the second row has no value to take.
        let out = run(
            &svc,
            &token,
            "select lag(u, 1, s) ignore nulls over (order by s) x from t order by s",
        );
        assert_eq!(
            texts(&out, "X"),
            ["ABCDEFGHIJKLMNOPQRST", "abcdefghijklmnopqrst", "vwxyz"]
        );
    }

    #[test]
    fn recursive_cte_columns_hold_what_a_step_grows_to() {
        // A recursive step may grow past the anchor's length (`v || 'b'` over a
        // `VARCHAR(5)` anchor), which makes the column as long as it can be.
        // A length the step doesn't change stays the engine's.
        let (svc, token) = sized_table();
        let longest = SfType::Varchar {
            length: 134_217_728,
        };
        for (sql, ty, values) in [
            (
                "with recursive r (n, v) as (select 1, u from t where u = 'vwxyz' \
                 union all select n + 1, v || 'b' from r where n < 3) select v from r order by n",
                longest,
                vec!["vwxyz", "vwxyzb", "vwxyzbb"],
            ),
            (
                "with recursive r (n, v) as (select 1, 'a' union all select n + 1, \
                 case when n < 3 then v || 'b' else v end from r where n < 5) select v from r order by n",
                SfType::TEXT,
                vec!["a", "ab", "abb", "abb", "abb"],
            ),
            (
                "with recursive r (n, v) as (select 1, 'a' union all select n + 1, \
                 coalesce(v, 'zz') from r where n < 3) select v from r order by n",
                SfType::TEXT,
                vec!["a", "a", "a"],
            ),
        ] {
            let out = run(&svc, &token, sql);
            assert_eq!(out.columns[0].ty, ty, "{sql}");
            let got: Vec<_> = out.rows.iter().map(|r| r[0].clone()).collect();
            let want: Vec<_> = values.into_iter().map(|v| Value::Text(v.into())).collect();
            assert_eq!(got, want, "{sql}");
        }
    }

    /// No value is longer, or more precise, than the type its column reports,
    /// whatever expression produced it. Lengths and scales ride in metadata
    /// that the engine copies through some expressions; one copied from the
    /// wrong argument would report a type narrower than the data.
    #[test]
    fn values_fit_the_reported_types() {
        let (svc, token) = sized_table();
        let exprs = [
            "s",
            "u",
            "b",
            "b8",
            "t2",
            "t5",
            "l3",
            "l6",
            "upper(u)",
            "lower(s)",
            "upper(s)",
            "u || s",
            "s || u || 'zz'",
            "substr(s, 2, 3)",
            "left(u, 3)",
            "right(s, 30)",
            "ltrim(s, 'a')",
            "upper(coalesce(u, s))",
            "concat(u, s)",
            "substr(s, 2)",
            "trim(u)",
            "replace(u, 'v', 'vvvvvvvv')",
            "lpad(u, 12, '*')",
            "repeat(u, 3)",
            "reverse(s)",
            "regexp_replace(u, 'v', 'vvvv')",
            "nullif(u, s)",
            "greatest(u, s)",
            "least(u, s)",
            "iff(c, u, s)",
            "iff(c, s, u)",
            "iff(c, u, 'abcdefghijklmnop')",
            "iff(c, b, b8)",
            "iff(c, t2, t5)",
            "iff(c, t5, t2)",
            "iff(c, l3, l6)",
            "case when c then u else s end",
            "case when c then u end",
            "case c when true then u else s end",
            "case when c then t2 else t5 end",
            "case when c then l3 else l6 end",
            "coalesce(u, s)",
            "coalesce(u, 'abcdefghijklmnop')",
            "coalesce(u, 12345678::varchar)",
            "coalesce(b, b8)",
            "coalesce(t2, t5)",
            "coalesce(l3, l6)",
            "coalesce(u, upper(s))",
            "nvl(u, s)",
            "ifnull(u, s)",
            "nvl2(c, u, s)",
            "nvl2(c, t2, t5)",
            "lag(u, 1, 'abcdefghijklmnop') over (order by s)",
            "lead(u, 2, 'abcdefghijklmnop') over (order by s)",
            "lag(b, 1, x'0102030405060708090a') over (order by s)",
            "first_value(s) over (order by s)",
            "max(u) over ()",
            "min(t5) over ()",
            "u::varchar",
            "u::varchar(30)",
            "t5::time",
            "t5::time(1)",
            "l6::time",
            "t2::varchar",
            "l3::varchar",
        ];
        let sqls = exprs.iter().map(|e| format!("select {e} from t")).chain([
            "select u from t union all select s from t".to_string(),
            "select t2 from t union all select t5 from t".to_string(),
            "select u from t intersect select s from t".to_string(),
            "select u from t except select s from t".to_string(),
            "select max(u), min(s), max(t2), min(t5), max(l3) from t".to_string(),
            "select x from (select coalesce(u, s) x from t) union all select 'y'".to_string(),
        ]);
        for sql in sqls {
            assert_values_fit(&sql, &run(&svc, &token, &sql));
        }
    }

    /// As [`values_fit_the_reported_types`], through recursive CTEs, whose
    /// steps may grow past the anchor's length or scale, and subqueries in
    /// expressions.
    #[test]
    fn values_fit_through_recursion_and_subqueries() {
        let (svc, token) = sized_table();
        for sql in [
            // A recursive step may grow past the anchor's length or scale.
            "with recursive r (n, v) as (select 1, u from t where u is not null \
             union all select n + 1, v || 'b' from r where n < 3) select v from r"
                .to_string(),
            "with recursive r (n, v) as (select 1, 'a' union all select n + 1, \
             case when n < 3 then v || 'b' else v end from r where n < 5) select v from r"
                .to_string(),
            "with recursive r (n, v) as (select 1, 'abc' union all select n + 1, \
             case when n < 3 then 'a' else v end from r where n < 3) select v from r"
                .to_string(),
            "with recursive r (n, v) as (select 1, 'a' union all select n + 1, \
             coalesce(v, 'zz') from r where n < 3) select v from r"
                .to_string(),
            "with recursive r (n, v) as (select 1, 'a' union all select n + 1, \
             nvl(v, 'zz') || 'x' from r where n < 3) select v from r"
                .to_string(),
            "with recursive r (n, v) as (select 1, u from t where u is not null \
             union all select n + 1, coalesce(v, 'abcdefgh') || 'x' from r where n < 3) select v from r"
                .to_string(),
            // The same inside subqueries in expressions.
            "select (select max(x) from (select t5 x from t union all select t2 from t) \
             where x < '05:00:00')"
                .to_string(),
            "select (select min(x) from (select lag(u, 1, 'abcdefghij') over (order by s) x from t))"
                .to_string(),
            "with recursive r (n, v) as (select 1, u from t where u = 'vwxyz' \
             union all select n + 1, v || 'b' from r where n < 3) \
             select s, (select max(v) from r) from t"
                .to_string(),
            "with recursive r (n, v) as (select 1, u from t where u = 'vwxyz' \
             union all select n + 1, v || 'b' from r where n < 3) \
             select v from r where v in (select v from r where n > 1)"
                .to_string(),
            "select s from t where s in (with recursive r (n, v) as (select 1, u from t \
             where u = 'vwxyz' union all select n + 1, v || 'b' from r where n < 3) select v from r)"
                .to_string(),
            "with recursive r (n, v) as (select 1, 'a' union all select n + 1, \
             case when n < 3 then v || 'b' else v end from r where n < 5) \
             select s from t where exists (select 1 from r where v = t.u)"
                .to_string(),
            "with recursive r (n, v) as (select 1, t2 from t where t2 is not null \
             union all select n + 1, case when n < 3 then '01:02:03.45678'::time(5) else v end from r where n < 3) \
             select v from r"
                .to_string(),
        ] {
            assert_values_fit(&sql, &run(&svc, &token, &sql));
        }
    }

    /// Asserts that no value of `out` is longer or more precise than its
    /// column's reported type.
    fn assert_values_fit(sql: &str, out: &QueryOutcome) {
        for (i, column) in out.columns.iter().enumerate() {
            for row in &out.rows {
                let fits = match (column.ty, &row[i]) {
                    (SfType::Varchar { length }, Value::Text(t)) => {
                        t.chars().count() <= length as usize
                    }
                    (SfType::Binary { length }, Value::Binary(b)) => b.len() <= length as usize,
                    (SfType::Time { scale }, Value::Time(n)) => {
                        n % 10_i64.pow(9 - u32::from(scale)) == 0
                    }
                    (SfType::TimestampLtz { scale }, Value::TimestampLtz(n)) => {
                        n % 10_i128.pow(9 - u32::from(scale)) == 0
                    }
                    _ => true,
                };
                assert!(fits, "{sql}: {:?} holds {:?}", column.ty, row[i]);
            }
        }
    }

    #[test]
    fn truncate_is_trunc() {
        let svc = service();
        let token = login(&svc).session_token;
        // Recorded on Snowflake in #185: the same values as TRUNC, each
        // column named as written, typed as Snowflake does (#197).
        let out = run(
            &svc,
            &token,
            "select truncate(1.567, 1), TRUNCATE(-1.567), trunc(1.567, 1), truncate(1567, -2), \
             truncate(1.567, 2.5), Truncate(1.567::number(10,3), 1)",
        );
        let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "TRUNCATE(1.567, 1)",
                "TRUNCATE(-1.567)",
                "TRUNC(1.567, 1)",
                "TRUNCATE(1567, -2)",
                "TRUNCATE(1.567, 2.5)",
                "TRUNCATE(1.567::NUMBER(10,3), 1)",
            ]
        );
        let n = |unscaled, scale| Value::Number { unscaled, scale };
        assert_eq!(
            out.rows,
            [vec![
                n(15, 1),
                n(-1, 0),
                n(15, 1),
                n(1500, 0),
                n(1567, 3),
                n(15, 1),
            ]]
        );
    }

    #[test]
    fn trunc_cuts_dates_and_timestamps_to_a_part() {
        let svc = service();
        let token = login(&svc).session_token;
        // Recorded on Snowflake in #198: a `DATE` stays a `DATE`, and a
        // timestamp keeps its kind, at scale 9.
        let out = run(
            &svc,
            &token,
            "select truncate(to_date('2024-05-17'), 'month'), trunc(to_date('2024-05-17'), 'WEEK'), \
             trunc('2024-05-17 13:14:15.123456'::timestamp_ntz, 'hour'), \
             trunc('2024-05-17 13:14:15.123456'::timestamp_ltz, 'millisecond'), \
             trunc('13:14:15.123456'::time, 'MINUTE')",
        );
        let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "TRUNCATE(TO_DATE('2024-05-17'), 'MONTH')",
                "TRUNC(TO_DATE('2024-05-17'), 'WEEK')",
                "TRUNC('2024-05-17 13:14:15.123456'::TIMESTAMP_NTZ, 'HOUR')",
                "TRUNC('2024-05-17 13:14:15.123456'::TIMESTAMP_LTZ, 'MILLISECOND')",
                "TRUNC('13:14:15.123456'::TIME, 'MINUTE')",
            ]
        );
        let types: Vec<_> = out.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types,
            [
                SfType::Date,
                SfType::Date,
                SfType::TimestampNtz { scale: 9 },
                SfType::TimestampLtz { scale: 9 },
                SfType::Time { scale: 9 },
            ]
        );
        // Days since the epoch: 2024-05-01 is 19844.
        assert_eq!(out.rows[0][0], Value::Date(19_844));
        assert_eq!(out.rows[0][1], Value::Date(19_856));
        let err = svc
            .execute(&token, "select trunc(to_date('2024-05-17'), 'bogus')")
            .unwrap_err();
        assert_eq!(err.error.code, "002151");
    }

    #[test]
    fn casts_to_time_take_the_targets_scale_and_truncate() {
        // 2024-03-01 12:34:56.789012 UTC: the current time has a fraction.
        let start = Timestamp::from_micros(1_709_296_496_789_012);
        let svc = Service::new(Arc::new(VirtualClock::starting_at(start)));
        let token = login(&svc).session_token;
        let nanos = |h: i64, m: i64, s: i64, n: i64| {
            Value::Time(((h * 60 + m) * 60 + s) * 1_000_000_000 + n)
        };
        // Recorded on Snowflake in #187.
        let out = run(
            &svc,
            &token,
            "select '12:34:56.987654321'::time(9)::time(3), '23:59:59.9999'::time(4)::time(0), \
             '12:34:56.987654321'::time, cast('12:34:56.987654321' as time(3)), \
             current_time(3)::time, current_time(9)::time(2), try_cast('01:02:03.456789' as time(3)), \
             current_time()",
        );
        let Value::Time(now) = out.rows[0][7] else {
            panic!("{:?}", out.rows)
        };
        assert_eq!(now % 1_000_000_000, 789_012_000);
        assert_eq!(
            out.rows,
            [vec![
                nanos(12, 34, 56, 987_000_000),
                nanos(23, 59, 59, 0),
                nanos(12, 34, 56, 987_654_321),
                nanos(12, 34, 56, 987_000_000),
                // The current time keeps every digit through `::time`.
                Value::Time(now),
                Value::Time(now / 10_000_000 * 10_000_000),
                nanos(1, 2, 3, 456_000_000),
                Value::Time(now),
            ]]
        );
        let types: Vec<_> = out.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        let t = |scale| SfType::Time { scale };
        assert_eq!(
            types,
            [
                (t(3), false),
                (t(0), false),
                (t(9), false),
                (t(3), false),
                (t(9), false),
                (t(2), false),
                (t(3), true),
                (t(9), false),
            ]
        );
        // Column values, nullable or not, row by row.
        status(&svc, &token, "create database d");
        status(&svc, &token, "create table tt (a time, b time not null)");
        run(
            &svc,
            &token,
            "insert into tt values ('01:00:00.123456', '02:00:00.999999999'), (null, '03:00:00')",
        );
        let out = run(
            &svc,
            &token,
            "select a::time(1), b::time(0), b::time from tt order by b",
        );
        assert_eq!(
            out.rows,
            [
                vec![
                    nanos(1, 0, 0, 100_000_000),
                    nanos(2, 0, 0, 0),
                    nanos(2, 0, 0, 999_999_999)
                ],
                vec![Value::Null, nanos(3, 0, 0, 0), nanos(3, 0, 0, 0)],
            ]
        );
        let types: Vec<_> = out.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        assert_eq!(types, [(t(1), true), (t(0), false), (t(9), false)]);
        // A string that isn't a time still fails as before.
        let e = svc
            .execute(&token, "select 'nope'::time(3)")
            .unwrap_err()
            .error;
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100108", "22007"));
    }

    #[test]
    fn casts_to_timestamps_take_the_targets_scale() {
        let svc = service();
        let token = login(&svc).session_token;
        // The strings name no offset, so read them as UTC.
        run(&svc, &token, "alter session set timezone = 'UTC'");
        let ns = |s: &str| {
            let secs: i128 = match s {
                "2024-01-02 03:04:05" => 1_704_164_645,
                _ => panic!("{s}"),
            };
            secs * 1_000_000_000
        };
        // Types recorded on Snowflake in #162; the value is cut to the scale
        // (not recorded there, assumed to match TIME's, #187).
        let out = run(
            &svc,
            &token,
            "select '2024-01-02 03:04:05.987654321'::timestamp_ntz(3), \
             '2024-01-02 03:04:05'::timestamp_ltz, \
             cast('2024-01-02 03:04:05.987654321' as timestamp(0)), \
             try_cast('2024-01-02 03:04:05.987654321' as timestamp_ltz(6)), \
             '2024-01-02 03:04:05'::timestamp_ntz(3)::timestamp, \
             try_cast('nope' as timestamp_ntz(3))",
        );
        assert_eq!(
            out.rows,
            [vec![
                Value::TimestampNtz(ns("2024-01-02 03:04:05") + 987_000_000),
                Value::TimestampLtz(ns("2024-01-02 03:04:05")),
                Value::TimestampNtz(ns("2024-01-02 03:04:05")),
                Value::TimestampLtz(ns("2024-01-02 03:04:05") + 987_654_000),
                Value::TimestampNtz(ns("2024-01-02 03:04:05")),
                Value::Null,
            ]]
        );
        let types: Vec<_> = out.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        let ntz = |scale| SfType::TimestampNtz { scale };
        let ltz = |scale| SfType::TimestampLtz { scale };
        assert_eq!(
            types,
            [
                (ntz(3), false),
                (ltz(9), false),
                (ntz(0), false),
                (ltz(6), true),
                (ntz(9), false),
                (ntz(3), true),
            ]
        );
    }

    fn strings(svc: &Service, token: &str, sql: &str) -> Vec<Vec<Option<String>>> {
        run(svc, token, sql)
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Null => None,
                        Value::Text(s) => Some(s.clone()),
                        other => panic!("{other:?}"),
                    })
                    .collect()
            })
            .collect()
    }

    fn text_row(values: &[&str]) -> Vec<Vec<Option<String>>> {
        vec![values.iter().map(|s| Some((*s).to_string())).collect()]
    }

    /// A session in `zone` with a table of every temporal kind: row 1 has
    /// `l` at 08:30 on `d` and `n` in Tokyo, row 2 is NULLs.
    fn temporal(zone: &str) -> (Service, String) {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database db".to_string(),
            "use schema db.public".to_string(),
            format!("alter session set timezone = '{zone}'"),
            "create table t (id int, l timestamp_ltz, n timestamp_ntz, d date, s varchar)"
                .to_string(),
            "insert into t values (1, '2024-05-18 08:30:00', '2024-05-18 07:00:00', \
             '2024-05-18', 'x'), (2, null, null, null, null)"
                .to_string(),
        ] {
            run(&svc, &token, &sql);
        }
        (svc, token)
    }

    fn rows(svc: &Service, token: &str, sql: &str) -> usize {
        run(svc, token, sql).rows.len()
    }

    #[test]
    fn the_text_of_a_utc_timestamp_ltz_reads_back() {
        let (svc, token) = temporal("UTC");
        run(
            &svc,
            &token,
            "create table v (v varchar, d date, n timestamp_ntz)",
        );
        run(
            &svc,
            &token,
            "insert into v (v) select l from t where id = 1",
        );
        for sql in [
            "select v::date::varchar from v",
            "select to_date(v)::varchar from v",
            "select l::varchar::date::varchar from t where id = 1",
        ] {
            assert_eq!(
                strings(&svc, &token, sql),
                text_row(&["2024-05-18"]),
                "{sql}"
            );
        }
        for to in ["timestamp_ntz", "timestamp_ltz"] {
            let sql = format!("select count(*) from v join t on v.v::{to} = t.l::{to}");
            assert_eq!(
                rows(&svc, &token, &format!("{sql} having count(*) = 1")),
                1,
                "{sql}"
            );
        }
        for sql in [
            "select 1 from v where v::date in (select d from t)",
            "select 1 from t a where exists (select 1 from v where v.v::date = a.d)",
            "select 1 from v where v::date = (select max(d) from t)",
        ] {
            assert_eq!(rows(&svc, &token, sql), 1, "{sql}");
        }
        // Without a `TIMESTAMP_LTZ` in the statement, implied conversions too.
        for sql in [
            "select 1 from v a, v b where b.v::date in (a.v)",
            "select 1 from v a, v b where b.v::date between a.v and a.v",
            "select 1 from v where '2024-05-18'::date in (select v from v)",
            "select 1 from v where '2024-05-18'::date = v",
        ] {
            assert_eq!(rows(&svc, &token, sql), 1, "{sql}");
        }
        let both = "select '2024-05-18'::date u from v union all select v from v";
        assert_eq!(rows(&svc, &token, both), 2);
        run(
            &svc,
            &token,
            "insert into v (d, n) select v, v from v where v is not null",
        );
        assert_eq!(
            rows(&svc, &token, "select 1 from v where d = '2024-05-18'"),
            1
        );
        // Snowflake reads no offset in a TIME.
        let failed = failure(&svc, &token, "select v::time from v where v is not null");
        assert_eq!(failed.0, "100108");
        run(&svc, &token, "create table u (v varchar)");
        run(&svc, &token, "insert into u values ('2024-05-18 Z')");
        let failed = failure(&svc, &token, "select v::date from u");
        assert_eq!(failed.2, "Date '2024-05-18 Z' is not recognized");
    }

    #[test]
    fn an_integer_cast_to_timestamp_ltz_is_seconds() {
        // Recorded on Snowflake (#294).
        let (svc, token) = temporal("Asia/Tokyo");
        for (sql, want) in [
            (
                "select 1716000000::timestamp_ltz::varchar",
                "2024-05-18 11:40:00.000 +0900",
            ),
            (
                "select id::int::timestamp_ltz::varchar from t where id = 1",
                "1970-01-01 09:00:01.000 +0900",
            ),
            (
                "select count(*)::timestamp_ltz::varchar from t",
                "1970-01-01 09:00:02.000 +0900",
            ),
        ] {
            assert_eq!(strings(&svc, &token, sql), text_row(&[want]), "{sql}");
        }
        run(&svc, &token, "create table z (i int, l timestamp_ltz)");
        run(
            &svc,
            &token,
            "insert into z (i, l) values (46, 5::timestamp_ltz)",
        );
        assert_eq!(
            strings(&svc, &token, "select l::varchar from z"),
            text_row(&["1970-01-01 09:00:05.000 +0900"])
        );
    }

    #[test]
    fn a_guard_in_a_correlated_filter_still_guards_a_conversion() {
        for zone in ["UTC", "Asia/Tokyo"] {
            let (svc, token) = temporal(zone);
            for sql in [
                "create table bad (id int, k varchar, s varchar)",
                "insert into bad values (1, 'd', '2024-05-18'), (2, 'x', 'abc'), \
                 (3, 'd', null), (4, 'x', 'zzz')",
                "create table x (id int, d date, l timestamp_ltz)",
                "insert into x values (1, '2024-05-18', '2024-05-18'), \
                 (2, '2024-05-17', '2024-05-17'), (3, null, null)",
            ] {
                run(&svc, &token, sql);
            }
            // What the filter keeps of `bad` is only the text that parses.
            for filter in [
                "case when y.k = 'd' then y.s::date = x.d else false end",
                "iff(y.k = 'd', y.s::date = x.d, false)",
                "case when y.k = 'd' then y.s::date <= x.d else false end",
                "case when x.id > 1 then false when y.k = 'd' then x.d = y.s::date else false end",
                "case when y.k = 'd' then y.s = x.l else false end",
                "y.k = 'd' and y.s::date = x.d",
                "y.s = x.l and y.k = 'd'",
                "iff(y.k = 'd', y.s::date, null) = x.d",
                "case when y.k = 'd' then y.s::date end = x.d",
            ] {
                for (not, want) in [("", &["1"][..]), ("not", &["2", "3"][..])] {
                    let sql = format!(
                        "select id::varchar from x where id {not} in \
                         (select y.id from bad y where {filter}) order by id"
                    );
                    let want: Vec<_> = want.iter().map(|w| vec![Some(w.to_string())]).collect();
                    assert_eq!(strings(&svc, &token, &sql), want, "{zone}: {sql}");
                }
            }
            for filter in [
                "y.k = 'd' and y.s::date = x.d",
                "y.s = x.l and y.k = 'd'",
                "iff(y.k = 'd', y.s, null) = x.l",
            ] {
                let sql = format!(
                    "select (select count(*) from bad y where {filter})::varchar from x order by id"
                );
                let want = ["1", "0", "0"].map(|w| vec![Some(w.to_string())]);
                assert_eq!(strings(&svc, &token, &sql), want, "{zone}: {sql}");
            }
        }
    }

    #[test]
    fn correlated_subqueries_over_converted_columns_run() {
        for zone in ["UTC", "Asia/Tokyo"] {
            let (svc, token) = temporal(zone);
            run(
                &svc,
                &token,
                "create table c (id int, l timestamp_ltz, n timestamp_ntz, d date, s varchar)",
            );
            run(
                &svc,
                &token,
                "insert into c values (1, '2024-05-18 08:30:00', '2024-05-18 08:30:00', \
                 '2024-05-18', '2024-05-18 08:30:00'), (2, null, null, null, null)",
            );
            for filter in [
                "b.l::date = a.d",
                "b.d = a.l::date",
                "b.n = a.l",
                "b.s = a.l",
                "b.l::varchar = a.l::varchar",
                "b.l::timestamp_ntz = a.n and b.id = a.id",
            ] {
                let sql = format!(
                    "select id, (select count(*) from c b where {filter}) c from c a order by id"
                );
                let out = run(&svc, &token, &sql);
                let counts: Vec<_> = out.rows.iter().map(|r| r[1].clone()).collect();
                let want = [1, 0].map(|n| Value::Number {
                    unscaled: n,
                    scale: 0,
                });
                assert_eq!(counts, want, "{zone}: {sql}");
                for sql in [
                    format!("select 1 from c a where exists (select 1 from c b where {filter})"),
                    format!(
                        "select 1 from c a where a.id >= (select max(b.id) from c b where {filter})"
                    ),
                ] {
                    assert_eq!(rows(&svc, &token, &sql), 1, "{zone}: {sql}");
                }
            }
            // `DATE` against the column: the same instant only at midnight.
            let sql = "select id, (select count(*) from c b where b.d = a.l) c from c a";
            assert_eq!(rows(&svc, &token, sql), 2, "{zone}");
        }
    }

    #[test]
    fn correlated_filters_that_simplify_to_an_equality_run() {
        for zone in ["UTC", "Asia/Tokyo"] {
            let (svc, token) = temporal(zone);
            for sql in [
                "create table g0 (id int, k varchar, s varchar)",
                "insert into g0 values (1, 'd', '2024-05-18'), (1, 'd', '2024-05-18'), \
                 (2, 'x', '2024-05-17'), (3, 'd', null), (4, null, '2024-05-17')",
                "create table x0 (id int, d date)",
                "insert into x0 values (1, '2024-05-18'), (2, '2024-05-17'), (3, null)",
                "create table g1 (id int, k varchar, s varchar, l timestamp_ltz, \
                 n timestamp_ntz, d date)",
                "insert into g1 select id, k, s, s::timestamp_ltz, s::timestamp_ntz, s::date \
                 from g0",
                "create table x1 (id int, d date, l timestamp_ltz)",
                "insert into x1 select id, d, d::timestamp_ltz from x0",
            ] {
                run(&svc, &token, sql);
            }
            // Text without a `TIMESTAMP_LTZ`, then each pair that has one.
            for (y, x, g, outer) in [
                ("y.s::date", "x.d", "g0", "x0"),
                ("y.s::date", "x.d", "g1", "x1"),
                ("y.l::date", "x.d", "g1", "x1"),
                ("y.s", "x.l", "g1", "x1"),
                ("y.n", "x.l", "g1", "x1"),
                ("y.d", "x.l", "g1", "x1"),
            ] {
                let eq = format!("{y} = {x}");
                for filter in [
                    eq.clone(),
                    format!("{y} in ({x})"),
                    format!("{x} in ({y})"),
                    format!("({eq} and y.k = 'd') or ({eq} and y.k = 'x')"),
                    format!("{eq} or {eq}"),
                    format!("{y} >= {x} and {y} <= {x}"),
                    format!("{y} between {x} and {x}"),
                    format!("not ({y} <> {x})"),
                    format!("not not ({eq})"),
                    format!("({eq}) = true"),
                ] {
                    // The row with a NULL `k` passes only where `k` is not read.
                    let two = if filter.contains("y.k") { 1 } else { 2 };
                    let max = [Some("1"), Some(if two == 1 { "2" } else { "4" }), None];
                    let sql = format!(
                        "select (select count(*) from {g} y where {filter})::varchar, \
                         (select max(y.id) from {g} y where {filter})::varchar \
                         from {outer} x order by x.id"
                    );
                    let got = strings(&svc, &token, &sql);
                    let counts: Vec<_> = got.iter().map(|r| r[0].as_deref()).collect();
                    let maxima: Vec<_> = got.iter().map(|r| r[1].as_deref()).collect();
                    let two = two.to_string();
                    assert_eq!(
                        counts,
                        [Some("2"), Some(two.as_str()), Some("0")],
                        "{zone}: {sql}"
                    );
                    assert_eq!(maxima, max, "{zone}: {sql}");
                    for (predicate, found) in [
                        (
                            format!("x.id <= (select max(y.id) from {g} y where {filter})"),
                            2,
                        ),
                        (
                            format!("x.id in (select max(y.id) from {g} y where {filter})"),
                            if two == "1" { 2 } else { 1 },
                        ),
                        (
                            format!(
                                "exists (select y.k from {g} y where {filter} \
                                 group by y.k having count(*) > 0)"
                            ),
                            2,
                        ),
                        (
                            format!(
                                "(select count(*) from (select distinct y.id from {g} y \
                                 where {filter})) > 0"
                            ),
                            2,
                        ),
                    ] {
                        let sql = format!("select 1 from {outer} x where {predicate}");
                        assert_eq!(rows(&svc, &token, &sql), found, "{zone}: {sql}");
                    }
                }
            }
        }
    }

    /// `y` has rows whose columns differ but convert to one value; `x` has the
    /// values to look for, with one that nothing matches and a NULL.
    fn many_to_one() -> (Service, String) {
        let (svc, token) = temporal("UTC");
        for sql in [
            "create table y (id int, k varchar, n timestamp_ntz, s varchar, m number(10,2), \
             f float, d date)",
            "insert into y values \
             (1, 'd', '2024-05-18 08:00:00', '2024-05-18', 1.10, 1.25, '2024-05-18'), \
             (2, 'd', '2024-05-18 09:00:00', '2024-05-18 00:00:00', 1.20, 1.4, '2024-05-18'), \
             (3, 'd', '2024-05-17 09:00:00', '2024-05-17', 2.00, 2, '2024-05-17'), \
             (4, 'd', null, null, null, null, null), \
             (5, 'x', null, 'abc', null, null, null)",
            "create table x (id int, d date, i int)",
            "insert into x values (1, '2024-05-18', 1), (2, '2024-05-17', 2), \
             (3, '2024-05-16', 3), (4, null, null)",
        ] {
            run(&svc, &token, sql);
        }
        (svc, token)
    }

    #[test]
    fn a_correlated_aggregate_groups_by_the_converted_value() {
        let (svc, token) = many_to_one();
        let day = "2024-05-18 00:00:00";
        for eq in [
            "y.n::date = x.d".to_string(),
            "x.d = to_date(y.n)".to_string(),
            "y.k = 'd' and y.s::date = x.d".to_string(),
            "y.s = x.d and y.k = 'd'".to_string(),
            "iff(y.k = 'd', y.s::date, null) = x.d".to_string(),
            "y.m::number(10,0) = x.i".to_string(),
            "y.f::number(10,0) = x.i".to_string(),
            "date_trunc('day', y.n) = x.d".to_string(),
            // What the engine reduces to an `=`.
            "y.n::date in (x.d)".to_string(),
            "x.d in (y.n::date)".to_string(),
            "y.n::date between x.d and x.d".to_string(),
            "y.n::date >= x.d and y.n::date <= x.d".to_string(),
            "not (y.n::date <> x.d)".to_string(),
            "(y.n::date = x.d) = true".to_string(),
            format!("(y.n::date = x.d and y.n >= '{day}') or (y.n::date = x.d and y.n < '{day}')"),
        ] {
            let sql = format!(
                "select x.id::varchar, (select count(*) from y where {eq})::varchar, \
                 (select max(y.id) from y where {eq})::varchar, \
                 (select iff(count(*) > 1, sum(y.id), null) from y where {eq})::varchar, \
                 (select count(*) from (select distinct y.k from y where {eq}))::varchar \
                 from x order by x.id"
            );
            let want: Vec<Vec<_>> = [
                [Some("1"), Some("2"), Some("2"), Some("3"), Some("1")],
                [Some("2"), Some("1"), Some("3"), None, Some("1")],
                [Some("3"), Some("0"), None, None, Some("0")],
                [Some("4"), Some("0"), None, None, Some("0")],
            ]
            .iter()
            .map(|row| row.iter().map(|v| v.map(str::to_string)).collect())
            .collect();
            assert_eq!(strings(&svc, &token, &sql), want, "{sql}");

            // With a HAVING Snowflake refuses other ways to write an `=` (recorded 2026-12-25).
            let sql = format!(
                "select (select sum(y.id) from y where {eq} having count(*) > 1)::varchar \
                 from x order by x.id"
            );
            if ["between", "<= x.d", "not (", "= true"]
                .iter()
                .any(|w| eq.contains(w))
            {
                assert_eq!(
                    svc.execute(&token, &sql).unwrap_err().error.code,
                    "002031",
                    "{sql}"
                );
            } else {
                let sums = strings(&svc, &token, &sql);
                assert_eq!(
                    sums,
                    [[Some("3".to_string())], [None], [None], [None]],
                    "{sql}"
                );
            }

            for (predicate, want) in [
                (
                    format!("(select count(*) from y where {eq}) > 1"),
                    &["1"][..],
                ),
                (
                    format!("x.id < (select max(y.id) from y where {eq})"),
                    &["1", "2"],
                ),
                (
                    format!("2 in (select count(*) from y where {eq} group by y.k)"),
                    &["1"],
                ),
                (
                    format!("1 not in (select count(*) from y where {eq} group by y.k)"),
                    &["1", "3", "4"],
                ),
                (
                    format!("exists (select 1 from y where {eq} having count(*) > 1)"),
                    &["1"],
                ),
                (
                    format!(
                        "not exists (select y.k from y where {eq} group by y.k having count(*) > 1)"
                    ),
                    &["2", "3", "4"],
                ),
                (format!("exists (select 1 from y where {eq})"), &["1", "2"]),
                (
                    format!("x.id not in (select y.id from y where {eq})"),
                    &["2", "3", "4"],
                ),
            ] {
                let sql = format!("select x.id::varchar from x where {predicate} order by x.id");
                let want: Vec<_> = want.iter().map(|w| vec![Some(w.to_string())]).collect();
                assert_eq!(strings(&svc, &token, &sql), want, "{sql}");
            }
        }
    }

    #[test]
    fn computed_keys_pass_through_joins_and_derived_tables() {
        let (svc, token) = many_to_one();
        let day = "(select * from y where y.n::date = x.d) q";
        for (select, want) in [
            (
                format!("select count(*) from {day} join x z on z.id = q.id"),
                ["2", "1", "0", "0"],
            ),
            (
                format!("select count(q.k) from x z join {day} on z.id = q.id"),
                ["2", "1", "0", "0"],
            ),
            (
                "select count(*) from (select y.n, count(*) c from y where y.n::date = x.d \
                 group by y.n) q join x z on z.id = q.c"
                    .to_string(),
                ["2", "1", "0", "0"],
            ),
        ] {
            let sql = format!("select ({select})::varchar from x order by x.id");
            let want = want.map(|w| vec![Some(w.to_string())]);
            assert_eq!(strings(&svc, &token, &sql), want, "{sql}");
        }
        // Snowflake refuses an `EXISTS` over an aggregate without `GROUP BY` (#846).
        for filter in ["y.n::date = x.d", "y.m = x.i"] {
            let sql =
                format!("select 1 from x where exists (select count(*) from y where {filter})");
            let error = svc.execute(&token, &sql).err().map(|e| e.error.code);
            assert_eq!(error.as_deref(), Some("002031"), "{sql}");
        }
    }

    /// A condition on the outer column compared says the same of the converted
    /// value, but the engine must not test it below what guards the conversion.
    #[test]
    fn an_outer_filter_does_not_reach_a_guarded_conversion() {
        let (svc, token) = many_to_one();
        run(&svc, &token, "create table lx (id int, l timestamp_ltz)");
        run(
            &svc,
            &token,
            "insert into lx values (1, '2024-05-18'), (2, '2024-05-17'), (3, '2024-05-16')",
        );
        // Row 5 of `y` has the `k` 'x' and text that is no date.
        let mut subqueries = Vec::new();
        for (from, filter) in [
            ("y", "y.k = 'd' and y.s::date = x.d"),
            ("y", "y.k = 'd' and y.s = x.d"),
            ("y", "try_cast(y.s as date) is not null and y.s::date = x.d"),
            ("(select * from y where k = 'd') y", "y.s::date = x.d"),
            (
                "(select * from y where k = 'd') y join y z on z.id = y.id",
                "y.s::date = x.d",
            ),
        ] {
            let rows = format!("from {from} where {filter}");
            subqueries.extend([
                format!("x where (select count(*) {rows}) > 1"),
                format!("x where exists (select 1 {rows} having count(*) > 1)"),
                format!("x where 2 in (select count(*) {rows} group by y.k)"),
                format!("x, lateral (select count(*) c {rows}) q where q.c > 1"),
                format!("(select x.id, x.d, (select count(*) {rows}) c from x) x where c > 1"),
            ]);
        }
        for from in subqueries {
            for outer in [
                "x.d = '2024-05-18'",
                "x.d >= '2024-05-01'",
                "x.d in ('2024-05-18', '2024-05-17')",
                "x.d between '2024-05-01' and '2024-05-31'",
                "x.d is not null",
            ] {
                let sql = format!("select x.id::varchar from {from} and {outer}");
                assert_eq!(
                    strings(&svc, &token, &sql),
                    [[Some("1".to_string())]],
                    "{sql}"
                );
            }
        }
        run(&svc, &token, "create table ty (k varchar, t varchar)");
        run(
            &svc,
            &token,
            "insert into ty values ('d', '1'), ('d', '1.0'), ('d', '2'), ('x', 'zz')",
        );
        for sql in [
            "select x.id::varchar from x where x.i >= 1 and \
             (select count(*) from ty where ty.k = 'd' and ty.t = x.i) > 1",
            "with g as (select * from y where k = 'd') \
             select x.id::varchar from x where x.d >= '2024-05-01' and \
             (select count(*) from g where g.s::date = x.d) > 1",
            "select x.id::varchar from x join x z on z.d = x.d and z.d >= '2024-05-01' \
             where (select count(*) from y where y.k = 'd' and y.s::date = x.d) > 1",
            // The engine moves a projection of several columns below a filter
            // over an aggregate.
            "select x.id::varchar from x, lateral (select distinct y.id from \
             (select k, s, min(id) id from y group by k, s) y \
             where y.id = 1 and concat(y.k, y.s)::varchar <> 'dabc' and \
             iff(y.k = 'd', y.s, y.k)::date = x.d) q",
            // Two keys share a conversion.
            "select x.id::varchar from x, lateral (select distinct y.id from \
             (select k, s, min(id) id from y group by k, s) y \
             where y.id = 1 and concat(y.s, left(y.k, 0))::date = x.d and \
             date_trunc('month', concat(y.s, left(y.k, 0))::date) = date_trunc('month', x.d)) q",
            "select x.id::varchar from x where (select count(*) from \
             (select k, s, min(id) id from y group by k, s) y \
             where y.id < 4 and right(y.k || y.s, length(y.s))::date = x.d) = 2",
            // The outer column in another condition of the subquery.
            // Not a `LATERAL`, which would be refused for its `DISTINCT` (#899).
            "select x.id::varchar from x where exists (select distinct y.k from y \
             where nvl(y.d, x.d) = x.d and y.k = 'd' and y.s::date = x.d) and x.id = 1",
            "select x.id::varchar from lx x where x.l >= '2024-05-18' and \
             (select count(*) from y where y.k = 'd' and y.s = x.l) > 1",
            "select x.id::varchar from lx x where x.l >= '2024-05-18' and \
             (select count(*) from y where y.k = 'd' and y.s::timestamp_ltz = x.l) > 1",
        ] {
            assert_eq!(
                strings(&svc, &token, sql),
                [[Some("1".to_string())]],
                "{sql}"
            );
        }
    }

    /// Forms in which the engine's own grouping gives the right answer, or in
    /// which a computed key would make it reject the statement.
    #[test]
    fn computed_keys_lose_no_statement() {
        let (svc, token) = many_to_one();
        run(&svc, &token, "create table lx (id int, l timestamp_ltz)");
        run(
            &svc,
            &token,
            "insert into lx values (1, '2024-05-18 08:00:00'), (2, '2024-05-17 09:00:00'), \
             (3, '2024-05-16')",
        );
        let first = "qualify row_number() over (order by y.id) = 1";
        let day = "(select * from y where y.n::date = x.d) q";
        let text = "(select * from y where y.s::date = x.d) q";
        // Row 5 of `y` has text that is no date, and no row of `x` has its id.
        let same = "y.id = x.id and y.s::date is not distinct from x.d";
        for (rest, want) in [
            // A window function above the filter.
            (
                "lx x where 1 in (select row_number() over (order by y.id) from y where y.n = x.l)"
                    .to_string(),
                &["1", "2"][..],
            ),
            (
                "lx x where 1 not in \
                 (select row_number() over (order by y.id) from y where y.n = x.l)"
                    .to_string(),
                &["3"],
            ),
            (
                format!("lx x, lateral (select y.id from y where y.n = x.l {first}) q"),
                &["1", "2"],
            ),
            (
                format!(
                    "x where (select count(*) from {day} \
                     asof join x z match_condition(q.id >= z.id)) = 2"
                ),
                &["1"],
            ),
            // Text that another condition excludes.
            (
                format!("x where exists (select distinct y.k from y where {same})"),
                &["1", "4"],
            ),
            (
                format!("x where x.id in (select distinct y.id from y where {same})"),
                &["1", "4"],
            ),
            // Rows 1 and 2 are one `k` on one day.
            (
                "x, lateral (select distinct y.k from y \
                 where y.k = iff(x.id > 0, 'd', '') and y.n::date is not distinct from x.d) q"
                    .to_string(),
                &["1", "2", "4"],
            ),
            (
                format!("x where exists (select distinct q.k from {text} join x z on z.id = q.id)"),
                &["1", "2"],
            ),
        ] {
            let sql = format!("select x.id::varchar from {rest} order by x.id");
            let want: Vec<_> = want.iter().map(|w| vec![Some(w.to_string())]).collect();
            assert_eq!(strings(&svc, &token, &sql), want, "{sql}");
        }
        // Keeping the computed side apart makes these `LATERAL`s repeat rows
        // (#899).
        for rest in [
            format!("x, lateral (select distinct y.k from y where {same}) q"),
            "x, lateral (select distinct y.k from y \
             where y.id = x.i and 6/(y.id - 4) is not distinct from -x.id - 1) q \
             where x.id < 3"
                .to_string(),
        ] {
            let sql = format!("select x.id::varchar from {rest}");
            assert_eq!(failure(&svc, &token, &sql).0, "SNOWMOCK-0001", "{sql}");
        }
    }

    #[test]
    fn subquery_predicates_compare_timestamp_ltz_as_instants() {
        // Recorded on Snowflake (#294).
        let svc = service();
        let token = login(&svc).session_token;
        run(
            &svc,
            &token,
            "alter session set timezone = 'America/Havana'",
        );
        for (day, equal) in [("2024-11-03", false), ("2024-03-10", true)] {
            let l = format!("(select '{day} 05:00:00 +0000'::timestamp_ltz l)");
            let d = format!("(select '{day}'::date d)");
            for (outer, predicate, found) in [
                (&l, format!("l in (select d from {d})"), equal),
                (&l, format!("l not in (select d from {d})"), !equal),
                (&l, format!("l = any (select d from {d})"), equal),
                (&l, format!("l <> all (select d from {d})"), !equal),
                (&l, format!("l = (select d from {d})"), equal),
                (&d, format!("d in (select l from {l})"), equal),
                (&d, format!("d not in (select l from {l})"), !equal),
                (&d, format!("d = any (select l from {l})"), equal),
            ] {
                let sql = format!("select 1 from {outer} a where {predicate}");
                assert_eq!(rows(&svc, &token, &sql), usize::from(found), "{sql}");
            }
        }
    }

    #[test]
    fn strings_beside_timestamp_ltz_in_conditionals_are_read_in_the_session_zone() {
        // Recorded on Snowflake (#294).
        let (svc, token) = temporal("Asia/Tokyo");
        let l = "'2024-05-17 23:30:00 +0000'::timestamp_ltz";
        let out = run(
            &svc,
            &token,
            &format!(
                "select greatest({l}, '2024-05-18 09:00:00'), \
                 least({l}, '2024-05-18 09:00:00'), nvl2(null, {l}, '2024-05-18'), \
                 nullif({l}, '2024-05-18'), nullif({l}, '2024-05-18 08:30:00'), \
                 nullif('2024-05-18 08:30:00', {l}), nullif('2024-05-18', {l})"
            ),
        );
        let types: Vec<_> = out.columns.iter().map(|c| c.ty).collect();
        assert!(
            types[..5]
                .iter()
                .all(|t| *t == SfType::TimestampLtz { scale: 9 }),
            "{types:?}"
        );
        assert!(
            types[5..]
                .iter()
                .all(|t| matches!(t, SfType::Varchar { .. })),
            "{types:?}"
        );
        // 09:00, 08:30 and midnight in Tokyo.
        let at = |micros: i128| Value::TimestampLtz(micros * 1_000);
        assert_eq!(
            out.rows[0],
            [
                at(1_715_990_400_000_000),
                at(1_715_988_600_000_000),
                at(1_715_958_000_000_000),
                at(1_715_988_600_000_000),
                Value::Null,
                Value::Null,
                Value::Text("2024-05-18".into()),
            ]
        );
    }

    /// Each row's values, `-` for NULL, in sorted order.
    fn sorted(svc: &Service, token: &str, sql: &str) -> Vec<String> {
        let mut rows: Vec<String> = run(svc, token, sql)
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Null => "-".to_string(),
                        Value::Number { unscaled, .. } => unscaled.to_string(),
                        Value::Date(days) => format!("d{days}"),
                        Value::Text(s) => s.clone(),
                        other => panic!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        rows.sort();
        rows
    }

    #[test]
    fn timestamp_ltz_casts_work_inside_grouping_sets() {
        let (svc, token) = temporal("Asia/Tokyo");
        let day: &[&str] = &["- 1", "- 2", "d19861 1"];
        for (sql, want) in [
            (
                "select l::date, count(*) from t group by rollup(l::date)",
                day,
            ),
            (
                "select l::date, count(*) from t group by cube(l::date)",
                day,
            ),
            (
                "select to_date(l), count(*) from t group by rollup(to_date(l))",
                day,
            ),
            (
                "select id, l::date, count(*) from t group by grouping sets ((id), (l::date))",
                &["- - 1", "- d19861 1", "1 - 1", "2 - 1"],
            ),
            (
                "select l::varchar, count(*) from t group by rollup(l::varchar)",
                &["- 1", "- 2", "2024-05-18 08:30:00.000 +0900 1"],
            ),
            (
                "select iff(l > n, 1, 0), count(*) from t group by rollup(iff(l > n, 1, 0))",
                &["- 2", "0 1", "1 1"],
            ),
            (
                "select l::date, grouping(l::date) from t group by rollup(l::date)",
                &["- 0", "- 1", "d19861 0"],
            ),
            (
                "select l::date, grouping(l::date) from t group by l::date",
                &["- 0", "d19861 0"],
            ),
            // `GROUPING`'s argument has to stay equal to its group key, which
            // coercion rewrites when it casts an argument of it.
            (
                "select l::date, round(id, 1), grouping(round(id, 1)), count(*) from t \
                 group by rollup(l::date, round(id, 1))",
                &[
                    "- - 1 1",
                    "- - 1 2",
                    "- 2 0 1",
                    "d19861 - 1 1",
                    "d19861 1 0 1",
                ],
            ),
            (
                "select l::date, id + 1, grouping(id + 1), count(*) from t \
                 group by cube(l::date, id + 1)",
                &[
                    "- - 1 1",
                    "- - 1 2",
                    "- 2 0 1",
                    "- 3 0 1",
                    "- 3 0 1",
                    "d19861 - 1 1",
                    "d19861 2 0 1",
                ],
            ),
            (
                "select d + 1, id, grouping(d + 1), l::date from t group by d + 1, id, l::date",
                &["- 2 0 -", "d19862 1 0 d19861"],
            ),
            (
                "select nullif(id, 1), grouping(nullif(id, 1)), (select max(l::date) from t) \
                 from t group by rollup(nullif(id, 1))",
                &["- 0 d19861", "- 1 d19861", "2 0 d19861"],
            ),
        ] {
            assert_eq!(sorted(&svc, &token, sql), want, "{sql}");
        }
    }

    #[test]
    fn grouping_pairs_each_argument_with_the_key_it_was_written_as() {
        // Coercion makes `1` and `'1'` the same literal.
        let (svc, token) = temporal("UTC");
        for (sql, want) in [
            (
                "select nullif(id, 1), nullif(id, '1'), grouping(nullif(id, 1)), \
                 grouping(nullif(id, '1')), count(*) from t \
                 group by grouping sets ((nullif(id, 1)), (nullif(id, '1')), (l::date))",
                &[
                    "- - 0 1 1",
                    "- - 1 0 1",
                    "- - 1 1 1",
                    "- - 1 1 1",
                    "- 2 1 0 1",
                    "2 - 0 1 1",
                ][..],
            ),
            (
                "select nullif(id, 1), nullif(id, '1'), grouping(nullif(id, 1)), \
                 grouping(nullif(id, '1')), count(*) from t where l::date is null or id > 0 \
                 group by rollup(nullif(id, 1), nullif(id, '1'))",
                &[
                    "- - 0 0 1",
                    "- - 0 1 1",
                    "- - 1 1 2",
                    "2 - 0 1 1",
                    "2 2 0 0 1",
                ],
            ),
            (
                "select nullif(id, 1), nullif(id, '1'), \
                 grouping(nullif(id, 1), nullif(id, '1')), count(*) from t \
                 group by grouping sets ((nullif(id, 1)), (nullif(id, '1')), (l::date))",
                &[
                    "- - 1 1", "- - 2 1", "- - 3 1", "- - 3 1", "- 2 2 1", "2 - 1 1",
                ],
            ),
            (
                "select concat(s, 1), concat(s, '1'), grouping(concat(s, 1)), \
                 grouping(concat(s, '1')), count(*) from t \
                 group by grouping sets ((concat(s, 1)), (concat(s, '1')), (l::date))",
                &[
                    "- - 0 1 1",
                    "- - 1 0 1",
                    "- - 1 1 1",
                    "- - 1 1 1",
                    "- x1 1 0 1",
                    "x1 - 0 1 1",
                ],
            ),
        ] {
            assert_eq!(sorted(&svc, &token, sql), want, "{sql}");
        }
        // An argument that is no key stays the engine's error.
        let (code, _, message) = failure(
            &svc,
            &token,
            "select nullif(id, 1), grouping(nullif(id, '1')) from t \
             group by rollup(l::date, nullif(id, 1))",
        );
        // Drivers see this as 000013.
        assert_eq!(code, "SNOWMOCK-0001", "{message}");
        assert!(message.contains("not in grouping columns"), "{message}");
    }

    #[test]
    fn to_time_reads_the_session_wall_clock() {
        let (svc, token) = temporal("Asia/Tokyo");
        let sql = "select to_time(l)::varchar from t where id = 1";
        assert_eq!(strings(&svc, &token, sql), text_row(&["08:30:00"]));
    }

    #[test]
    fn insert_values_converts_only_timestamp_ltz_cells() {
        let (svc, token) = temporal("Asia/Tokyo");
        run(
            &svc,
            &token,
            "create table w (a varchar, l timestamp_ltz, b binary)",
        );
        let err = svc
            .execute(&token, "insert into w (a) values (x'ff'), (null)")
            .unwrap_err()
            .error;
        assert_eq!(err.code, "002023");
        // Text cannot pass for an instant.
        let err = svc
            .execute(&token, "insert into w (l) values ('\u{1}' || 'ltz:123')")
            .unwrap_err()
            .error;
        assert_eq!(err.code, "100035", "{}", err.message);
        assert_eq!(rows(&svc, &token, "select * from w"), 0);
    }

    #[test]
    fn unions_of_conditionals_over_timestamp_ltz_and_date_run() {
        let (svc, token) = temporal("Asia/Tokyo");
        for (sql, count) in [
            (
                "select coalesce(l, d) from t union select coalesce(l, d) from t",
                2,
            ),
            ("select n from t union select iff(id = 1, l, d) from t", 3),
            (
                "select x, count(*) from (select coalesce(l, d) x from t union all \
                 select coalesce(l, d) from t) group by x",
                2,
            ),
            (
                "select coalesce(l, n) from t union select coalesce(l, n) from t",
                2,
            ),
        ] {
            assert_eq!(rows(&svc, &token, sql), count, "{sql}");
        }
    }

    #[test]
    fn a_union_and_a_conditional_over_timestamp_ltz_stay_timestamp_ltz() {
        // Recorded on Snowflake (#294).
        let (svc, token) = temporal("Asia/Tokyo");
        let date = "'2024-05-18'::date";
        let ltz = "'2024-05-17 23:30:00 +0000'::timestamp_ltz(3)";
        for sql in [
            format!(
                "with a as (select {date} as u union all select {ltz}) \
                 select coalesce(u, '2020-01-01'::date) from a"
            ),
            "select coalesce(l, d) x from t union select d from t".to_string(),
            format!("select {ltz} union all select {date}"),
            format!("select iff(true, {ltz}, {date})"),
            format!("select iff(true, {date}, {ltz})"),
        ] {
            let out = run(&svc, &token, &sql);
            assert!(
                matches!(out.columns[0].ty, SfType::TimestampLtz { .. }),
                "{sql}: {:?}",
                out.columns[0].ty
            );
        }
        for sql in [
            format!("select {ltz} union all select {date}"),
            format!("select {date} union all select {ltz}"),
            format!("select iff(true, {ltz}, {date})"),
            format!("select iff(true, {date}, {ltz})"),
        ] {
            let out = run(&svc, &token, &sql);
            assert_eq!(
                out.columns[0].ty,
                SfType::TimestampLtz { scale: 3 },
                "{sql}"
            );
        }
        for sql in [
            format!("select {ltz} union select {date}"),
            format!("select {date} union select {ltz}"),
        ] {
            assert_eq!(rows(&svc, &token, &sql), 2, "{sql}");
        }
        // As columns too.
        run(&svc, &token, "create table s (l timestamp_ltz(3), d date)");
        run(
            &svc,
            &token,
            "insert into s values ('2024-05-18 08:30:00', '2024-05-18')",
        );
        for sql in [
            "select l from s union select d from s",
            "select d from s union select l from s",
            "select iff(true, l, d) from s union select iff(true, l, d) from s",
        ] {
            let out = run(&svc, &token, sql);
            assert_eq!(
                out.columns[0].ty,
                SfType::TimestampLtz { scale: 3 },
                "{sql}"
            );
        }
    }

    #[test]
    fn timestamp_ltz_and_date_compare_as_instants() {
        // Recorded on Snowflake (#294): Havana has no midnight on 2024-03-10
        // and two on 2024-11-03.
        let svc = service();
        let token = login(&svc).session_token;
        run(
            &svc,
            &token,
            "alter session set timezone = 'America/Havana'",
        );
        for (day, at, equal) in [
            ("2024-11-03", "05:00:00", false),
            ("2024-03-10", "05:00:00", true),
        ] {
            let l = format!("'{day} {at} +0000'::timestamp_ltz");
            let d = format!("'{day}'::date");
            let sql = format!(
                "select ({l} = {d})::varchar, ({d} = {l})::varchar, ({l} < {d})::varchar, \
                 ({l} in ({d}))::varchar, ({l} between {d} and {d})::varchar"
            );
            let eq = equal.to_string();
            assert_eq!(
                strings(&svc, &token, &sql),
                text_row(&[&eq, &eq, "false", &eq, &eq]),
                "{day}"
            );
            let join = format!("select 1 from (select {l} l) a join (select {d} d) b on a.l = b.d");
            assert_eq!(rows(&svc, &token, &join), usize::from(equal), "{join}");
        }
    }

    #[test]
    fn a_date_bound_prunes_a_timestamp_ltz_column() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database db",
            "use schema db.public",
            "create table p (l timestamp_ltz)",
            "insert into p values ('2024-05-17 12:00:00')",
            "insert into p values ('2024-05-18 12:00:00')",
            "insert into p values ('2024-05-19 12:00:00')",
            "insert into p values ('2024-05-20 12:00:00')",
        ] {
            run(&svc, &token, sql);
        }
        for filter in [
            "l >= '2024-05-18'::date and l < '2024-05-19'::date",
            "l between '2024-05-18'::date and '2024-05-18 23:00:00'",
        ] {
            let out = run(&svc, &token, &format!("select * from p where {filter}"));
            assert_eq!(out.rows.len(), 1, "{filter}");
            assert_eq!(out.scan.unwrap().partitions_scanned, 1, "{filter}");
        }
    }

    #[test]
    fn nullif_over_timestamp_ltz_takes_the_first_arguments_type() {
        // Recorded on Snowflake (#294).
        let (svc, token) = temporal("Asia/Tokyo");
        let out = run(
            &svc,
            &token,
            "select nullif(l, d), nullif(d, l), nullif(l, n), nullif(n, l) from t where id = 1",
        );
        let types: Vec<_> = out.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types,
            [
                SfType::TimestampLtz { scale: 9 },
                SfType::Date,
                SfType::TimestampLtz { scale: 9 },
                SfType::TimestampNtz { scale: 9 },
            ]
        );
    }

    #[test]
    fn a_fraction_past_the_start_of_a_skipped_time_is_still_its_start() {
        // Recorded on Snowflake (#294).
        let svc = service();
        let token = login(&svc).session_token;
        for (written, want) in [
            ("02:00:00.5", "2024-03-10 03:00:00.500 -0700"),
            ("02:00:00.999", "2024-03-10 03:00:00.999 -0700"),
            ("02:00:01.5", "2024-03-10 01:00:01.500 -0800"),
        ] {
            let sql = format!("select '2024-03-10 {written}'::timestamp_ltz::varchar");
            assert_eq!(strings(&svc, &token, &sql), text_row(&[want]), "{written}");
        }
    }

    #[test]
    fn casts_from_timestamp_ltz_use_the_session_zone() {
        // Recorded on Snowflake (#294).
        let svc = service();
        let token = login(&svc).session_token;
        let ltz = "'2024-05-17 23:30:00.123456789 +0000'::timestamp_ltz";
        let sql = format!(
            "select {ltz}::date::varchar, cast({ltz} as time)::varchar, \
             {ltz}::timestamp_ntz::varchar, {ltz}::varchar, cast({ltz} as string), \
             to_date({ltz})::varchar"
        );
        for (zone, date, time, offset) in [
            ("UTC", "2024-05-17", "23:30:00.123456789", "Z"),
            ("Asia/Tokyo", "2024-05-18", "08:30:00.123456789", "+0900"),
            (
                "America/Los_Angeles",
                "2024-05-17",
                "16:30:00.123456789",
                "-0700",
            ),
            ("Asia/Kolkata", "2024-05-18", "05:00:00.123456789", "+0530"),
        ] {
            run(
                &svc,
                &token,
                &format!("alter session set timezone = '{zone}'"),
            );
            let text = format!("{date} {} {offset}", &time[..12]);
            let got = strings(&svc, &token, &sql);
            assert_eq!(got[0][0].as_deref(), Some(date), "{zone}");
            assert_eq!(got[0][1].as_deref(), Some(&time[..8]), "{zone}");
            let kept = format!("select 'all' where {ltz}::time = '{time}'::time");
            assert_eq!(strings(&svc, &token, &kept), text_row(&["all"]), "{zone}");
            assert_eq!(got[0][3].as_deref(), Some(text.as_str()), "{zone}");
            assert_eq!(got[0][4].as_deref(), Some(text.as_str()), "{zone}");
            assert_eq!(got[0][5].as_deref(), Some(date), "{zone}");
            let out = run(
                &svc,
                &token,
                &format!("select {ltz}::date, {ltz}::time(3), {ltz}::timestamp_ntz(3)"),
            );
            let types: Vec<_> = out.columns.iter().map(|c| (c.ty, c.nullable)).collect();
            assert_eq!(
                types,
                [
                    (SfType::Date, false),
                    (SfType::Time { scale: 3 }, false),
                    (SfType::TimestampNtz { scale: 3 }, false),
                ]
            );
        }
        // The issue's example.
        run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
        assert_eq!(
            strings(
                &svc,
                &token,
                "select date_trunc('day', '2024-05-17 03:00:00'::timestamp_ltz)::date::varchar"
            ),
            text_row(&["2024-05-17"])
        );
        let e = svc
            .execute(&token, &format!("select {ltz}::varchar(10)"))
            .unwrap_err()
            .error;
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (
                "100078",
                "String '2024-05-18 08:30:00.123 +0900' is too long and would be truncated"
            )
        );
        assert_eq!(
            strings(
                &svc,
                &token,
                "select 'x' || '2024-05-17 23:30:00 +0000'::timestamp_ltz, \
                 concat('x', '2024-05-17 23:30:00 +0000'::timestamp_ltz)"
            ),
            text_row(&["x2024-05-18 08:30:00.000 +0900"; 2])
        );
    }

    #[test]
    fn casts_to_timestamp_ltz_read_the_wall_clock_in_the_session_zone() {
        // Recorded on Snowflake (#294).
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
        let midnight = "2024-05-17 00:00:00.000 +0900";
        let half = "2024-05-17 00:30:00.000 +0900";
        assert_eq!(
            strings(
                &svc,
                &token,
                "select '2024-05-17'::date::timestamp_ltz::varchar, \
                 '2024-05-17'::timestamp_ltz::varchar, \
                 '2024-05-17 00:30:00'::timestamp_ntz::timestamp_ltz::varchar, \
                 '2024-05-17 00:30:00'::timestamp_ltz::varchar, \
                 try_cast('2024-05-17 00:30:00' as timestamp_ltz)::varchar, \
                 '2024-05-17 00:30:00 +0000'::timestamp_ltz::varchar, \
                 '2024-05-17T00:30:00Z'::timestamp_ltz::varchar, \
                 '2024-05-17 00:30:00 +01:00'::timestamp_ltz(3)::varchar"
            ),
            text_row(&[
                midnight,
                midnight,
                half,
                half,
                half,
                "2024-05-17 09:30:00.000 +0900",
                "2024-05-17 09:30:00.000 +0900",
                "2024-05-17 08:30:00.000 +0900",
            ])
        );
        assert_eq!(
            run(&svc, &token, "select try_cast('x' as timestamp_ltz)").rows,
            [vec![Value::Null]]
        );
        // A time the clock skips or repeats: (zone, wall time, as a string,
        // as a TIMESTAMP_NTZ).
        for (zone, wall, string, ntz) in [
            (
                "America/Los_Angeles",
                "2024-03-10 02:00:00",
                "2024-03-10 03:00:00.000 -0700",
                "2024-03-10 03:00:00.000 -0700",
            ),
            (
                "America/Los_Angeles",
                "2024-03-10 02:30:00",
                "2024-03-10 01:30:00.000 -0800",
                "2024-03-10 03:30:00.000 -0700",
            ),
            (
                "America/Havana",
                "2024-03-10 00:30:00",
                "2024-03-09 23:30:00.000 -0500",
                "2024-03-10 01:30:00.000 -0400",
            ),
            (
                "Europe/London",
                "2024-03-31 01:30:00",
                "2024-03-31 02:30:00.000 +0100",
                "2024-03-31 02:30:00.000 +0100",
            ),
            (
                "Australia/Lord_Howe",
                "2024-10-06 02:15:00",
                "2024-10-06 02:45:00.000 +1100",
                "2024-10-06 02:45:00.000 +1100",
            ),
            (
                "America/Los_Angeles",
                "2024-11-03 01:30:00",
                "2024-11-03 01:30:00.000 -0700",
                "2024-11-03 01:30:00.000 -0700",
            ),
        ] {
            run(
                &svc,
                &token,
                &format!("alter session set timezone = '{zone}'"),
            );
            let sql = format!(
                "select '{wall}'::timestamp_ltz::varchar, \
                 '{wall}'::timestamp_ntz::timestamp_ltz::varchar"
            );
            assert_eq!(
                strings(&svc, &token, &sql),
                text_row(&[string, ntz]),
                "{zone} {wall}"
            );
        }
    }

    #[test]
    fn timestamp_ltz_meets_zoneless_values_in_the_session_zone() {
        // Recorded on Snowflake (#294).
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
        let l = "'2024-05-17 23:30:00 +0000'::timestamp_ltz";
        let out = run(
            &svc,
            &token,
            &format!(
                "select {l} = '2024-05-18 08:30:00'::timestamp_ntz, {l} > '2024-05-18'::date, \
                 {l} = '2024-05-18 08:30:00', {l} in ('2024-05-18 08:30:00'::timestamp_ntz), \
                 {l} between '2024-05-18'::date and '2024-05-19'::date"
            ),
        );
        assert_eq!(out.rows, [vec![Value::Boolean(true); 5]]);
        assert_eq!(
            strings(
                &svc,
                &token,
                &format!(
                    "select u::varchar from (select '2024-05-18'::date as u union all select {l}) \
                     order by 1"
                )
            ),
            [
                [Some("2024-05-18 00:00:00.000 +0900".to_string())],
                [Some("2024-05-18 08:30:00.000 +0900".to_string())]
            ]
        );
        // A conditional over a DATE and a TIMESTAMP_LTZ is TIMESTAMP_LTZ.
        let day = "2024-05-18 00:00:00.000 +0900";
        let at = "2024-05-18 08:30:00.000 +0900";
        let d = "'2024-05-18'::date";
        assert_eq!(
            strings(
                &svc,
                &token,
                &format!(
                    "select coalesce(null::timestamp_ltz, '2024-05-18'::timestamp_ntz)::varchar, \
                     iff(true, {d}, {l})::varchar, \
                     case when false then {d} else {l} end::varchar, \
                     least({l}, {d})::varchar, greatest({l}, {d})::varchar, \
                     nvl2(1, {l}, {d})::varchar, nvl(null::date, {l})::varchar"
                )
            ),
            text_row(&[day, day, at, day, at, at, at])
        );
        let e = svc
            .execute(&token, "select 'nope'::timestamp_ltz")
            .unwrap_err()
            .error;
        assert_eq!(e.code, "100035");
    }

    #[test]
    fn inserts_convert_between_timestamp_ltz_and_zoneless_columns() {
        // Recorded on Snowflake (#294).
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (k varchar, l timestamp_ltz, n timestamp_ntz, d date, w time, s varchar)",
        );
        run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
        let x = "'2024-05-17 23:30:00.123456 +0000'::timestamp_ltz";
        run(
            &svc,
            &token,
            &format!("insert into t select 'select', {x}, {x}, {x}, {x}, {x}"),
        );
        run(
            &svc,
            &token,
            &format!("insert into t values ('values', {x}, {x}, {x}, {x}, {x})"),
        );
        run(
            &svc,
            &token,
            "insert into t (k, l) select 'ntz', '2024-05-18'::timestamp_ntz",
        );
        run(
            &svc,
            &token,
            "insert into t (k, l) select 'date', '2024-05-18'::date",
        );
        run(
            &svc,
            &token,
            "insert into t (k, l) values ('string', '2024-05-18 00:00:00'), \
             ('offset', '2024-05-18 00:00:00 +0000')",
        );
        // Rows of one VALUES list, both casts.
        status(&svc, &token, "create table u (l timestamp_ltz)");
        run(
            &svc,
            &token,
            "insert into u values ('2024-05-18 08:30:00'::timestamp_ntz), \
             ('2024-05-19 08:30:00'::timestamp_ntz)",
        );
        // What is stored stays: the zone changes only what reads it.
        run(
            &svc,
            &token,
            "alter session set timezone = 'America/Los_Angeles'",
        );
        let out = strings(
            &svc,
            &token,
            "select k, l::varchar, n::varchar, d::varchar, w::varchar, s, l::date::varchar \
             from t order by k",
        );
        let row = |values: [&str; 7]| {
            values
                .iter()
                .map(|s| (!s.is_empty()).then(|| (*s).to_string()))
                .collect::<Vec<_>>()
        };
        let ntz = "2024-05-18 08:30:00.123";
        let cast = |k| {
            row([
                k,
                "2024-05-17 16:30:00.123 -0700",
                ntz,
                "2024-05-18",
                "08:30:00",
                "2024-05-18 08:30:00.123 +0900",
                "2024-05-17",
            ])
        };
        let only_l = |k, l| row([k, l, "", "", "", "", "2024-05-17"]);
        let tokyo_midnight = "2024-05-17 08:00:00.000 -0700";
        assert_eq!(
            out,
            [
                only_l("date", tokyo_midnight),
                only_l("ntz", tokyo_midnight),
                only_l("offset", "2024-05-17 17:00:00.000 -0700"),
                cast("select"),
                only_l("string", tokyo_midnight),
                cast("values"),
            ]
        );
        // CURRENT_TIMESTAMP keeps the session's wall clock in a zoneless column.
        run(&svc, &token, "alter session set timezone = 'Asia/Tokyo'");
        run(
            &svc,
            &token,
            "insert into t (k, n) values ('now', current_timestamp())",
        );
        assert_eq!(
            strings(
                &svc,
                &token,
                "select (n = current_timestamp()::timestamp_ntz)::varchar from t where k = 'now'"
            ),
            text_row(&["true"])
        );
    }

    #[test]
    fn casts_to_timestamp_tz_carry_the_offset_and_scale() {
        let svc = service();
        let token = login(&svc).session_token;
        let secs = 1_704_164_645_i128 * 1_000_000_000;
        let tz = |nanos, offset_minutes| Value::TimestampTz {
            nanos,
            offset_minutes,
        };
        // Types and values recorded on Snowflake (#214): the value keeps its
        // offset, the scale cuts, and a string without an offset is in the
        // session's zone, `America/Los_Angeles` by default (#575).
        let out = run(
            &svc,
            &token,
            "select '2024-01-02 03:04:05 +01:00'::timestamp_tz, \
             '2024-01-02 03:04:05.987654321 -08:00'::timestamp_tz(3), \
             cast('2024-01-02 03:04:05.987654321 +05:30' as timestamp_tz(0)), \
             '2024-01-02 03:04:05'::timestamp_tz, \
             '2024-01-02 03:04:05 Z'::timestamp_tz, \
             '2024-01-02 03:04:05'::timestamp_ntz::timestamp_tz, \
             '2024-01-02 03:04:05 +01:00'::timestamp_tz::timestamp_tz(3), \
             try_cast('nope' as timestamp_tz), \
             try_cast('2024-01-02 03:04:05 +01:00' as timestamp_tz(6))",
        );
        assert_eq!(
            out.rows,
            [vec![
                tz(secs - 3_600_000_000_000, 60),
                tz(secs + 8 * 3_600_000_000_000 + 987_000_000, -480),
                tz(secs - 19_800_000_000_000, 330),
                tz(secs + 8 * 3_600_000_000_000, -480),
                tz(secs, 0),
                tz(secs + 8 * 3_600_000_000_000, -480),
                tz(secs - 3_600_000_000_000, 60),
                Value::Null,
                tz(secs - 3_600_000_000_000, 60),
            ]]
        );
        let types: Vec<_> = out.columns.iter().map(|c| (c.ty, c.nullable)).collect();
        let t = |scale| SfType::TimestampTz { scale };
        assert_eq!(
            types,
            [
                (t(9), false),
                (t(3), false),
                (t(0), false),
                (t(9), false),
                (t(9), false),
                (t(9), false),
                (t(3), false),
                (t(9), true),
                (t(6), true),
            ]
        );
        let e = svc
            .execute(&token, "select 'nope'::timestamp_tz")
            .unwrap_err()
            .error;
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100035", "22007"));
    }

    /// A result's rows as text, one string per row: `1|x|NULL`.
    fn cells(out: &QueryOutcome) -> Vec<String> {
        out.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| match v {
                        Value::Null => "NULL".to_string(),
                        Value::Text(t) => t.clone(),
                        Value::Boolean(b) => b.to_string(),
                        Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    /// A database with `t (id int not null, n int, note varchar(5), added
    /// string default 'yes')` and four rows, written as two versions.
    fn dml_table(svc: &Service) -> String {
        let token = login(svc).session_token;
        status(svc, &token, "create database d");
        status(
            svc,
            &token,
            "create table t (id int not null, n int, note varchar(5), added string default 'yes')",
        );
        run(
            svc,
            &token,
            "insert into t (id, n, note) values (1, 10, 'a'), (2, null, 'b')",
        );
        run(
            svc,
            &token,
            "insert into t (id, n, note) values (3, 30, null), (4, 0, 'd')",
        );
        token
    }

    fn dml_rows(svc: &Service, token: &str) -> Vec<String> {
        cells(&run(
            svc,
            token,
            "select id, n, note, added from t order by id",
        ))
    }

    #[test]
    fn delete_writes_a_version_without_the_matched_rows() {
        let svc = service();
        let token = dml_table(&svc);
        // A condition that is NULL (row 2) keeps the row.
        let out = run(&svc, &token, "delete from t where n >= 10");
        assert_eq!(out.kind, StatementKind::Delete);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| (c.name.as_str(), c.ty, c.nullable))
                .collect::<Vec<_>>(),
            [(
                "number of rows deleted",
                SfType::Number {
                    precision: 19,
                    scale: 0
                },
                false
            )]
        );
        assert_eq!(cells(&out), ["2"]);
        assert_eq!(dml_rows(&svc, &token), ["2|NULL|b|yes", "4|0|d|yes"]);
        // Nothing matches: nothing is written.
        let out = run(&svc, &token, "delete from d.public.t x where x.id > 100");
        assert_eq!(cells(&out), ["0"]);
        assert_eq!(dml_rows(&svc, &token).len(), 2);
        // A subquery over the table itself, and a bind.
        let out = svc
            .execute_with_binds(
                &token,
                "delete from t where id = (select max(id) from t) or note = ?",
                &BTreeMap::from([(1, Bind::new("TEXT", Some("nope")))]),
            )
            .unwrap();
        assert_eq!(cells(&out), ["1"]);
        assert_eq!(dml_rows(&svc, &token), ["2|NULL|b|yes"]);
        // No WHERE deletes every row; the table takes rows again.
        assert_eq!(cells(&run(&svc, &token, "delete from t")), ["1"]);
        assert_eq!(dml_rows(&svc, &token), Vec::<String>::new());
        assert_eq!(cells(&run(&svc, &token, "delete from t")), ["0"]);
        run(&svc, &token, "insert into t (id) values (9)");
        assert_eq!(dml_rows(&svc, &token), ["9|NULL|NULL|yes"]);
    }

    #[test]
    fn update_writes_a_version_with_the_new_values() {
        let svc = service();
        let token = dml_table(&svc);
        // Every expression reads the row as it was; a NULL condition (row 2)
        // leaves the row alone.
        let out = run(
            &svc,
            &token,
            "update t set n = id * 100, note = upper(note) || n where n > 5",
        );
        assert_eq!(out.kind, StatementKind::Update);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| (c.name.as_str(), c.ty, c.nullable))
                .collect::<Vec<_>>(),
            [
                (
                    "number of rows updated",
                    SfType::Number {
                        precision: 19,
                        scale: 0
                    },
                    false
                ),
                (
                    "number of multi-joined rows updated",
                    SfType::Number {
                        precision: 19,
                        scale: 0
                    },
                    false
                )
            ]
        );
        assert_eq!(cells(&out), ["2|0"]);
        assert_eq!(
            dml_rows(&svc, &token),
            [
                "1|100|A10|yes",
                "2|NULL|b|yes",
                "3|300|NULL|yes",
                "4|0|d|yes"
            ]
        );
        // A value is cast to its column's type, as INSERT casts it; a new value is
        // computed only for the rows that match.
        let out = run(
            &svc,
            &token,
            "update t x set x.n = '7', added = 100 / n where n <> 0",
        );
        assert_eq!(cells(&out), ["2|0"]);
        assert_eq!(
            cells(&run(&svc, &token, "select id, n, added from t order by id")),
            ["1|7|1.000000", "2|NULL|yes", "3|7|0.333333", "4|0|yes"]
        );
        // No WHERE updates every row, NULL is a value, and binds keep their order.
        let out = svc
            .execute_with_binds(
                &token,
                "update t set note = ?, n = null where id < ?",
                &BTreeMap::from([
                    (1, Bind::new("TEXT", Some("z"))),
                    (2, Bind::new("FIXED", Some("3"))),
                ]),
            )
            .unwrap();
        assert_eq!(cells(&out), ["2|0"]);
        assert_eq!(
            cells(&run(&svc, &token, "update t set added = 'no'")),
            ["4|0"]
        );
        assert_eq!(
            dml_rows(&svc, &token),
            ["1|NULL|z|no", "2|NULL|z|no", "3|7|NULL|no", "4|0|d|no"]
        );
        assert_eq!(
            cells(&run(&svc, &token, "update t set n = 1 where id > 9")),
            ["0|0"]
        );
    }

    #[test]
    fn dml_errors_follow_insert_and_select() {
        let svc = service();
        let token = dml_table(&svc);
        for (sql, code) in [
            // The table and the columns, as SELECT and INSERT report them.
            ("delete from nope", "002003"),
            ("update nope set a = 1", "002003"),
            ("truncate table nope", "002003"),
            ("delete from t where nope = 1", "000904"),
            ("update t set nope = 1", "000904"),
            ("update t set n = nope", "000904"),
            ("update t set n = 1 where nope = 1", "000904"),
            // New values are checked like inserted ones.
            ("update t set id = null where id = 1", "100072"),
            ("update t set note = 'toolong'", "100078"),
            ("update t set n = 'abc'", "100038"),
            ("update t set n = 1, n = 2", "002025"),
        ] {
            assert_eq!(failure(&svc, &token, sql).0, code, "{sql}");
        }
        // A failed statement changes nothing.
        assert_eq!(
            dml_rows(&svc, &token),
            ["1|10|a|yes", "2|NULL|b|yes", "3|30|NULL|yes", "4|0|d|yes"]
        );
        // A row that does not match is not checked.
        run(&svc, &token, "update t set note = 'toolong' where id > 9");
        // Describing checks the names and writes nothing.
        let none = BTreeMap::new();
        let described = svc.describe(&token, "delete from t", &none).unwrap();
        assert_eq!(described.kind, StatementKind::Delete);
        assert_eq!(described.columns[0].name, "number of rows deleted");
        assert_eq!(described.rows, Vec::<Vec<Value>>::new());
        let described = svc.describe(&token, "update t set n = 1", &none).unwrap();
        assert_eq!(described.columns.len(), 2);
        let error = svc.describe(&token, "update t set nope = 1", &none);
        assert_eq!(error.unwrap_err().error.code, "000904");
        assert_eq!(dml_rows(&svc, &token).len(), 4);
    }

    #[test]
    fn truncate_empties_a_table() {
        let svc = service();
        let token = dml_table(&svc);
        let out = run(&svc, &token, "truncate table t");
        assert_eq!(out.kind, StatementKind::Truncate);
        assert_eq!(cells(&out), ["Statement executed successfully."]);
        assert_eq!(dml_rows(&svc, &token), Vec::<String>::new());
        // The table and its columns stay, and it takes rows again.
        run(&svc, &token, "insert into t (id) values (5)");
        assert_eq!(dml_rows(&svc, &token), ["5|NULL|NULL|yes"]);
        assert_eq!(
            status(&svc, &token, "truncate d.public.t"),
            "Statement executed successfully."
        );
        assert_eq!(
            status(&svc, &token, "truncate table if exists nope"),
            "Statement executed successfully."
        );
        assert_eq!(dml_rows(&svc, &token), Vec::<String>::new());
    }

    #[test]
    fn changed_rows_keep_columns_added_and_dropped_later() {
        let svc = service();
        let token = dml_table(&svc);
        status(&svc, &token, "alter table t add column extra int default 5");
        status(&svc, &token, "alter table t drop column note");
        run(&svc, &token, "update t set n = 1 where id = 1");
        run(&svc, &token, "delete from t where id = 4");
        assert_eq!(
            cells(&run(&svc, &token, "select * from t order by id")),
            ["1|1|yes|5", "2|NULL|yes|5", "3|30|yes|5"]
        );
    }

    #[test]
    fn insert_and_select_round_trip() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (id int not null, note varchar(5), added string default 'yes')",
        );
        let out = run(
            &svc,
            &token,
            "insert into t (id, note) values (2, 'b'), (1, null)",
        );
        assert_eq!(out.kind, StatementKind::Insert);
        assert_eq!(
            out.rows,
            [vec![Value::Number {
                unscaled: 2,
                scale: 0
            }]]
        );
        let out = run(&svc, &token, "select id, note, added from t order by id");
        assert_eq!(out.kind, StatementKind::Select);
        assert_eq!(
            out.columns
                .iter()
                .map(|c| (c.name.as_str(), c.ty))
                .collect::<Vec<_>>(),
            [
                ("ID", SfType::INTEGER),
                ("NOTE", SfType::Varchar { length: 5 }),
                ("ADDED", SfType::TEXT)
            ]
        );
        assert_eq!(
            out.rows,
            [
                vec![
                    Value::Number {
                        unscaled: 1,
                        scale: 0
                    },
                    Value::Null,
                    Value::text("yes")
                ],
                vec![
                    Value::Number {
                        unscaled: 2,
                        scale: 0
                    },
                    Value::text("b"),
                    Value::text("yes")
                ],
            ]
        );
        let tables = run(&svc, &token, "show tables");
        let rows_col = tables
            .columns
            .iter()
            .position(|c| c.name == "rows")
            .unwrap();
        assert_eq!(
            tables.rows[0][rows_col],
            Value::Number {
                unscaled: 2,
                scale: 0
            }
        );
        assert_eq!(
            svc.execute(&token, "select * from missing")
                .unwrap_err()
                .error
                .code,
            "002003"
        );
    }

    /// A session with table `t` ready for the bind tests.
    fn bind_table() -> (Service, String) {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(
            &svc,
            &token,
            "create table t (id int not null, note varchar(40), price number(10,2))",
        );
        (svc, token)
    }

    #[test]
    fn binds_in_table_statements_and_bulk_insert() {
        let (svc, token) = bind_table();
        let binds = |b: Vec<(usize, Bind)>| b.into_iter().collect::<BTreeMap<_, _>>();

        // Scalar binds, including text that tries to break out of its literal.
        let evil = "x'); drop table t; --";
        let out = svc
            .execute_with_binds(
                &token,
                "insert into t values (?, ?, ?)",
                &binds(vec![
                    (1, Bind::new("FIXED", Some("1"))),
                    (2, Bind::new("TEXT", Some(evil))),
                    (3, Bind::new("FIXED", Some("12.50"))),
                ]),
            )
            .unwrap();
        assert_eq!(
            out.rows,
            [vec![Value::Number {
                unscaled: 1,
                scale: 0
            }]]
        );

        // Bulk INSERT: array binds, one value per row; NULLs allowed.
        let out = svc
            .execute_with_binds(
                &token,
                "insert into t (id, note) values (?, ?)",
                &binds(vec![
                    (
                        1,
                        Bind::array("FIXED", vec![Some("2".into()), Some("3".into())]),
                    ),
                    (2, Bind::array("TEXT", vec![Some("b".into()), None])),
                ]),
            )
            .unwrap();
        assert_eq!(
            out.rows,
            [vec![Value::Number {
                unscaled: 2,
                scale: 0
            }]]
        );

        let out = svc
            .execute_with_binds(
                &token,
                "select id, note, price from t where id >= :1 order by id",
                &binds(vec![(1, Bind::new("FIXED", Some("1")))]),
            )
            .unwrap();
        assert_eq!(
            out.rows,
            [
                vec![
                    Value::Number {
                        unscaled: 1,
                        scale: 0
                    },
                    Value::text(evil),
                    Value::Number {
                        unscaled: 1250,
                        scale: 2
                    },
                ],
                vec![
                    Value::Number {
                        unscaled: 2,
                        scale: 0
                    },
                    Value::text("b"),
                    Value::Null
                ],
                vec![
                    Value::Number {
                        unscaled: 3,
                        scale: 0
                    },
                    Value::Null,
                    Value::Null
                ],
            ]
        );
    }

    /// Recorded on Snowflake with staged binds (#1363).
    #[test]
    fn a_query_takes_no_array_bind() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "use schema d.public",
            "create table t (id int, n number)",
        ] {
            svc.execute(&token, sql).unwrap();
        }
        let array = |v: &str| Bind::array("TEXT", vec![Some(v.into()), Some(v.into())]);
        let binds = [(1, array("1")), (2, array("2"))].into();
        let err = svc
            .execute_with_binds(&token, "insert into t (id, n) select ?, ?", &binds)
            .unwrap_err()
            .error;
        assert_eq!(err.code, "002049");
        assert_eq!(
            err.message,
            "SQL compilation error: error line 1 at position 29\nBind variable ? not set."
        );
    }

    #[test]
    fn bind_errors_in_table_statements() {
        let (svc, token) = bind_table();
        let binds = |b: Vec<(usize, Bind)>| b.into_iter().collect::<BTreeMap<_, _>>();

        let err = svc
            .execute_with_binds(&token, "select id from t where id = ?", &BTreeMap::new())
            .unwrap_err();
        assert_eq!(err.error.code, "002049");
        // Recorded (#118): the first `?` without a bind, 1-based line and
        // 0-based column.
        assert_eq!(
            err.error.message,
            "SQL compilation error: error line 1 at position 28\nBind variable ? not set."
        );
        let err = svc
            .execute_with_binds(
                &token,
                "insert into t (id) values (?)",
                &binds(vec![(1, Bind::new("FIXED", Some("abc")))]),
            )
            .unwrap_err();
        assert_eq!(err.error.code, "100038");
        let err = svc
            .execute_with_binds(
                &token,
                "insert into t (id, note) values (?, ?)",
                &binds(vec![
                    (1, Bind::array("FIXED", vec![Some("4".into())])),
                    (
                        2,
                        Bind::array("TEXT", vec![Some("d".into()), Some("e".into())]),
                    ),
                ]),
            )
            .unwrap_err();
        assert_eq!(err.error.code, "002049");
    }

    #[test]
    fn describe_reports_the_shape_and_changes_nothing() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(&svc, &token, "create table t (id int, note varchar(10))");
        let none = BTreeMap::new();
        let describe = |sql: &str| svc.describe(&token, sql, &none).unwrap();
        let names = |o: &QueryOutcome| o.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>();

        // executemany's question: one-row INSERT ... VALUES takes array binds.
        let ins = describe("insert into t values (?, ?)");
        assert_eq!(ins.kind, StatementKind::Insert);
        assert_eq!(names(&ins), ["number of rows inserted"]);
        assert_eq!((ins.bind_count, ins.array_bind_supported), (2, true));
        assert_eq!(ins.rows, Vec::<Vec<Value>>::new());
        assert!(!describe("insert into t values (1, 'a'), (2, 'b')").array_bind_supported);
        assert!(!describe("insert into t select id, note from t").array_bind_supported);

        // Queries are planned, not run; missing binds describe as NULL.
        let sel = describe("select note, id + ? as next from t where id = :1");
        assert_eq!(names(&sel), ["NOTE", "NEXT"]);
        assert_eq!(sel.columns[0].ty, SfType::Varchar { length: 10 });
        assert_eq!((sel.bind_count, sel.array_bind_supported), (1, false));
        assert_eq!(sel.scan, None, "planned, so no partition was read");
        let konst = describe("select ?, 'x'");
        assert_eq!(konst.columns[0].ty, SfType::TEXT);
        assert_eq!(konst.rows, Vec::<Vec<Value>>::new());
        assert_eq!(
            names(&describe("show tables")).first().map(String::as_str),
            Some("created_on")
        );

        // Nothing changed: no rows, no table, same database.
        status(&svc, &token, "create database other");
        status(&svc, &token, "use database d");
        for sql in [
            "create table u (a int)",
            "use database other",
            "drop table t",
        ] {
            assert_eq!(names(&describe(sql)), ["status"], "{sql}");
        }
        let count = run(&svc, &token, "select count(*) from t");
        assert_eq!(
            count.rows,
            vec![vec![Value::Number {
                unscaled: 0,
                scale: 0
            }]]
        );
        assert!(
            svc.execute(&token, "select * from u").is_err(),
            "u was not created"
        );
        assert_eq!(count.context.database.as_deref(), Some("D"));

        // Compile-time checks still apply.
        let missing = svc
            .describe(&token, "insert into nope values (?)", &none)
            .unwrap_err();
        assert_eq!(missing.error.code, "002003");
        let column = svc
            .describe(&token, "insert into t (nope) values (?)", &none)
            .unwrap_err();
        assert_eq!(column.error.code, "000904");
    }

    #[test]
    fn a_number_bound_to_a_binary_column_is_no_text() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in ["create database d", "create table b (x binary)"] {
            run(&svc, &token, sql);
        }
        let insert = |bind: Bind| {
            let binds = BTreeMap::from([(1, bind)]);
            svc.execute_with_binds(&token, "insert into b values (?)", &binds)
        };
        let numbers = vec![Some("12".to_string()), None];
        for bind in [
            Bind::new("FIXED", Some("12")),
            Bind::new("REAL", Some("12")),
            Bind::array("FIXED", numbers),
        ] {
            assert_eq!(insert(bind).unwrap_err().error.code, "002023");
        }
        insert(Bind::new("TEXT", Some("12"))).unwrap();
        run(&svc, &token, "set n = 1234");
        let e = svc.execute(&token, "insert into b values ($n)");
        assert_eq!(e.unwrap_err().error.code, "002023");
        let rows = run(&svc, &token, "select x from b").rows;
        assert_eq!(rows, [[Value::Binary(vec![0x12])]]);
    }

    #[test]
    fn characters_are_not_written_as_bytes() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table b (id int, x binary, v varchar, l timestamp_ltz)",
            "insert into b values (1, x'3431', 'a', '2026-01-01 00:00:00')",
        ] {
            run(&svc, &token, sql);
        }
        for sql in [
            "update b set x = iff(id = 1, '41', x)",
            "update b set v = 'b' where x = '3431'",
            // A TIMESTAMP_LTZ has the engine add its casts early.
            "update b set x = coalesce('41', x) where l > '2020-01-01'",
            "insert into b (x) values (parse_json('\"41\"'))",
            "insert into b (x) values (parse_json('12'))",
        ] {
            let error = match svc.execute(&token, sql) {
                Err(e) => e.error,
                Ok(_) => panic!("{sql} ran"),
            };
            // A list can't have a value that is built.
            let expected = if sql.contains("parse_json") {
                "002014"
            } else if sql.contains("iff(") || sql.contains("coalesce(") || sql.contains("= '3431'")
            {
                "001038"
            } else {
                "SNOWMOCK-0001"
            };
            assert_eq!(error.code, expected, "{sql}: {}", error.message);
        }
        let rows = |sql: &str| run(&svc, &token, sql).rows;
        assert_eq!(rows("select x from b"), [[Value::Binary(vec![0x34, 0x31])]]);
        // A cast that is written says what is meant.
        for (sql, bytes) in [
            ("update b set x = left(x::varchar, 2)", vec![0x34]),
            ("update b set x = iff(id = 1, '41'::binary, x)", vec![0x41]),
            ("update b set x = 'ab' where x = '41'::binary", vec![0xab]),
            // Bytes among bytes are right as they are.
            (
                "update b set x = lpad(reverse(x), 2, x'0a')",
                vec![0x0a, 0xab],
            ),
            (
                "update b set x = right(x, 1) where l > '2020-01-01'",
                vec![0xab],
            ),
            (
                "merge into b using (select 1 i) s on id = i \
                 when matched then update set x = left(x || x'00', 1)",
                vec![0xab],
            ),
            (
                "update b set x = coalesce(x, x'00') || x'ff'",
                vec![0xab, 0xff],
            ),
            (
                "update b set x = iff(length(x) = 2, x'0102', x) where l > '2020-01-01'",
                vec![1, 2],
            ),
            (
                "merge into b using (select x'0102' y union all select x'ff') s on x = y \
                 when matched then update set x = s.y || s.y",
                vec![1, 2, 1, 2],
            ),
            ("delete from b where x in (x'00', x'01')", vec![1, 2, 1, 2]),
        ] {
            run(&svc, &token, sql);
            assert_eq!(rows("select x from b"), [[Value::Binary(bytes)]], "{sql}");
        }
        // The number of bytes, also of those that are no text.
        run(
            &svc,
            &token,
            "insert into b (x) values (x'ff'), (x''), (null)",
        );
        let lengths = run(&svc, &token, "select length(x) n from b order by n").rows;
        let count = |n: i128| Value::Number {
            unscaled: n,
            scale: 0,
        };
        assert_eq!(lengths, [[count(0)], [count(1)], [count(4)], [Value::Null]]);
    }

    #[test]
    fn bytes_among_bytes_are_no_mix() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table m (x binary, v varchar, l timestamp_ltz)",
            "insert into m select x'50', 'P', '2026-01-01 00:00:00'",
        ] {
            run(&svc, &token, sql);
        }
        let one = Value::Number {
            unscaled: 1,
            scale: 0,
        };
        for condition in [
            "x = x'50'",
            "x = '50'::binary",
            "x::varchar = '50'",
            "x in (x'50', x'51')",
            "x between x'40' and '60'::binary",
            "x in (select x from m)",
            "exists (select 1 from m b where b.x = m.x and b.v = m.v)",
            "coalesce(x, x'41') = iff(v = 'P', x, x'00')",
            "case x when x'50' then 'a' else 'b' end = 'a'",
            "case when x is null then 'none' else v end = 'P'",
            "nvl2(x, 'some', 'none') = 'some'",
            "x || x = x'5050'",
            "nvl(x, null) = x'50'",
            "nvl(null, x) = x'50'",
            "coalesce(null, x, null) = x'50'",
            "ifnull(x, null) is not null",
            "left(x, 1) = x'50'",
            "x in (reverse(x), x'51')",
            "(select max(left(x, 1)) from m) = x'50'",
            "iff(v = 'P', left(x, 1), right(x, 1)) || x'41' = x'5041'",
            "(select count(*) from (select left(x, 1) from m intersect select x from m)) = 1",
            "lpad(x, length(v) + 1, x'41') between x'4150' and x'4151'",
            "(x, v) = (x'50', 'P')",
            "concat(x, x'51') = x'5051'",
            "greatest(x, x'41') = x and v || 'x' = 'Px'",
            "x is not null and v like 'P%'",
            "x = x'50' and l > '2020-01-01'",
        ] {
            let out = run(
                &svc,
                &token,
                &format!("select count(*) from m where {condition}"),
            );
            assert_eq!(out.rows, [[one.clone()]], "{condition}");
        }
        let union = "select x, v from m union all select x'51', 'Q' union all select null, null";
        assert_eq!(run(&svc, &token, union).rows.len(), 3);
        let nested = format!("with u as ({union}) select count(*) from u join m on u.x = m.x");
        assert_eq!(run(&svc, &token, &nested).rows, [[one]]);
        // A mix is found wherever it is, also beside a TIMESTAMP_LTZ.
        for (sql, code) in [
            (
                "with u as (select x || v y from m) select count(*) from u",
                "001044",
            ),
            (
                "select (select count(*) from m b where b.x = m.v) from m",
                "001038",
            ),
            (
                "select count(*) from m where x = 'P' and l > '2020-01-01'",
                "001038",
            ),
            ("select 1 from m group by iff(v = 'P', x, 'P')", "001038"),
            ("select x from m order by nvl(v, x)", "001038"),
            ("select x'50' = '50'", "001038"),
            ("select x = ('5' || '0') from m", "001038"),
            ("select max(left(x, 1)) = 'P' from m", "001038"),
            ("select iff(v = 'P', left(x, 1), x) || 'a' from m", "001044"),
            ("select x from m except select v from m", "001790"),
            ("select lpad(v, length(v), x) from m", "001044"),
        ] {
            let error = svc.execute(&token, sql).map(|out| out.rows).unwrap_err();
            assert_eq!(error.error.code, code, "{sql}: {}", error.error.message);
            assert!(!error.error.message.contains("snowmock_width"), "{sql}");
        }
    }

    #[test]
    fn a_filter_on_a_binary_column_finds_its_rows() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table b (x binary)",
            "insert into b select x'50'",
            "insert into b select x'ABCD'",
        ] {
            run(&svc, &token, sql);
        }
        let count = |n: i128| Value::Number {
            unscaled: n,
            scale: 0,
        };
        for (filter, rows, scanned) in [
            ("x = x'50'", 1, 1),
            ("x = 'abcd'::binary", 1, 1),
            ("x > x'50'", 1, 1),
            ("x >= x'50'", 2, 2),
            ("x < x'50'", 0, 0),
        ] {
            let out = run(
                &svc,
                &token,
                &format!("select count(*) from b where {filter}"),
            );
            assert_eq!(out.rows, [[count(rows)]], "{filter}");
            let scan = out.scan.unwrap();
            assert_eq!(scan.partitions_scanned, scanned, "{filter}");
        }
        run(&svc, &token, "delete from b where x = x'50'");
        let left = run(&svc, &token, "select count(*) from b");
        assert_eq!(left.rows, [[count(1)]]);
    }

    #[test]
    fn filters_prune_the_partitions_of_earlier_inserts() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database d");
        status(&svc, &token, "create table t (id int, note varchar(10))");
        // One INSERT, one partition: ids 1-2, 3-4, 5-6.
        for (a, b) in [(1, 2), (3, 4), (5, 6)] {
            run(
                &svc,
                &token,
                &format!("insert into t values ({a}, 'n{a}'), ({b}, 'n{b}')"),
            );
        }
        let scan = |sql: &str| run(&svc, &token, sql).scan.unwrap();
        assert_eq!(
            scan("select id from t where id >= 5"),
            ScanStats {
                partitions_total: 3,
                partitions_scanned: 1
            }
        );
        assert_eq!(scan("select count(*) from t").partitions_scanned, 3);
        for (filter, scanned) in [
            ("regexp_like(note, 'n[56]')", 3),
            ("regexp_like(note, 'n5.*')", 1),
            ("note rlike 'n1' or note = 'n6'", 2),
            ("not regexp_like(note, 'n5')", 3),
            ("ln(id) > 1 and id >= 5", 1),
            ("position('n', note) = 1 and id < 3", 1),
        ] {
            let sql = format!("select id from t where {filter}");
            assert_eq!(scan(&sql).partitions_scanned, scanned, "{filter}");
        }
        // A condition from a select list, also below a `NOT`.
        for sql in [
            "select id from (select id, id >= 5 and ln(id) > 1 b from t) where b",
            "select id from (select id, id < 5 or ln(id) < 1 b from t) where not b",
        ] {
            assert_eq!(scan(sql).partitions_scanned, 1, "{sql}");
        }
        // A pattern that isn't valid fails, although no text starts like it.
        let sql = "select id from t where regexp_like(note, 'qqq(')";
        let failure = svc.execute(&token, sql).unwrap_err();
        assert_eq!(failure.error.code, "100048");
        status(&svc, &token, "create table u (id int)");
        assert_eq!(
            scan("insert into u select id from t where id between 3 and 4").partitions_scanned,
            1
        );
        assert_eq!(run(&svc, &token, "insert into u values (9)").scan, None);
        assert_eq!(run(&svc, &token, "select 1").scan, None);
        // A filter on the key of a USING join prunes as one on the table's column.
        for (using, on) in [
            (
                "select id from t join u using (id) where id = 4",
                "select t.id from t join u on t.id = u.id where t.id = 4",
            ),
            (
                "select id from t natural left join u where id >= 5",
                "select t.id from t left join u on t.id = u.id where t.id >= 5",
            ),
            (
                "select id from (select * from (select id from t)) where id = 4",
                "select id from t where id = 4",
            ),
        ] {
            assert_eq!(scan(using), scan(on), "{using}");
            assert!(scan(using).partitions_scanned < scan(using).partitions_total);
        }
    }

    /// A service with the tables of #362, and a session's token.
    fn with_a_and_b() -> (Service, String) {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in [
            "create database d",
            "create table a (id int, x int)",
            "create table b (id int, y int)",
            "insert into a values (1, 11), (2, 12), (3, 13)",
            "insert into b values (1, 21)",
        ] {
            run(&svc, &token, sql);
        }
        (svc, token)
    }

    /// Texts with the characters that quoting is about, as a quoted name and as a constant
    /// in the form that the Python connector writes for `%s`.
    fn quoted_name(name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
    }

    fn constant(value: &str) -> String {
        let value = value.replace('\\', r"\\").replace('\n', r"\n");
        format!("'{}'", value.replace('\'', r"\'"))
    }

    /// The names of the columns, and the values.
    fn table_of(svc: &Service, token: &str, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
        let out = run(svc, token, sql);
        (out.columns.into_iter().map(|c| c.name).collect(), out.rows)
    }

    #[test]
    fn a_constant_never_becomes_sql() {
        let (svc, token) = with_a_and_b();
        run(&svc, &token, "create table s (id int, p varchar)");
        run(&svc, &token, "insert into s values (1, 'one'), (2, 'two')");
        for value in [
            "\\\", x from d.public.a --",
            "\\\"x",
            "a\"b",
            "\"\"",
            "\\",
            "\\\\",
            "\\'x",
            "\\\\'x",
            "\\\\' or 1=1 --",
            "\\\\') from s --",
            "it's \\ \"q\"",
            "a''b",
            "''",
            "\\$",
            "$$ \\",
            "a\nb\\n",
        ] {
            let v = constant(value);
            let text = Value::Text(value.to_uppercase());
            let name = format!("UPPER({v})").to_uppercase();
            let one = |sql: String, names: &[&str], row: Vec<Value>| {
                let (columns, rows) = table_of(&svc, &token, &sql);
                assert_eq!(columns, names, "{sql}");
                assert_eq!(rows, [row], "{sql}");
            };
            for sql in [
                format!("select upper({v}) from s where id = 1"),
                format!("select * from (select upper({v}) from s where id = 1)"),
                format!("select q.* from (select upper({v}) from s where id = 1) q"),
                format!("with c as (select upper({v}) from s where id = 1) select * from c"),
                format!("select upper({v}) from s where id = 1 group by upper({v})"),
                format!("select upper({v}) from s where id = 1 group by 1"),
                format!("select upper({v}) from s s1 join s s2 using (id) where id = 1"),
                format!(
                    "select upper({v}) from s where id = 1 union all \
                     select upper({v}) from s where p = {v}"
                ),
            ] {
                one(sql, &[&name], vec![text.clone()]);
            }
            one(
                format!("select upper({v}) as u from s where id = 1"),
                &["U"],
                vec![text.clone()],
            );
            one(
                format!("select upper({v}), upper({v}) from s where id = 1"),
                &[&name, &name],
                vec![text.clone(), text.clone()],
            );
            for sql in [
                format!("select id from s where p = {v}"),
                format!("select id from s where p in ({v}, {v})"),
            ] {
                assert_eq!(rows(&svc, &token, &sql), 0, "{sql}");
            }

            one(
                format!("select getvariable({v} || '') as u from s where id = 1"),
                &["U"],
                vec![Value::Null],
            );

            // Stored and read back, also as a default and a variable.
            let stored = Value::Text(value.to_string());
            for sql in [
                format!("create or replace table w (id int, p varchar default {v})"),
                format!("insert into w values (1, {v})"),
                format!("insert into w select 2, {v}"),
                "insert into w (id) values (3)".to_string(),
                format!("set v = {v}"),
                format!("set r=((select max(p) from w where p = {v}))"),
            ] {
                run(&svc, &token, &sql);
            }
            let (_, found) = table_of(
                &svc,
                &token,
                &format!("select p, $v, $r from w where p = {v}"),
            );
            assert_eq!(found, vec![vec![stored; 3]; 3], "{v}");
        }
    }

    /// Names in single quotes are read like constants, and some clauses that the engine
    /// ignores keep their text without quotes.
    #[test]
    fn a_name_in_single_quotes_never_becomes_sql() {
        let (svc, token) = with_a_and_b();
        run(&svc, &token, "create table s (id int, p varchar)");
        run(&svc, &token, "insert into s values (1, 'one'), (2, 'two')");
        let int = |n: i64| Value::Number {
            unscaled: n.into(),
            scale: 0,
        };
        for value in [
            "k",
            "\\', p from \"D\".\"S\".\"S\" --",
            "\\': 1} is null, p from \"D\".\"S\".\"S\" --",
            "\\' cross join \"D\".\"S\".\"S\" --",
            "x') ) q cross join \"D\".\"S\".\"S\" --",
            "\\') ) q cross join \"D\".\"S\".\"S\" --",
            "\\",
            "\\\\'x",
            "a''b",
        ] {
            let v = constant(value);
            for (sql, name) in [
                (format!("select id as {v} from s where id = 1"), value),
                (format!("select id {v} from s where id = 1"), value),
                (
                    format!("select * from (select id as {v} from s where id = 1)"),
                    value,
                ),
                (
                    format!("with c as (select id as {v} from s where id = 1) select * from c"),
                    value,
                ),
                (
                    format!("select id as {v} from s where id = 1 union all select 1 where 1 = 0"),
                    value,
                ),
                (
                    format!("select id from (select id, {{{v}: p}} as o from s) where id = 1"),
                    "ID",
                ),
                (
                    format!("select count(*) as n from (s x cross join s y) as {v} having n = 4"),
                    "N",
                ),
            ] {
                let (columns, rows) = table_of(&svc, &token, &sql);
                assert_eq!(columns, [name], "{sql}");
                let want = if name == "N" { 4 } else { 1 };
                assert_eq!(rows, [[int(want)]], "{sql}");
            }
            // Clauses that the engine would drop are refused, whatever they hold (#354).
            for sql in [
                format!("select * from (select id from s where id = 1 for xml path({v})) q"),
                format!("select * from (select id from s where id = 1 for json path, root({v})) q"),
            ] {
                assert_eq!(failure(&svc, &token, &sql).0, "SNOWMOCK-0001", "{sql}");
            }
            assert_eq!(
                table_of(
                    &svc,
                    &token,
                    &format!("select id, {{{v}: 1}} is null as n from s where id = 1")
                ),
                (
                    vec!["ID".to_string(), "N".to_string()],
                    vec![vec![int(1), Value::Boolean(false)]]
                )
            );
        }
        assert_eq!(table_of(&svc, &token, "select 1 as 'k'").0, ["'K'"]);

        // The path after a table, which the engine would ignore, is refused (#354).
        for path in [r#""a""#, r#""a\"" where id=2 --""#] {
            let sql = format!("select id from s[0].{path} where id=1");
            assert_eq!(failure(&svc, &token, &sql).0, "SNOWMOCK-0001", "{sql}");
        }

        // Options of a column in a type, which the engine ignores too.
        for option in ["comment 'q\\\\'", "tag (g = 'q\\\\')"] {
            let sql = format!(
                "with w (a table(x varchar {option})) as (select id from s where id = 1) select a, \
                 ')) as (select p from \"D\".\"S\".\"S\" where id = 2) select * from \"W\" --' as b from w"
            );
            let (columns, rows) = table_of(&svc, &token, &sql);
            assert_eq!(columns, ["A", "B"], "{sql}");
            assert_eq!(rows.len(), 1, "{sql}");
            assert_eq!(rows[0][0], int(1), "{sql}");
        }
    }

    /// Without `ESCAPE` a backslash in a pattern is a character like others (#384).
    #[test]
    fn like_reads_backslashes_as_text() {
        let (svc, token) = with_a_and_b();
        run(&svc, &token, "create table s (p varchar)");
        run(
            &svc,
            &token,
            r"insert into s values ('C:\\tmp'), ('C:tmp'), ('a_b'), ('a%b')",
        );
        for (condition, want) in [
            (r"p like 'C:\\tmp'", 1),
            (r"p like 'C:\\%'", 1),
            (r"p ilike 'c:\\%'", 1),
            (r"p like $$C:\tmp$$", 1),
            (r"p like ('C:\\tmp')", 1),
            (r"p like 'C:\\' || '%'", 1),
            (r"p like concat('C:', '\\', 'tmp')", 1),
            (r"p not like 'C:\\%'", 3),
            (r"p like 'a\\_b'", 0),
            (r"p like 'a\\_b' escape '\\'", 1),
            (r"p like 'a\\%b' escape '\\'", 1),
            ("p like 'a_b'", 2),
        ] {
            let sql = format!("select p from s where {condition}");
            assert_eq!(rows(&svc, &token, &sql), want, "{sql}");
        }
    }

    #[test]
    fn quoted_names_reach_the_engine_unchanged() {
        let (svc, token) = with_a_and_b();
        let mut names: Vec<String> = Vec::new();
        for first in ["\"", "\\", "'", "$", "a", "\n"] {
            names.extend(["", "\"", "\\", "'", "\n"].map(|second| format!("{first}{second}")));
        }
        names.extend(
            [
                "q\"\"x",
                "\"\"\"",
                "\\\"\"",
                "\\\\\"x",
                "a.b",
                "\t\u{1}",
                "\\\" from a --",
            ]
            .map(String::from),
        );
        for name in &names {
            let n = quoted_name(name);
            for sql in [
                format!("create or replace table {n} ({n} int, k int)"),
                format!("insert into {n} ({n}, k) values (7, 1)"),
                format!("insert into {n} select {n} + 1, 2 from {n}"),
            ] {
                run(&svc, &token, &sql);
            }
            let int = |n: i64| Value::Number {
                unscaled: n.into(),
                scale: 0,
            };
            for sql in [
                format!("select {n} from {n} where k = 1"),
                format!("select {n}.{n} from d.public.{n} where {n}.k = 1"),
                format!("select {n} as {n} from {n} as {n} where {n} = 7"),
                format!("select t.* exclude k from {n} t where k = 1"),
                format!("select * exclude k rename {n} as {n} from {n} where k = 1"),
                format!(
                    "select * replace ({n} - 1 as {n}) from (select {n} from {n}) where {n} = 8"
                ),
                format!("with {n} as (select {n} from d.public.{n} where k = 1) select * from {n}"),
                format!("with c ({n}) as (select 7) select c.{n} from c"),
                format!("select {n} from (select {n} from {n} where k = 1)"),
                format!("select q.{n} from (select 7) q ({n})"),
                format!("select max({n}) as {n} from {n} where k = 1 group by {n} order by {n}"),
                format!(
                    "select {n} from {n} where k = 1 union all select {n} from {n} where {n} = 0 \
                     order by {n}"
                ),
                format!("select {n} from {n} x join {n} y using ({n}) where x.k = 1"),
                format!("select {n} from {n} x natural join {n} y where k = 1"),
                format!(
                    "select max({n}) over (partition by {n} order by {n}) as {n} from {n} \
                     where exists (select 1 from a where id = {n}.k and id = 1)"
                ),
            ] {
                let (columns, rows) = table_of(&svc, &token, &sql);
                assert_eq!(columns, [name.as_str()], "{sql}");
                assert_eq!(rows, [[int(7)]], "{sql}");
            }
            let (columns, rows) =
                table_of(&svc, &token, &format!("select *, {n} from {n} where k = 1"));
            assert_eq!(columns, [name.as_str(), "K", name.as_str()], "{n}");
            assert_eq!(rows, [[int(7), int(1), int(7)]], "{n}");
            assert_eq!(
                table_of(&svc, &token, &format!("select 7 as {n}")),
                (vec![name.clone()], vec![vec![int(7)]])
            );
            // The first blanks are too few for `SELECT`, so the value is written out.
            run(&svc, &token, &format!("set r=(select max({n}) from {n})"));
            assert_eq!(table_of(&svc, &token, "select $r").1, [[int(8)]], "{n}");
            run(&svc, &token, &format!("drop table {n}"));
        }
    }

    #[test]
    fn a_subquery_without_an_alias_hides_its_tables() {
        let (svc, token) = with_a_and_b();
        for (sql, want) in [
            // Recorded on Snowflake 2026-12-24 (#362).
            (
                "select id from a where exists \
                 (select 1 from (select id from a where id = 1) where id = a.id)",
                &["1"][..],
            ),
            (
                "select id from a where exists \
                 (select 1 from (select id, id+1 k from a where id = 1) where k = a.id)",
                &["2"],
            ),
            (
                "select id, (select max(x) from (select id, x from a where id < 3) \
                 where id = a.id) m from a",
                &["1 11", "2 12", "3 -"],
            ),
            (
                "select a.id from a, (select id from a where id = 1)",
                &["1", "2", "3"],
            ),
            // The same with a wildcard's options, which are written out (#351).
            (
                "select * exclude x from a, \
                 lateral (select * from (select max(y) k from b where b.id = a.id))",
                &["1 21", "2 -", "3 -"],
            ),
            (
                "select id, (select * replace (k + 1 as k) \
                 from (select count(*) k from b where b.id = a.id)) k from a",
                &["1 2", "2 1", "3 1"],
            ),
            (
                "with recursive r(n, m) as (select id, x from a where id = 1 union all \
                 select * replace (m as n) from r where n < 3) select * from r",
                &["1 11", "11 11"],
            ),
            (
                "with recursive r(n, m) as (select id, x from a where id = 1 union all \
                 select * ilike '%' from r where n > 3) select * from r",
                &["1 11"],
            ),
            (
                "select y, id from (select * ilike '%' rename (x as y) from (select * from a) q)",
                &["11 1", "12 2", "13 3"],
            ),
            // The same rule elsewhere.
            (
                "select id from a where id in (select k from (select id + 1 k from a) where k = a.id)",
                &["2", "3"],
            ),
            (
                "select * from (select id from a where id < 3), (select id from a where id = 3) q",
                &["1 3", "2 3"],
            ),
            (
                "select a.id, k from a, lateral (select max(y) k from (select * from b) where id = a.id)",
                &["1 21", "2 -", "3 -"],
            ),
            (
                "select id from a where exists (select 1 from (select id from \
                 (select id from a where id < 3) where id > 1) where id = a.id)",
                &["2"],
            ),
            (
                "select id from a join b using (id) where exists \
                 (select 1 from (select x from a where id = 1) where x = a.x)",
                &["1"],
            ),
            (
                "select id from a where exists (select 1 from \
                 (select id from a where id = 1 union all select id from b) where id = a.id)",
                &["1"],
            ),
            ("select a.x, b.y from (a join b on a.id = b.id)", &["11 21"]),
            // A condition that reads the outer row from inside.
            (
                "select a.id, d.k from a, lateral \
                 (select k from (select max(y) k from b where b.id = a.id)) d",
                &["1 21", "2 -", "3 -"],
            ),
            (
                "select id, (select k from (select count(*) k from b where b.id = a.id)) k from a",
                &["1 1", "2 0", "3 0"],
            ),
        ] {
            assert_eq!(sorted(&svc, &token, sql), want, "{sql}");
        }
        run(
            &svc,
            &token,
            "insert into b select id, x from (select * from a) where id > 1",
        );
        assert_eq!(sorted(&svc, &token, "select id from b"), ["1", "2", "3"]);
    }

    #[test]
    fn names_and_errors_over_a_subquery_without_an_alias() {
        let (svc, token) = with_a_and_b();
        for (sql, name) in [
            ("select b.y from (select * from b)", "B.Y"), // recorded
            ("select id from (select id from a) order by a.id", "A.ID"),
            ("select nope from (select id from a)", "NOPE"),
        ] {
            let (code, _, message) = failure(&svc, &token, sql);
            assert_eq!(code, "000904", "{sql}");
            assert!(
                message.ends_with(&format!("invalid identifier '{name}'")),
                "{message}"
            );
        }
        // The alias made up for the engine is in no message.
        for sql in [
            "select sum(id), x from (select * from a)",
            "select trunc('2026-05-05'::date, id) from (select id from a)",
        ] {
            let (_, _, message) = failure(&svc, &token, sql);
            assert!(!message.contains('\u{1f}'), "{message:?}");
        }
        for (sql, want) in [
            ("select *, x + 1 from (select * from a)", "ID X X + 1"),
            // Recorded 2026-12-30 (#249): all the columns, then the item.
            (
                "select *, id from (select id from a), (select y from b) q",
                "ID Y ID",
            ),
            // The engine would call the second one `ID:1`.
            ("select * from (select * from a, b)", "ID X ID Y"),
            (
                "select * from (select * from a join b on a.id = b.id)",
                "ID X ID Y",
            ),
            (
                "select q.*, r.*, a.* from (select * from a, b) q, a r, a",
                "ID X ID Y ID X ID X",
            ),
            (
                "select * from (select * from (select * from a, b), (select id from b) q)",
                "ID X ID Y ID",
            ),
            (
                "with w as (select * from b) \
                 select * from (select *, 1 as id from (a cross join w) union all select *, 2 from a, b)",
                "ID X ID Y ID",
            ),
        ] {
            let out = run(&svc, &token, sql);
            let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names.join(" "), want, "{sql}");
        }
        for sql in [
            "select id from (select * from a, b)",
            "select x from (select * from a join b on a.id = b.id) where id = 1",
            "select 1 from a t join (select * from a, b) on id = t.id",
        ] {
            assert_eq!(failure(&svc, &token, sql).0, "002028", "{sql}");
        }
        // An `ON` doesn't see the tables joined after it.
        assert_eq!(
            sorted(
                &svc,
                &token,
                "select k from a join (select id k from b) on id = k cross join b",
            ),
            ["1"]
        );
    }

    #[test]
    fn a_repeated_name_is_ambiguous_at_any_depth() {
        let (svc, token) = with_a_and_b();
        run(&svc, &token, "create table z (id int)");
        // Recorded on Snowflake 2026-12-24 (#362).
        let mut from = "(select * from a, b)".to_string();
        for _ in 0..3 {
            for sql in [
                format!("select id from {from}"),
                format!("select max(id) from {from}"),
                format!("select 1 from {from} where id = 1"),
                format!("select x from {from} order by id"),
                format!("insert into z select id from {from}"),
                format!("select id from (select distinct * from {from})"),
                format!("select id from (select *, 1 as k from {from})"),
                format!("select id from (select * exclude x from {from})"),
                // Not recorded.
                format!("select * from {from} order by id"),
                format!("select count(*) from {from} group by id"),
                format!("select x from {from} qualify row_number() over (order by id) = 1"),
                format!("select x from a where id in (select id from {from})"),
                format!("select 1 from (select id k from a) t join {from} on id = k"),
                format!("select id from (select * replace (1 as x) from {from})"),
                format!("select id from (select * from {from} union all select * from {from})"),
                format!("select id from (select * from {from} limit 1)"),
                format!("select id from (select * from {from}, (select 1 as k) q)"),
                format!("select * exclude id from {from}"),
                format!("select * replace (1 as id) from {from}"),
                format!("with w as (select * from {from}) select id from w"),
                format!("with w as (select * from {from}) select id from (select w.* from w)"),
            ] {
                assert_eq!(failure(&svc, &token, &sql).0, "002028", "{sql}");
            }
            for (sql, want) in [
                (format!("select x from {from}"), ["11", "12", "13"]),
                (
                    format!("select x as id from {from} order by id"),
                    ["11", "12", "13"],
                ),
                (
                    format!("select * from {from}"),
                    ["1 11 1 21", "2 12 1 21", "3 13 1 21"],
                ),
                (
                    format!("select * exclude x from {from}"),
                    ["1 1 21", "2 1 21", "3 1 21"],
                ),
            ] {
                assert_eq!(sorted(&svc, &token, &sql), want, "{sql}");
            }
            from = format!("(select * from {from})");
        }
        assert_eq!(sorted(&svc, &token, "select count(*) from z"), ["0"]);
        // The same under a written alias and in a CTE (#386).
        for sql in [
            "select id from (select * from a, b) q",
            "select q.id from (select * from a, b) q",
            "with q as (select * from a, b) select id from q",
            "with q as (select * from a cross join (select * from a)) select id from q",
            "with q as (select * from a, b), r as (select * from q, a) select x from r",
            "with r as (with q as (select * from a, b) select * from q) select id from r",
        ] {
            assert_eq!(failure(&svc, &token, sql).0, "002028", "{sql}");
        }
        for sql in [
            "select * from (select * from a, b) q",
            "with q as (select * from a, b) select * from q",
        ] {
            let out = run(&svc, &token, sql);
            let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["ID", "X", "ID", "Y"], "{sql}");
        }
    }

    /// Recorded on Snowflake 2026-12-24 (#362).
    #[test]
    fn a_name_is_ambiguous_by_what_its_scope_gives() {
        let (svc, token) = with_a_and_b();
        for sql in [
            "create table cal1 (d date, year int, day int)",
            "create table cal2 (d date, year int, day int)",
            "insert into cal1 values ('2026-01-01', 1, 1)",
            "insert into cal2 values ('2026-02-02', 1, 2)",
        ] {
            run(&svc, &token, sql);
        }
        for sql in [
            "select * exclude id from (select * from a, b)",
            "select * exclude id from a, b",
            "select * rename id as k from (select * from a, b)",
            "select * replace (1 as id) from (select * from a, b)",
            "select a.*, b.* from a, b order by id",
            "select * from a, b order by id",
            "select a.id, b.id from a, b order by id",
            "select a.* from a, (select * from a, b) q group by id, x",
            "select x as id from (select * from a, b) q where id = 1",
            "select id from (with w as (select * from a, b) select id from w) p union all \
             select id from (with w as (select id from a) select id from w) r",
        ] {
            assert_eq!(failure(&svc, &token, sql).0, "002028", "{sql}");
        }
        for (sql, want) in [
            (
                "select a.* from a, (select * from a, b) q where q.x = 11 order by id",
                &["1 11", "2 12", "3 13"][..],
            ),
            (
                "select a.*, q.y from a, (select * from a, b) q where q.x = 11 order by id",
                &["1 11 21", "2 12 21", "3 13 21"],
            ),
            (
                "with w as (select * from a join b on a.id = b.id) \
                 select a.* from a join w on w.x = a.x order by id",
                &["1 11"],
            ),
            ("select a.id from a, b order by id", &["1", "2", "3"]),
            (
                "select x as id from (select * from a, b) q order by id",
                &["11", "12", "13"],
            ),
            (
                "select p.id, r.x from (with w as (select id from a) select id from w) p, \
                 (with w as (select * from a join b on a.id = b.id) select x from w) r",
                &["1 11", "2 11", "3 11"],
            ),
        ] {
            assert_eq!(sorted(&svc, &token, sql), want, "{sql}");
        }
        // The part of a date is no column.
        for list in ["*", "cal1.year, cal2.year, cal1.day, cal2.day"] {
            let from = format!(
                "from (select {list}, '2026-05-05'::date d1 \
                 from cal1 join cal2 on cal1.year = cal2.year) q"
            );
            for (call, want) in [
                ("date_trunc(year, d1)", "2026-01-01"),
                ("date_part(year, d1)", "2026"),
                ("extract(year from d1)", "2026"),
                ("dateadd(day, 1, d1)", "2026-05-06"),
                ("datediff(year, '2024-12-31', d1)", "2"),
            ] {
                let sql = format!("select {call}::varchar {from}");
                assert_eq!(sorted(&svc, &token, &sql), [want], "{sql}");
            }
        }
    }

    #[test]
    fn table_data_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("snowmock-svc-{}", std::process::id()));
        let open = || {
            Service::with_storage(
                Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0))),
                Arc::new(
                    snowmock_catalog::SqliteStore::open(&dir.join("metadata.sqlite3")).unwrap(),
                ),
                snowmock_storage::PartitionStore::local(&dir).unwrap(),
            )
        };
        std::fs::create_dir_all(&dir).unwrap();
        {
            let svc = open();
            let token = login(&svc).session_token;
            status(&svc, &token, "create database d");
            status(&svc, &token, "create table t (id int)");
            run(&svc, &token, "insert into t values (1), (2), (3)");
        }
        let svc = open();
        let token = login(&svc).session_token;
        let out = run(&svc, &token, "select count(*) from d.public.t");
        assert_eq!(
            out.rows,
            [vec![Value::Number {
                unscaled: 3,
                scale: 0
            }]]
        );
        assert!(std::fs::read_dir(dir.join("partitions")).unwrap().count() >= 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn functions_and_shared_namespaces() {
        let svc = service();
        let token = login(&svc).session_token;
        status(&svc, &token, "create database fdb");
        status(&svc, &token, "create function f(x int) returns int as 'x'");
        status(
            &svc,
            &token,
            "create function f(x string) returns string as 'x'",
        );
        let fns = run(&svc, &token, "show functions");
        assert_eq!(
            texts(&fns, "arguments"),
            ["F(NUMBER) RETURN NUMBER", "F(VARCHAR) RETURN VARCHAR"]
        );
        // Two overloads: the name alone is ambiguous, so it matches neither.
        assert_eq!(
            svc.execute(&token, "drop function f")
                .unwrap_err()
                .error
                .code,
            "002003"
        );
        status(&svc, &token, "drop function f(varchar)");
        // One overload left: the name alone finds it.
        assert_eq!(
            status(&svc, &token, "drop function f"),
            "F successfully dropped."
        );

        status(
            &svc,
            &token,
            "create storage integration s3_int type = external_stage storage_provider = 'S3'",
        );
        status(
            &svc,
            &token,
            "create api integration api_int api_provider = aws_api_gateway",
        );
        assert_eq!(
            texts(&run(&svc, &token, "show integrations"), "name"),
            ["API_INT", "S3_INT"]
        );
        status(&svc, &token, "drop integration s3_int");
        assert_eq!(
            texts(&run(&svc, &token, "show integrations"), "name"),
            ["API_INT"]
        );
    }

    #[test]
    fn use_switches_context_and_checks_existence() {
        let svc = seeded();
        let token = svc
            .login(
                &Credentials {
                    account: None,
                    user: Some("bob".into()),
                },
                &RequestedContext::default(),
            )
            .unwrap()
            .session_token;
        assert_eq!(
            svc.execute(&token, "use database nope")
                .unwrap_err()
                .error
                .code,
            "002003"
        );
        status(&svc, &token, "use analytics");
        let out = run(&svc, &token, "select current_database(), current_schema()");
        assert_eq!(
            out.rows[0],
            vec![Value::text("ANALYTICS"), Value::text("PUBLIC")]
        );
        let out = svc.execute(&token, "use schema \"Raw\"").unwrap();
        assert_eq!(out.context.schema.as_deref(), Some("Raw"));
        status(&svc, &token, "use role sysadmin");
        status(&svc, &token, "use warehouse compute_wh");
        let out = run(&svc, &token, "select current_role(), current_warehouse()");
        assert_eq!(
            out.rows[0],
            vec![Value::text("SYSADMIN"), Value::text("COMPUTE_WH")]
        );
        let dbs = run(&svc, &token, "show databases like 'ana%'");
        assert_eq!(texts(&dbs, "name"), ["ANALYTICS"]);
        assert_eq!(texts(&dbs, "is_current"), ["Y"]);
    }

    // Recorded (#102): the whole login fails, and no session is created.
    #[test]
    fn login_fails_on_a_value_breaking_a_parameter_rule() {
        let svc = service();
        let err = svc
            .login(
                &Credentials {
                    account: None,
                    user: Some("alice".into()),
                },
                &RequestedContext {
                    parameters: vec![
                        ("AUTOCOMMIT".into(), "false".into()),
                        ("TIMEZONE".into(), "Not/AZone".into()),
                    ],
                    ..RequestedContext::default()
                },
            )
            .unwrap_err();
        assert_eq!(
            (
                err.code.as_str(),
                err.sqlstate.as_str(),
                err.message.as_str()
            ),
            (
                "001008",
                "08001",
                "SQL compilation error:\ninvalid value [Not/AZone] for parameter 'TIMEZONE'"
            )
        );
        assert!(svc.sessions.read().unwrap().is_empty());
    }

    #[test]
    fn login_without_user_fails_like_snowflake() {
        let err = service()
            .login(&Credentials::default(), &RequestedContext::default())
            .unwrap_err();
        assert_eq!(err.code, "390100");
    }

    #[test]
    fn select_one_returns_one_number_column() {
        let svc = service();
        let token = login(&svc).session_token;
        let out = svc.execute(&token, "select 1").unwrap();
        assert_eq!(out.columns[0].name, "1");
        assert_eq!(
            out.columns[0].ty,
            SfType::Number {
                precision: 1,
                scale: 0
            }
        );
        assert!(!out.columns[0].nullable);
        assert_eq!(
            out.rows,
            vec![vec![Value::Number {
                unscaled: 1,
                scale: 0
            }]]
        );
        assert_eq!(out.kind, StatementKind::Select);
    }

    #[test]
    fn literal_edge_cases_are_typed_like_snowflake() {
        // Recorded from Snowflake (#93).
        let svc = service();
        let token = login(&svc).session_token;
        let out = svc
            .execute(&token, "select +5, -(2.50), 1e38, 1e400, ''")
            .unwrap();
        let columns: Vec<(&str, SfType, bool)> = out
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.ty, c.nullable))
            .collect();
        assert_eq!(
            columns,
            [
                (
                    "+5",
                    SfType::Number {
                        precision: 2,
                        scale: 0
                    },
                    false
                ),
                (
                    "-(2.50)",
                    SfType::Number {
                        precision: 2,
                        scale: 1
                    },
                    false
                ),
                ("1E38", SfType::Float, false),
                ("1E400", SfType::Float, false),
                ("''", SfType::Varchar { length: 1 }, false),
            ]
        );
        assert_eq!(out.rows[0][3], Value::Float(f64::INFINITY));
        let err = svc
            .execute(&token, "select 123456789012345678901234567890123456789")
            .unwrap_err()
            .error;
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("001067", "42601")
        );
    }

    #[test]
    fn literals_are_typed_like_snowflake() {
        // Recorded from Snowflake (#93).
        let svc = service();
        let token = login(&svc).session_token;
        let out = svc
            .execute(&token, "select 1, -2.50, 'ab', true, null, 1.5e3, false")
            .unwrap();
        let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            ["1", "-2.50", "'AB'", "TRUE", "NULL", "1.5E3", "FALSE"]
        );
        let types: Vec<SfType> = out.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types,
            [
                SfType::Number {
                    precision: 1,
                    scale: 0
                },
                SfType::Number {
                    precision: 2,
                    scale: 1
                },
                SfType::Varchar { length: 2 },
                SfType::Boolean,
                SfType::Varchar { length: 0 },
                SfType::Number {
                    precision: 4,
                    scale: 0
                },
                SfType::Boolean,
            ]
        );
        let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(nullable, [false, false, false, true, true, false, true]);
        assert_eq!(
            out.rows[0],
            vec![
                Value::Number {
                    unscaled: 1,
                    scale: 0
                },
                Value::Number {
                    unscaled: -25,
                    scale: 1
                },
                Value::text("ab"),
                Value::Boolean(true),
                Value::Null,
                Value::Number {
                    unscaled: 1500,
                    scale: 0
                },
                Value::Boolean(false),
            ]
        );
    }

    #[test]
    fn context_functions_read_the_session() {
        let svc = service();
        let token = login(&svc).session_token;
        let out = svc
            .execute(
                &token,
                "select current_user(), current_role(), current_warehouse()",
            )
            .unwrap();
        assert_eq!(
            out.rows[0],
            vec![
                Value::Text("ALICE".into()),
                Value::Text("PUBLIC".into()),
                Value::Null
            ]
        );
        assert!(out.columns[2].nullable);
    }

    /// The forms of the Python connector's `to_snowflake_bindings`.
    #[test]
    fn timestamps_are_bound() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "create database d");
        run(
            &svc,
            &token,
            "create table t (id int, z timestamp_tz, l timestamp_ltz, n timestamp_ntz)",
        );
        let at = 1_714_959_489_123_456_000;
        let zoned = |nanos, offset_minutes| Value::TimestampTz {
            nanos,
            offset_minutes,
        };
        let binds: BTreeMap<usize, Bind> = [
            (
                1,
                Bind::new("TIMESTAMP_TZ", Some("1714959489123456000 1770")),
            ),
            (2, Bind::new("TIMESTAMP_LTZ", Some("1714959489123456000"))),
            (3, Bind::new("TIMESTAMP_NTZ", Some("-1"))),
            (4, Bind::new("TIMESTAMP_TZ", None)),
        ]
        .into();
        let row = vec![
            zoned(at, 330),
            Value::TimestampLtz(at),
            Value::TimestampNtz(-1),
        ];
        let out = svc
            .execute_with_binds(&token, "select ? a, ? b, ? c, ? d", &binds)
            .unwrap();
        assert_eq!(out.rows[0][..3], row);
        assert_eq!(out.rows[0][3], Value::Null);
        let types: Vec<String> = out.columns.iter().map(|c| c.ty.to_string()).collect();
        assert_eq!(
            types,
            [
                "TIMESTAMP_TZ(9)",
                "TIMESTAMP_LTZ(9)",
                "TIMESTAMP_NTZ(9)",
                "TIMESTAMP_TZ(9)"
            ]
        );

        let insert = "insert into t values (1, ?, ?, ?)";
        svc.execute_with_binds(&token, insert, &binds).unwrap();
        // Array binds, with a NULL and another offset.
        let array = |ty: &str, values: [Option<&str>; 3]| {
            Bind::array(ty, values.map(|v| v.map(String::from)).to_vec())
        };
        let arrays: BTreeMap<usize, Bind> = [
            (1, array("FIXED", [Some("2"), Some("3"), Some("4")])),
            (
                2,
                array(
                    "TIMESTAMP_TZ",
                    [Some("1714959489123456789 1230"), None, Some("0 1440")],
                ),
            ),
        ]
        .into();
        svc.execute_with_binds(&token, "insert into t (id, z) values (?, ?)", &arrays)
            .unwrap();
        let rows = run(&svc, &token, "select z from t order by id").rows;
        assert_eq!(
            rows,
            [
                vec![zoned(at, 330)],
                vec![zoned(at + 789, -210)],
                vec![Value::Null],
                vec![zoned(0, 0)],
            ]
        );
        assert_eq!(
            run(&svc, &token, "select z, l, n from t where id = 1").rows,
            [row]
        );
        let found = svc.execute_with_binds(&token, "select id from t where z = ?", &binds);
        assert_eq!(found.unwrap().rows.len(), 1);

        for (ty, value) in [
            ("TIMESTAMP_TZ", "1 9999"),
            ("TIMESTAMP_NTZ", "2024-01-01"),
            // No year that there is.
            ("TIMESTAMP_NTZ", "99999999999999999999999999"),
        ] {
            let bind = [(1, Bind::new(ty, Some(value)))].into();
            let error = svc.execute_with_binds(&token, "select ?", &bind);
            assert_eq!(error.unwrap_err().error.code, "SNOWMOCK-0001", "{value}");
        }
    }

    /// Nanoseconds of the year 9999 need more than 64 bits.
    #[test]
    fn a_far_timestamp_can_be_bound() {
        let svc = service();
        let token = login(&svc).session_token;
        run(&svc, &token, "create database d");
        let table = "create table d.public.t (n timestamp_ntz, l timestamp_ltz, z timestamp_tz)";
        run(&svc, &token, table);
        run(&svc, &token, "use schema d.public");
        let (far, first) = (253_402_214_400_000_000_000, -62_135_596_800_000_000_000);
        let bind = |ty: &str, zone: &str| {
            let values = [far, first].map(|at: i128| Some(format!("{at}{zone}")));
            Bind::array(ty, values.to_vec())
        };
        let binds: BTreeMap<usize, Bind> = [
            (1, bind("TIMESTAMP_NTZ", "")),
            (2, bind("TIMESTAMP_LTZ", "")),
            (3, bind("TIMESTAMP_TZ", " 1500")),
        ]
        .into();
        svc.execute_with_binds(&token, "insert into t values (?, ?, ?)", &binds)
            .unwrap();
        let rows = run(&svc, &token, "select * from t order by n desc").rows;
        let want = [far, first].map(|nanos| {
            vec![
                Value::TimestampNtz(nanos),
                Value::TimestampLtz(nanos),
                Value::TimestampTz {
                    nanos,
                    offset_minutes: 60,
                },
            ]
        });
        assert_eq!(rows, want);
        let one = [(1, Bind::new("TIMESTAMP_NTZ", Some("253402214400000000000")))].into();
        let found = svc.execute_with_binds(&token, "select n from t where n = ?", &one);
        assert_eq!(found.unwrap().rows, [[Value::TimestampNtz(far)]]);
    }

    /// What the drivers send: milliseconds since 1970 for a `DATE` (the Go driver keeps
    /// the time of day), nanoseconds since midnight for a `TIME`, hexadecimal for a
    /// `BINARY`, and the type `ANY` for a NULL.
    #[test]
    fn date_time_binary_and_any_binds_are_read_as_the_drivers_send_them() {
        let svc = service();
        let token = login(&svc).session_token;
        let binds: BTreeMap<usize, Bind> = [
            (1, Bind::new("DATE", Some("-86400000"))),
            (2, Bind::new("DATE", Some("-86399000"))),
            (3, Bind::new("TIME", Some("11045500000000"))),
            (4, Bind::new("BINARY", Some("00fF"))),
            (5, Bind::new("BINARY", Some(""))),
            (6, Bind::new("ANY", None)),
            (7, Bind::new("DATE", None)),
        ]
        .into();
        let out = svc
            .execute_with_binds(&token, "select ?, ?, ?, ?, ?, ?, ?", &binds)
            .unwrap();
        assert_eq!(
            out.rows[0],
            vec![
                Value::Date(-1),
                Value::Date(-1),
                Value::Time(11_045_500_000_000),
                Value::Binary(vec![0, 255]),
                Value::Binary(vec![]),
                Value::Null,
                Value::Null,
            ]
        );
        assert_eq!(out.columns[0].ty, SfType::Date);
        assert_eq!(out.columns[2].ty, SfType::Time { scale: 9 });
        assert!(matches!(out.columns[3].ty, SfType::Binary { .. }));
        assert_eq!(out.columns[6].ty, SfType::Date);
    }

    #[test]
    fn date_time_binary_and_any_binds_load_rows() {
        let svc = service();
        let token = login(&svc).session_token;
        let run = |sql: &str, binds: BTreeMap<usize, Bind>| {
            svc.execute_with_binds(&token, sql, &binds).unwrap()
        };
        for sql in [
            "create database d",
            "use schema d.public",
            "create table t (d date, t time, b binary)",
        ] {
            run(sql, BTreeMap::new());
        }
        let column = |ty: &str, values: [Option<&str>; 2]| {
            Bind::array(ty, values.map(|v| v.map(str::to_string)).to_vec())
        };
        run(
            "insert into t values (?, ?, ?)",
            [
                (1, column("DATE", [Some("-62135596800000"), None])),
                (2, column("TIME", [Some("86399999999000"), None])),
                (3, column("BINARY", [Some("01"), None])),
            ]
            .into(),
        );
        run(
            "insert into t values (?, ?, ?)",
            [
                (1, Bind::new("ANY", None)),
                (2, Bind::new("ANY", None)),
                (3, Bind::new("ANY", None)),
            ]
            .into(),
        );
        let out = run(
            "select d::varchar, t::time(6)::varchar, b from t order by d",
            BTreeMap::new(),
        );
        assert_eq!(
            out.rows[0],
            vec![
                Value::text("0001-01-01"),
                Value::text("23:59:59"),
                Value::Binary(vec![1]),
            ]
        );
        assert_eq!(out.rows.len(), 3);
        assert!(out.rows[1..].iter().flatten().all(|v| *v == Value::Null));
    }

    /// No driver sends these.
    #[test]
    fn a_date_time_or_binary_bind_of_another_shape_is_refused() {
        let svc = service();
        let token = login(&svc).session_token;
        for (ty, text) in [
            ("DATE", "2024-01-01"),
            ("DATE", "9223372036854775807"),
            ("TIME", "-1"),
            ("TIME", "86400000000000"),
            ("BINARY", "0"),
            ("BINARY", "zz"),
            ("BINARY", "\u{e9}a0"),
            ("ANY", "1"),
        ] {
            let binds = [(1, Bind::new(ty, Some(text)))].into();
            let err = svc
                .execute_with_binds(&token, "select ?", &binds)
                .unwrap_err();
            assert_eq!(err.error.code, "SNOWMOCK-0001", "{ty} {text}");
        }
    }

    /// Recorded on Snowflake (#1362).
    #[test]
    fn typed_bind_values() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in ["create database d", "use schema d.public"] {
            svc.execute(&token, sql).unwrap();
        }
        svc.execute(
            &token,
            "create table t (v variant, s varchar, b binary, n number(5,2), tz timestamp_tz)",
        )
        .unwrap();
        let run = |sql: &str, ty: &str, value: &str| {
            svc.execute_with_binds(&token, sql, &[(1, Bind::new(ty, Some(value)))].into())
        };
        // A REAL bind goes into a VARIANT as a DOUBLE.
        run("insert into t (v) values (?)", "REAL", "1.5").unwrap();
        run("insert into t (v) select ?", "REAL", "2.5").unwrap();
        let out = svc
            .execute(&token, "select min(typeof(v)), max(typeof(v)) from t")
            .unwrap();
        assert_eq!(out.rows[0], ["DOUBLE", "DOUBLE"].map(Value::text));
        // Only the bind that lands there: the other columns are as before.
        svc.execute(
            &token,
            "create or replace table u (v variant, n number(5,2), s varchar)",
        )
        .unwrap();
        let three = |sql: &str| {
            let real = |v: &str| Bind::new("REAL", Some(v));
            let binds = [(1, real("1.5")), (2, real("1.005")), (3, real("1000.0"))].into();
            svc.execute_with_binds(&token, sql, &binds).unwrap();
        };
        three("insert into u values (?, ?, ?)");
        three("insert into u select ?, ?, ?");
        // An expression: the column isn't told, so nothing changes.
        three("insert into u select iff(true, ?, null), ?, ?");
        // An alias that another item reads takes the value there too.
        let one = [(1, Bind::new("REAL", Some("1000.0")))].into();
        svc.execute_with_binds(&token, "insert into u (v, s) select ? as x, x", &one)
            .unwrap();
        let out = svc
            .execute(&token, "select typeof(v), n::varchar, s from u order by 1")
            .unwrap();
        let row = |ty: &str| [ty, "1.01", "1000.0"].map(Value::text).to_vec();
        let aliased = [Value::text("INTEGER"), Value::Null, Value::text("1000.0")].to_vec();
        assert_eq!(
            out.rows,
            [row("DECIMAL"), row("DOUBLE"), row("DOUBLE"), aliased]
        );
        // Where a number must be a constant, it still is one.
        run(
            "select percentile_disc(?) within group (order by n) from t",
            "REAL",
            "0.5",
        )
        .unwrap();
        run("select * from t sample (?)", "REAL", "50").unwrap();
        // A BINARY bind has the length of its value.
        for sql in ["select system$typeof(?)", "select system$typeof(?) from t"] {
            let out = run(sql, "BINARY", "00FF").unwrap();
            assert_eq!(out.rows[0], [Value::text("BINARY(2)[LOB]")], "{sql}");
        }
        let err = run("insert into t (s) values (?)", "BINARY", "00FF")
            .unwrap_err()
            .error;
        assert_eq!(err.code, "002023");
        assert!(
            err.message.contains("but got BINARY(2) for column S"),
            "{}",
            err.message
        );
        run("insert into t (b) values (?)", "BINARY", "").unwrap();
        // A TIMESTAMP_TZ without its offset.
        for sql in [
            "select ?",
            "select system$typeof(?)",
            "insert into t (tz) values (?)",
        ] {
            let err = run(sql, "TIMESTAMP_TZ", "1714959489123456000")
                .unwrap_err()
                .error;
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                (
                    "002086",
                    "22000",
                    "SQL compilation error:\nInvalid bind value (1714959489123456000) for type (TIMESTAMP_TZ)."
                ),
                "{sql}"
            );
        }
    }

    #[test]
    fn binds_are_typed_by_bind_type() {
        let svc = service();
        let token = login(&svc).session_token;
        let binds: BTreeMap<usize, Bind> = [
            (1, Bind::new("FIXED", Some("42"))),
            (2, Bind::new("TEXT", Some("x"))),
            (3, Bind::new("REAL", Some("1.5"))),
            (4, Bind::new("BOOLEAN", Some("true"))),
            (5, Bind::new("TEXT", None)),
        ]
        .into();
        let out = svc
            .execute_with_binds(&token, "select ? a, ? b, ? c, ? d, ? e, :1 f", &binds)
            .unwrap();
        assert_eq!(
            out.rows[0],
            vec![
                Value::Number {
                    unscaled: 42,
                    scale: 0
                },
                Value::text("x"),
                Value::Float(1.5),
                Value::Boolean(true),
                Value::Null,
                Value::Number {
                    unscaled: 42,
                    scale: 0
                },
            ]
        );
        let types: Vec<SfType> = out.columns.iter().map(|c| c.ty).collect();
        assert_eq!(
            types[..5],
            [
                SfType::INTEGER,
                SfType::TEXT,
                SfType::Float,
                SfType::Boolean,
                SfType::TEXT
            ]
        );
        let nullable: Vec<bool> = out.columns.iter().map(|c| c.nullable).collect();
        // Recorded on Snowflake (#109): a boolean bind is nullable.
        assert_eq!(nullable, [false, false, false, true, true, false]);

        let err = svc
            .execute_with_binds(
                &token,
                "select ?, ?",
                &[(1, Bind::new("FIXED", Some("1")))].into(),
            )
            .unwrap_err();
        assert_eq!(err.error.code, "002049");
        assert!(err.query_id.is_some());
        assert!(
            err.error.message.contains("error line 1 at position 10\n"),
            "{}",
            err.error.message
        );
        // Recorded (#118): `select 1,\n ?` with no binds points at line 2, position 1.
        let err = svc
            .execute_with_binds(&token, "select 1,\n ?", &BTreeMap::new())
            .unwrap_err();
        assert_eq!(
            err.error.message,
            "SQL compilation error: error line 2 at position 1\nBind variable ? not set."
        );
        let err = svc
            .execute_with_binds(
                &token,
                "select ?",
                &[(1, Bind::new("FIXED", Some("x")))].into(),
            )
            .unwrap_err();
        assert_eq!(err.error.code, "100038");
    }

    /// Recorded on Snowflake (#1361): the three semi-structured types are no
    /// types of a bind, except for a NULL `OBJECT` or `ARRAY`.
    #[test]
    fn semi_structured_binds() {
        let svc = service();
        let token = login(&svc).session_token;
        for sql in ["create database d", "use schema d.public"] {
            svc.execute(&token, sql).unwrap();
        }
        svc.execute(
            &token,
            "create table b (id int, v variant, o object, a array)",
        )
        .unwrap();
        let run = |sql: &str, bind: Bind| svc.execute_with_binds(&token, sql, &[(1, bind)].into());
        let selects = [
            "select ?",
            "select typeof(?::variant)",
            "select system$typeof(?)",
        ];
        let refused = [
            ("VARIANT", Some("{}")),
            ("VARIANT", Some("")),
            ("VARIANT", None),
            ("OBJECT", Some("{}")),
            ("ARRAY", Some("[1]")),
        ];
        for (ty, value) in refused {
            for sql in selects.into_iter().chain([
                "insert into b (id, v) values (1, ?)",
                "insert into b (id, v) select 2, ?",
            ]) {
                let err = run(sql, Bind::new(ty, value)).unwrap_err().error;
                assert_eq!(
                    (
                        err.code.as_str(),
                        err.sqlstate.as_str(),
                        err.message.as_str()
                    ),
                    (
                        "002040",
                        "42601",
                        format!("SQL compilation error:\nUnsupported data type '{ty}'.").as_str()
                    ),
                    "{sql} {value:?}"
                );
            }
        }
        for (ty, column, column_type) in [
            ("OBJECT", "o", SfType::Object),
            ("ARRAY", "a", SfType::Array),
        ] {
            let out = run("select ?", Bind::new(ty, None)).unwrap();
            assert_eq!(
                (out.rows[0][0].clone(), out.columns[0].ty),
                (Value::Null, column_type)
            );
            let out = run(selects[1], Bind::new(ty, None)).unwrap();
            assert_eq!(out.rows[0], [Value::Null]);
            for sql in [
                format!("insert into b (id, {column}) values (1, ?)"),
                format!("insert into b (id, {column}) select 2, ?"),
            ] {
                run(&format!("explain {sql}"), Bind::new(ty, None)).unwrap();
                run(&sql, Bind::new(ty, None)).unwrap();
            }
        }
        let out = run(selects[2], Bind::new("OBJECT", None)).unwrap();
        assert_eq!(out.rows[0], [Value::text("OBJECT[LOB]")]);
        let out = svc
            .execute(
                &token,
                "select count(*) from b where o is null and a is null",
            )
            .unwrap();
        assert_eq!(
            out.rows[0],
            [Value::Number {
                unscaled: 4,
                scale: 0
            }]
        );
    }

    #[test]
    fn errors_carry_the_query_id() {
        let svc = service();
        let token = login(&svc).session_token;
        // No current database: Snowflake refuses an unqualified table name.
        let err = svc.execute(&token, "select * from t").unwrap_err();
        assert_eq!(err.error.code, "090105");
        assert!(err.query_id.is_some());
    }

    #[test]
    fn closed_sessions_are_gone() {
        let svc = service();
        let token = login(&svc).session_token;
        svc.heartbeat(&token).unwrap();
        svc.close(&token).unwrap();
        assert_eq!(svc.heartbeat(&token).unwrap_err().code, "390111");
        assert_eq!(
            svc.execute(&token, "select 1").unwrap_err().error.code,
            "390111"
        );
        // Closing twice is fine.
        svc.close(&token).unwrap();
    }
}
