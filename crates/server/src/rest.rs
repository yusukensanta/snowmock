//! The REST API (`/api/v2`, `docs/internals/rest-api.md`): a `GET` of a
//! collection, and a `POST` of a definition as JSON. Databases, warehouses, schemas,
//! tables, views and stages have more, in [`rest_objects`]. Each `POST` is one
//! statement in the session of the token, a `CREATE` or an action on a warehouse,
//! so it does what the SQL does.
//!
//! A field that snowmock doesn't turn into SQL is refused, not dropped.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use snowmock_catalog::parameters::session_parameter;
use snowmock_core::{SfError, SfResult, Value as Cell};
use snowmock_service::{QueryError, QueryOutcome};

use crate::rest_objects;
use crate::routes::{AppState, session_token};
use crate::run;

/// A type of object that can be made here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Database,
    Warehouse,
    Role,
    Schema,
    Table,
    View,
    Stage,
    Task,
    Procedure,
    Function,
}

impl Kind {
    /// The type whose collection is `plural`.
    fn of(plural: &str) -> Option<Self> {
        Some(match plural {
            "databases" => Self::Database,
            "warehouses" => Self::Warehouse,
            "roles" => Self::Role,
            "schemas" => Self::Schema,
            "tables" => Self::Table,
            "views" => Self::View,
            "stages" => Self::Stage,
            "tasks" => Self::Task,
            "procedures" => Self::Procedure,
            "user-defined-functions" => Self::Function,
            _ => return None,
        })
    }

    /// How many names a collection of this type is below.
    fn depth(self) -> usize {
        match self {
            Self::Database | Self::Warehouse | Self::Role => 0,
            Self::Schema => 1,
            Self::Table
            | Self::View
            | Self::Stage
            | Self::Task
            | Self::Procedure
            | Self::Function => 2,
        }
    }

    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Database => "DATABASE",
            Self::Warehouse => "WAREHOUSE",
            Self::Role => "ROLE",
            Self::Schema => "SCHEMA",
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::Stage => "STAGE",
            Self::Task => "TASK",
            Self::Procedure => "PROCEDURE",
            Self::Function => "FUNCTION",
        }
    }
}

/// What a path below `/api/v2/` names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Resource {
    /// The objects of a type, below the names of a database and a schema.
    Collection(Kind, Vec<String>),
    /// One object that can be read and dropped, and the names that lead to it:
    /// its database, then its schema, then itself, as far as the path goes.
    One(Kind, Vec<String>),
}

/// Whether `name` is one identifier as SQL writes it, so it can go into a
/// statement as it is.
fn is_identifier(name: &str) -> bool {
    if let Some(quoted) = name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        return !quoted.is_empty() && !quoted.replace("\"\"", "").contains('"');
    }
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// The one object of this type that the names lead to.
fn one(kind: Kind, names: &[&&str]) -> Option<Resource> {
    let names = names
        .iter()
        .map(|n| is_identifier(n).then(|| (**n).to_string()));
    names
        .collect::<Option<_>>()
        .map(|names| Resource::One(kind, names))
}

/// The one function or procedure that `<name>(<type>, ...)` names, written
/// again from what was read, so that only a name and types go into a statement.
fn routine(kind: Kind, database: &str, schema: &str, reference: &str) -> Option<Resource> {
    let (name, types) = snowmock_sql::routine_reference(reference)?;
    let [name] = name.0.as_slice() else {
        return None;
    };
    // What is read as types can hold a string, which would not be written back.
    let plain = |c: char| c.is_ascii_alphanumeric() || "_ ,()".contains(c);
    if !types.chars().all(plain) {
        return None;
    }
    let name = format!("\"{}\"{types}", name.replace('"', "\"\""));
    let above = [database, schema].map(|n| is_identifier(n).then(|| n.to_string()));
    let [Some(database), Some(schema)] = above else {
        return None;
    };
    Some(Resource::One(kind, vec![database, schema, name]))
}

pub(crate) fn resource(path: &str) -> Option<Resource> {
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    let (plural, above): (&str, Vec<&str>) = match parts.as_slice() {
        [plural] => (plural, vec![]),
        ["databases", database] => return one(Kind::Database, &[database]),
        ["warehouses", warehouse] => return one(Kind::Warehouse, &[warehouse]),
        ["databases", database, plural] => (plural, vec![database]),
        ["databases", database, "schemas", schema] => {
            return one(Kind::Schema, &[database, schema]);
        }
        ["databases", database, "schemas", schema, "tables", table] => {
            return one(Kind::Table, &[database, schema, table]);
        }
        ["databases", database, "schemas", schema, "stages", stage] => {
            return one(Kind::Stage, &[database, schema, stage]);
        }
        ["databases", database, "schemas", schema, "tasks", task] => {
            return one(Kind::Task, &[database, schema, task]);
        }
        [
            "databases",
            database,
            "schemas",
            schema,
            "procedures",
            reference,
        ] => {
            return routine(Kind::Procedure, database, schema, reference);
        }
        [
            "databases",
            database,
            "schemas",
            schema,
            "user-defined-functions",
            reference,
        ] => return routine(Kind::Function, database, schema, reference),
        ["databases", database, "schemas", schema, "views", view] => {
            return one(Kind::View, &[database, schema, view]);
        }
        ["databases", database, "schemas", schema, plural] => (plural, vec![database, schema]),
        _ => return None,
    };
    let kind = Kind::of(plural).filter(|kind| kind.depth() == above.len())?;
    let above = above.into_iter();
    above
        .map(|name| is_identifier(name).then(|| name.to_string()))
        .collect::<Option<_>>()
        .map(|above| Resource::Collection(kind, above))
}

/// What is wrong with a definition.
pub(crate) fn invalid(what: impl std::fmt::Display) -> SfError {
    SfError::new("001003", "42000", format!("Invalid definition: {what}"))
}

/// A string literal.
pub(crate) fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

/// The fields of a definition, each taken once.
struct Fields(Map<String, Value>);

impl Fields {
    fn new(value: Value) -> SfResult<Self> {
        match value {
            Value::Object(map) => Ok(Self(map)),
            other => Err(invalid(format!("{other} is not an object"))),
        }
    }

    /// The field `name`; `None` also for a `null`.
    fn take(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name).filter(|v| !v.is_null())
    }

    fn text(&mut self, name: &str) -> SfResult<Option<String>> {
        match self.take(name) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(invalid(format!("{name} is not a string"))),
        }
    }

    fn flag(&mut self, name: &str) -> SfResult<Option<bool>> {
        match self.take(name) {
            None => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(flag)),
            // Some of the API's flags are strings.
            Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(Some(true)),
            Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(Some(false)),
            Some(_) => Err(invalid(format!("{name} is not true or false"))),
        }
    }

    fn number(&mut self, name: &str) -> SfResult<Option<i64>> {
        self.take(name)
            .map(|v| {
                v.as_i64()
                    .ok_or_else(|| invalid(format!("{name} is not a whole number")))
            })
            .transpose()
    }

    fn list(&mut self, name: &str) -> SfResult<Vec<Value>> {
        match self.take(name) {
            None => Ok(vec![]),
            Some(Value::Array(list)) => Ok(list),
            Some(_) => Err(invalid(format!("{name} is not a list"))),
        }
    }

    fn name(&mut self) -> SfResult<String> {
        let name = self
            .text("name")?
            .ok_or_else(|| invalid("name is missing"))?;
        identifier(name)
    }

    /// Fails when a field is left that was not taken.
    fn done(self) -> SfResult<()> {
        match self.0.into_iter().find(|(_, value)| !value.is_null()) {
            None => Ok(()),
            Some((name, _)) => Err(SfError::not_supported(format!(
                "the field {name} of an object's definition"
            ))),
        }
    }
}

fn identifier(name: String) -> SfResult<String> {
    if is_identifier(&name) {
        Ok(name)
    } else {
        Err(invalid(format!("{name} is not an identifier")))
    }
}

fn identifiers(list: Vec<Value>) -> SfResult<String> {
    let names = list.into_iter().map(|value| match value {
        Value::String(name) => identifier(name),
        other => Err(invalid(format!("{other} is not a name"))),
    });
    Ok(names.collect::<SfResult<Vec<_>>>()?.join(", "))
}

/// The data types that are more than one word.
const LONG_TYPES: [&str; 6] = [
    "DOUBLE PRECISION",
    "CHARACTER VARYING",
    "CHAR VARYING",
    "NCHAR VARYING",
    "TIMESTAMP WITH TIME ZONE",
    "TIMESTAMP WITHOUT TIME ZONE",
];

/// A data type: its name, then perhaps sizes in brackets. No other words, which
/// would be clauses of the column.
fn data_type(text: String) -> SfResult<String> {
    let (words, sizes) = match text.split_once('(') {
        Some((words, rest)) => (words, rest.strip_suffix(')')),
        None => (text.as_str(), Some("")),
    };
    let plain = |part: &str, also: char| {
        part.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ' || c == also)
    };
    let name = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let one = !name.is_empty() && !name.contains(' ');
    let known = one || LONG_TYPES.iter().any(|t| t.eq_ignore_ascii_case(&name));
    if known && plain(words, '_') && sizes.is_some_and(|s| plain(s, ',')) {
        Ok(text)
    } else {
        Err(invalid(format!("{text} is not a data type")))
    }
}

/// A `PRIMARY KEY` or `UNIQUE` constraint, of a column or of `columns`.
fn constraint(value: Value, of_a_column: bool) -> SfResult<String> {
    let mut fields = Fields::new(value)?;
    let kind = fields.text("constraint_type")?.unwrap_or_default();
    let kind = kind.to_ascii_uppercase();
    if kind != "PRIMARY KEY" && kind != "UNIQUE" {
        return Err(SfError::not_supported(format!("the constraint {kind}")));
    }
    let name = fields.text("name")?.map(identifier).transpose()?;
    let mut text = name.map_or_else(String::new, |name| format!("CONSTRAINT {name} "));
    text.push_str(&kind);
    let columns = fields.list("column_names")?;
    if of_a_column && !columns.is_empty() {
        return Err(invalid("a column's constraint names no columns"));
    } else if !of_a_column {
        let _ = write!(text, " ({})", identifiers(columns)?);
    }
    fields.done()?;
    Ok(text)
}

fn column(value: Value) -> SfResult<String> {
    let mut fields = Fields::new(value)?;
    let name = fields.name()?;
    let ty = fields
        .text("datatype")?
        .ok_or_else(|| invalid(format!("column {name} has no datatype")))?;
    let mut text = format!("{name} {}", data_type(ty)?);
    if fields.flag("nullable")? == Some(false) {
        text.push_str(" NOT NULL");
    }
    if let Some(default) = fields.text("default")? {
        let _ = write!(text, " DEFAULT {default}");
    }
    let start = fields.number("autoincrement_start")?;
    let step = fields.number("autoincrement_increment")?;
    let autoincrement = fields.flag("autoincrement")?;
    if autoincrement == Some(false) && (start.is_some() || step.is_some()) {
        return Err(invalid("a start or increment without autoincrement"));
    }
    if autoincrement == Some(true) || start.is_some() || step.is_some() {
        let (start, step) = (start.unwrap_or(1), step.unwrap_or(1));
        let _ = write!(text, " AUTOINCREMENT START {start} INCREMENT {step}");
    }
    for value in fields.list("constraints")? {
        text.push(' ');
        text.push_str(&constraint(value, true)?);
    }
    if let Some(comment) = fields.text("comment")? {
        let _ = write!(text, " COMMENT {}", literal(&comment));
    }
    fields.done()?;
    Ok(text)
}

/// A schedule as `SCHEDULE` writes it.
fn schedule(value: Value) -> SfResult<String> {
    let mut fields = Fields::new(value)?;
    let kind = fields.text("schedule_type")?.unwrap_or_default();
    let text = match kind.as_str() {
        "CRON_TYPE" => {
            let expression = fields.text("cron_expr")?;
            let zone = fields.text("timezone")?;
            let (Some(expression), Some(zone)) = (expression, zone) else {
                return Err(invalid("a cron schedule needs cron_expr and timezone"));
            };
            format!("USING CRON {expression} {zone}")
        }
        "MINUTES_TYPE" => {
            let minutes = fields.number("minutes")?;
            let minutes = minutes.ok_or_else(|| invalid("a schedule needs minutes"))?;
            match fields.number("seconds")?.unwrap_or(0) {
                0 => format!("{minutes} MINUTE"),
                seconds => {
                    let all = minutes.checked_mul(60).and_then(|m| m.checked_add(seconds));
                    format!("{} SECONDS", all.ok_or_else(|| invalid("minutes"))?)
                }
            }
        }
        other => return Err(invalid(format!("schedule_type {other}"))),
    };
    fields.done()?;
    Ok(literal(&text))
}

/// The properties of a task, and the clauses after its comment. `above` is the
/// schema of the request, where the tasks that it names are, whatever the
/// session's current one is.
fn task(fields: &mut Fields, above: &[String]) -> SfResult<(String, String)> {
    let within = above.join(".");
    let mut properties = String::new();
    if let Some(warehouse) = fields.text("warehouse")? {
        let _ = write!(properties, " WAREHOUSE = {}", identifier(warehouse)?);
    }
    if let Some(value) = fields.take("schedule") {
        let _ = write!(properties, " SCHEDULE = {}", schedule(value)?);
    }
    if let Some(config) = fields.take("config") {
        let _ = write!(properties, " CONFIG = {}", literal(&config.to_string()));
    }
    for name in [
        "user_task_timeout_ms",
        "suspend_task_after_num_failures",
        "task_auto_retry_attempts",
    ] {
        if let Some(value) = fields.number(name)? {
            let _ = write!(properties, " {} = {value}", name.to_ascii_uppercase());
        }
    }
    if let Some(value) = fields.flag("allow_overlapping_execution")? {
        let _ = write!(properties, " ALLOW_OVERLAPPING_EXECUTION = {value}");
    }
    for name in [
        "error_integration",
        "user_task_managed_initial_warehouse_size",
    ] {
        if let Some(value) = fields.text(name)? {
            let name = name.to_ascii_uppercase();
            let _ = write!(properties, " {name} = {}", literal(&value));
        }
    }
    if let Some(parameters) = fields.take("session_parameters") {
        for (name, value) in Fields::new(parameters)?.0 {
            // Only the parameters of a session, so that none of these is
            // another property under this field.
            let parameter = session_parameter(&name)?.name;
            let value = match value {
                Value::String(text) => literal(&text),
                Value::Bool(flag) => flag.to_string(),
                Value::Number(number) => number.to_string(),
                _ => return Err(invalid(format!("the value of {parameter}"))),
            };
            let _ = write!(properties, " {parameter} = {value}");
        }
    }
    let mut last = String::new();
    let mut predecessors = Vec::new();
    for value in fields.list("predecessors")? {
        match value {
            Value::String(name) => {
                predecessors.push(format!("{within}.{}", identifier(name)?));
            }
            other => return Err(invalid(format!("{other} is not a name"))),
        }
    }
    if !predecessors.is_empty() {
        let _ = write!(last, " AFTER {}", predecessors.join(", "));
    }
    if let Some(root) = fields.text("finalize")? {
        // The statement would read `FINALIZE` as part of the definition.
        if !last.is_empty() {
            return Err(invalid("a task has predecessors or finalizes, not both"));
        }
        // Not qualified: the root is looked for beside the finalizer, and a
        // qualified name would not follow a clone or a rename of the schema.
        let _ = write!(last, " FINALIZE = {}", identifier(root)?);
    }
    if let Some(condition) = fields.text("condition")? {
        let _ = write!(last, " WHEN {condition}");
    }
    let definition = fields.text("definition")?;
    let definition = definition.ok_or_else(|| invalid("a task needs a definition"))?;
    let _ = write!(last, " AS {definition}");
    Ok((properties, last))
}

/// The properties of a warehouse.
fn warehouse(fields: &mut Fields) -> SfResult<String> {
    let mut after = String::new();
    for name in ["warehouse_size", "warehouse_type", "scaling_policy"] {
        if let Some(value) = fields.text(name)? {
            let name = name.to_ascii_uppercase();
            let _ = write!(after, " {name} = {}", literal(&value));
        }
    }
    for name in ["auto_suspend", "min_cluster_count", "max_cluster_count"] {
        if let Some(value) = fields.number(name)? {
            let _ = write!(after, " {} = {value}", name.to_ascii_uppercase());
        }
    }
    for name in ["auto_resume", "initially_suspended"] {
        if let Some(value) = fields.flag(name)? {
            let _ = write!(after, " {} = {value}", name.to_ascii_uppercase());
        }
    }
    Ok(after)
}

/// The words before the type of object for its `kind`.
fn transient(kind: Kind, value: Option<String>) -> SfResult<&'static str> {
    let value = value.unwrap_or_default().to_ascii_uppercase();
    match value.as_str() {
        "" | "PERMANENT" => Ok(""),
        "TRANSIENT" => Ok("TRANSIENT "),
        "TEMPORARY" if kind == Kind::Table => Ok("TEMPORARY "),
        _ => Err(SfError::not_supported(format!("the kind {value}"))),
    }
}

/// How an existing object of the name is treated.
#[derive(Debug, Clone, Copy, Default)]
enum CreateMode {
    #[default]
    Error,
    Replace,
    Keep,
}

impl CreateMode {
    fn of(text: Option<&str>) -> SfResult<Self> {
        match text {
            None | Some("errorIfExists") => Ok(Self::Error),
            Some("orReplace") => Ok(Self::Replace),
            Some("ifNotExists") => Ok(Self::Keep),
            Some(other) => Err(invalid(format!("createMode {other}"))),
        }
    }
}

/// What a stage's definition puts before `STAGE` and after its name.
fn stage_clauses(fields: &mut Fields, before: &mut &str, after: &mut String) -> SfResult<()> {
    // `snowflake.core` sends the kind with every stage.
    match fields.text("kind")?.as_deref() {
        None | Some("PERMANENT") => {}
        Some("TEMPORARY") => *before = "TEMPORARY ",
        Some(other) => return Err(SfError::not_supported(format!("the kind {other}"))),
    }
    if let Some(url) = fields.text("url")?.filter(|url| !url.is_empty()) {
        let _ = write!(after, " URL = {}", literal(&url));
    }
    // A fetched stage has it, so a client that makes one like it
    // sends it.
    if let Some(table) = fields.take("directory_table") {
        let mut table = Fields::new(table)?;
        let enable = table.flag("enable")?.unwrap_or(false);
        let refresh = table.flag("auto_refresh")?.unwrap_or(false);
        let on_create = table.flag("refresh_on_create")?.unwrap_or(true);
        table.done()?;
        // Nothing to say of a table that is as a stage has it anyway.
        if enable || refresh || !on_create {
            let word = |flag: bool| if flag { "TRUE" } else { "FALSE" };
            let _ = write!(
                after,
                " DIRECTORY = (ENABLE = {} AUTO_REFRESH = {}",
                word(enable),
                word(refresh)
            );
            if !on_create {
                after.push_str(" REFRESH_ON_CREATE = FALSE");
            }
            after.push(')');
        }
    }
    Ok(())
}

/// The `CREATE` statement for `definition`, an object of `kind` below `above`.
/// `query_kind` is the `kind` of the URL.
fn statement(
    kind: Kind,
    above: &[String],
    definition: Value,
    mode: CreateMode,
    query_kind: Option<String>,
) -> SfResult<String> {
    let mut fields = Fields::new(definition)?;
    let name = fields.name()?;
    let full = above.iter().chain([&name]).cloned().collect::<Vec<_>>();
    let mut before = "";
    if matches!(kind, Kind::Database | Kind::Schema | Kind::Table) {
        before = transient(kind, fields.text("kind")?.or(query_kind))?;
    } else if query_kind.is_some() {
        return Err(SfError::not_supported("the kind of this type of object"));
    }
    let mut after = String::new();
    // What a task has after its comment.
    let mut last = String::new();
    match kind {
        Kind::Task => (after, last) = task(&mut fields, above)?,
        Kind::Table => {
            let columns = fields.list("columns")?;
            if columns.is_empty() {
                return Err(invalid("a table needs columns"));
            }
            let columns = columns.into_iter().map(column);
            let mut parts = columns.collect::<SfResult<Vec<_>>>()?;
            for value in fields.list("constraints")? {
                parts.push(constraint(value, false)?);
            }
            let _ = write!(after, " ({})", parts.join(", "));
            let keys = fields.list("cluster_by")?;
            if !keys.is_empty() {
                let _ = write!(after, " CLUSTER BY ({})", identifiers(keys)?);
            }
        }
        Kind::View => {
            if fields.flag("secure")? == Some(true) {
                before = "SECURE ";
            }
            let mut columns = Vec::new();
            for value in fields.list("columns")? {
                let mut column = Fields::new(value)?;
                let mut text = column.name()?;
                if let Some(comment) = column.text("comment")? {
                    let _ = write!(text, " COMMENT {}", literal(&comment));
                }
                column.done()?;
                columns.push(text);
            }
            if !columns.is_empty() {
                let _ = write!(after, " ({})", columns.join(", "));
            }
        }
        Kind::Warehouse => after = warehouse(&mut fields)?,
        Kind::Schema => {
            // Managed access isn't kept, so only its absence can be asked for.
            if fields.flag("managed_access")? == Some(true) {
                return Err(SfError::not_supported("a schema with managed access"));
            }
        }
        // The data retention of a database or a schema is refused: the SQL
        // doesn't keep it.
        Kind::Database | Kind::Role => {}
        // `post` answers `404` before this.
        Kind::Procedure | Kind::Function => {
            return Err(SfError::not_supported("making a function or a procedure"));
        }
        Kind::Stage => stage_clauses(&mut fields, &mut before, &mut after)?,
    }
    if let Some(comment) = fields.text("comment")? {
        let _ = write!(after, " COMMENT = {}", literal(&comment));
    }
    if kind == Kind::View {
        let query = fields.text("query")?;
        let query = query.ok_or_else(|| invalid("a view needs a query"))?;
        let _ = write!(after, " AS {query}");
    }
    after.push_str(&last);
    fields.done()?;
    let (replace, keep) = match mode {
        CreateMode::Error => ("", ""),
        CreateMode::Replace => ("OR REPLACE ", ""),
        CreateMode::Keep => ("", "IF NOT EXISTS "),
    };
    Ok(format!(
        "CREATE {replace}{before}{} {keep}{}{after}",
        kind.keyword(),
        full.join(".")
    ))
}

/// The `SHOW` that lists a collection.
fn listing(kind: Kind, above: &[String]) -> String {
    let what = kind.keyword();
    match above {
        [] => format!("SHOW {what}S"),
        [database] => format!("SHOW {what}S IN DATABASE {database}"),
        _ => format!("SHOW {what}S IN SCHEMA {}", above.join(".")),
    }
}

/// An error as the REST API answers it.
pub(crate) fn failure(error: &SfError, query_id: Option<&str>) -> Response {
    let status = match error.code.as_str() {
        "002002" => StatusCode::CONFLICT,
        "002003" | "002043" => StatusCode::NOT_FOUND,
        "390101" | "390104" | "390111" => StatusCode::UNAUTHORIZED,
        _ if error.sqlstate == "42501" => StatusCode::FORBIDDEN,
        _ if error.sqlstate == "XX000" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    tracing::info!(code = %error.code, message = %error.message, "REST request failed");
    let body = json!({
        "message": error.message,
        "code": error.code,
        "error_code": error.code,
        "request_id": query_id,
    });
    (status, Json(body)).into_response()
}

pub(crate) fn not_found(path: &str) -> Response {
    let error = SfError::not_supported(format!("the REST resource /api/v2/{path}"));
    let body = json!({"message": error.message, "code": error.code, "error_code": error.code});
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

/// Runs one statement.
pub(crate) async fn run(
    state: AppState,
    token: String,
    sql: String,
) -> Result<QueryOutcome, QueryError> {
    let admitted = state.service.admit(&token, None)?;
    let open = state.open.statement(&sql);
    let request = run::Request {
        token,
        bytes: sql.len(),
        sql,
        binds: BTreeMap::new(),
        staged_at: None,
        describe_only: false,
        parameters: Vec::new(),
    };
    run::statement(state.service, open, admitted, request).await
}

pub(crate) fn text(cell: &Cell) -> Option<&str> {
    match cell {
        Cell::Text(text) => Some(text),
        _ => None,
    }
}

/// The names that a `SHOW` listed.
fn names(out: &QueryOutcome) -> Vec<String> {
    let at = out.columns.iter().position(|c| c.name == "name");
    let cells = at.into_iter().flat_map(|at| {
        out.rows
            .iter()
            .filter_map(move |row| row.get(at).and_then(text))
    });
    cells.map(str::to_string).collect()
}

/// `GET /api/v2/…`: the objects that can be read, or the names in another
/// collection. The CLI asks this to learn which URL makes an object of a type.
pub(crate) async fn get(
    State(state): State<AppState>,
    Path(path): Path<String>,
    Query(parameters): Query<rest_objects::Parameters>,
    headers: HeaderMap,
) -> Response {
    let token = match session_token(&headers) {
        Ok(token) => token.to_string(),
        Err(e) => return failure(&e, None),
    };
    let (kind, above) = match resource(&path) {
        Some(Resource::One(kind, names)) => {
            return rest_objects::fetch(state, token, kind, &names).await;
        }
        Some(Resource::Collection(
            kind @ (Kind::Database
            | Kind::Warehouse
            | Kind::Schema
            | Kind::Table
            | Kind::View
            | Kind::Stage
            | Kind::Task
            | Kind::Procedure
            | Kind::Function),
            above,
        )) => return rest_objects::list(state, token, kind, &above, parameters).await,
        Some(Resource::Collection(kind, above)) => (kind, above),
        None => return not_found(&path),
    };
    let out = match run(state, token, listing(kind, &above)).await {
        Ok(out) => out,
        Err(e) => return failure(&e.error, e.query_id.as_deref()),
    };
    let objects: Vec<Value> = names(&out)
        .iter()
        .map(|name| json!({"name": name}))
        .collect();
    Json(objects).into_response()
}

/// The statement for an action on a warehouse, as `warehouses/w:resume` asks.
fn action(path: &str, if_exists: Option<&str>) -> Option<SfResult<String>> {
    let (object, verb) = path.trim_end_matches('/').rsplit_once(':')?;
    let Some(Resource::One(Kind::Warehouse, names)) = resource(object) else {
        return None;
    };
    if !matches!(verb, "suspend" | "resume" | "use") {
        return None;
    }
    let name = names.join(".");
    let if_exists = match if_exists.map(|value| rest_objects::flag("ifExists", value)) {
        None => None,
        Some(Ok(flag)) => Some(flag),
        Some(Err(e)) => return Some(Err(e)),
    };
    let condition = if if_exists == Some(true) {
        "IF EXISTS "
    } else {
        ""
    };
    match verb {
        "suspend" => Some(Ok(format!("ALTER WAREHOUSE {condition}{name} SUSPEND"))),
        "resume" => Some(Ok(format!("ALTER WAREHOUSE {condition}{name} RESUME"))),
        // `USE` has no such words.
        "use" if if_exists.is_some() => Some(Err(SfError::not_supported("ifExists of :use"))),
        _ => Some(Ok(format!("USE WAREHOUSE {name}"))),
    }
}

/// The query string of a `POST`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateQuery {
    #[serde(rename = "createMode")]
    create_mode: Option<String>,
    kind: Option<String>,
    /// `snowflake.core` sends `False` with every table.
    #[serde(rename = "copyGrants")]
    copy_grants: Option<String>,
    /// Of an action, not of a `CREATE`.
    #[serde(rename = "ifExists")]
    if_exists: Option<String>,
}

/// `POST /api/v2/…`: makes the object that the body defines, or does an action
/// on a warehouse, which has no body.
pub(crate) async fn post(
    State(state): State<AppState>,
    Path(path): Path<String>,
    query: Result<Query<CreateQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = match session_token(&headers) {
        Ok(token) => token.to_string(),
        Err(e) => return failure(&e, None),
    };
    // What is not served is `404` whatever its parameters say, as `:execute`
    // of a task with its `retryLast`.
    // No function or procedure is made here.
    let served = matches!(resource(&path), Some(Resource::Collection(kind, _))
        if !matches!(kind, Kind::Procedure | Kind::Function))
        || action(&path, None).is_some();
    if !served {
        return not_found(&path);
    }
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejected) => return rejected.into_response(),
    };
    if let Some(sql) = action(&path, query.if_exists.as_deref()) {
        if query.create_mode.is_some() || query.kind.is_some() || query.copy_grants.is_some() {
            return failure(&SfError::not_supported("this parameter of an action"), None);
        }
        return match sql {
            Ok(sql) => status(state, token, sql).await,
            Err(e) => failure(&e, None),
        };
    }
    let Some(Resource::Collection(kind, above)) = resource(&path) else {
        return not_found(&path);
    };
    if query.if_exists.is_some() {
        return failure(&SfError::not_supported("ifExists of a POST"), None);
    }
    if query
        .copy_grants
        .is_some_and(|c| !c.eq_ignore_ascii_case("false"))
    {
        return failure(&SfError::not_supported("copyGrants"), None);
    }
    let sql = serde_json::from_slice(&body)
        .map_err(invalid)
        .and_then(|definition| {
            let mode = CreateMode::of(query.create_mode.as_deref())?;
            statement(kind, &above, definition, mode, query.kind)
        });
    let sql = match sql {
        Ok(sql) => sql,
        Err(e) => return failure(&e, None),
    };
    status(state, token, sql).await
}

/// Runs a statement and answers with its status.
pub(crate) async fn status(state: AppState, token: String, sql: String) -> Response {
    match run(state, token, sql).await {
        Ok(out) => {
            let status = out.rows.first().and_then(|row| row.first()).and_then(text);
            Json(json!({"status": status})).into_response()
        }
        Err(e) => failure(&e.error, e.query_id.as_deref()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sql(kind: Kind, above: &[&str], definition: Value) -> SfResult<String> {
        let above: Vec<String> = above.iter().map(ToString::to_string).collect();
        statement(kind, &above, definition, CreateMode::Error, None)
    }

    #[test]
    fn paths_name_collections_at_their_depth() {
        let tables = |names: &[&str]| {
            let above = names.iter().map(ToString::to_string).collect();
            Some(Resource::Collection(Kind::Table, above))
        };
        assert_eq!(
            resource("databases/d/schemas/s/tables/"),
            tables(&["d", "s"])
        );
        assert_eq!(resource("tables/"), None);
        assert_eq!(resource("databases/d/tables/"), None);
        assert_eq!(resource("databases/d;x/schemas"), None);
        assert_eq!(resource("tasks"), None);
        assert_eq!(resource("databases/d/schemas/s/streams/x"), None);
        assert_eq!(
            resource("warehouses/w"),
            Some(Resource::One(Kind::Warehouse, vec!["w".to_string()]))
        );
    }

    #[test]
    fn an_action_of_a_warehouse_is_one_statement() {
        let asked = |path, if_exists| action(path, if_exists).map(|a| a.unwrap());
        assert_eq!(
            asked("warehouses/w:suspend", None).unwrap(),
            "ALTER WAREHOUSE w SUSPEND"
        );
        assert_eq!(
            asked("warehouses/\"a:b\":resume", Some("True")).unwrap(),
            "ALTER WAREHOUSE IF EXISTS \"a:b\" RESUME"
        );
        assert_eq!(asked("warehouses/w:use", None).unwrap(), "USE WAREHOUSE w");
        assert!(action("warehouses/w:use", Some("true")).unwrap().is_err());
        assert!(action("warehouses/w:resume", Some("x")).unwrap().is_err());
        assert!(action("warehouses/w:abort", Some("x")).is_none());
        for none in ["warehouses/w", "warehouses/w:abort", "warehouses/\"a:use\""] {
            assert!(action(none, None).is_none(), "{none}");
        }
    }

    #[test]
    fn a_routine_is_named_with_its_argument_types() {
        let at = |path: &str| resource(&format!("databases/d/schemas/s/{path}"));
        let one = |kind, name: &str| {
            let names = ["d", "s", name].map(str::to_string).to_vec();
            Some(Resource::One(kind, names))
        };
        assert_eq!(
            at("procedures/p(int, varchar)"),
            one(Kind::Procedure, "\"P\"(NUMBER, VARCHAR)")
        );
        assert_eq!(
            at("user-defined-functions/\"a b\"()"),
            one(Kind::Function, "\"a b\"()")
        );
        for none in [
            "procedures/p",
            "procedures/x.p()",
            "procedures/p(int); drop database d",
            "procedures/p(int) as 'x'",
            "procedures/p('a''); drop database d --')",
            "functions/f()",
        ] {
            assert_eq!(at(none), None, "{none}");
        }
    }

    #[test]
    fn a_definition_is_one_create_statement() {
        let table = json!({"name": "t", "kind": "transient", "columns": [
            {"name": "i", "datatype": "number(10, 0)", "autoincrement_start": 5},
        ]});
        assert_eq!(
            sql(Kind::Table, &["d", "s"], table).unwrap(),
            "CREATE TRANSIENT TABLE d.s.t (i number(10, 0) AUTOINCREMENT START 5 INCREMENT 1)"
        );
        let warehouse = json!({"name": "w", "warehouse_size": "XSMALL", "auto_resume": "true"});
        assert_eq!(
            sql(Kind::Warehouse, &[], warehouse).unwrap(),
            "CREATE WAREHOUSE w WAREHOUSE_SIZE = 'XSMALL' AUTO_RESUME = true"
        );
        let role = json!({"name": "\"a \"\"b\"\"\"", "comment": "it's"});
        assert_eq!(
            sql(Kind::Role, &[], role).unwrap(),
            "CREATE ROLE \"a \"\"b\"\"\" COMMENT = 'it''s'"
        );
    }

    /// `snowflake.core` sends `managed_access` with every schema.
    #[test]
    fn a_schema_may_say_that_access_is_not_managed() {
        let schema = |managed| json!({"name": "s", "managed_access": managed});
        assert_eq!(
            sql(Kind::Schema, &["d"], schema(false)).unwrap(),
            "CREATE SCHEMA d.s"
        );
        assert!(sql(Kind::Schema, &["d"], schema(true)).is_err());
    }

    /// `snowflake.core` sends the `kind` of a stage, and its `url`.
    #[test]
    fn a_stage_has_a_kind_and_may_be_external() {
        let stage = json!({"name": "s", "kind": "PERMANENT", "url": "s3://b/it's/"});
        assert_eq!(
            sql(Kind::Stage, &["d", "p"], stage).unwrap(),
            r"CREATE STAGE d.p.s URL = 's3://b/it''s/'"
        );
        assert!(sql(Kind::Stage, &["d", "p"], json!({"name": "s", "kind": "X"})).is_err());
        let fetched = |enable: bool| {
            json!({"name": "s", "directory_table": {"enable": enable, "refresh_on_create": true,
                "auto_refresh": false, "notification_integration": null}})
        };
        assert_eq!(
            sql(Kind::Stage, &["d", "p"], fetched(false)).unwrap(),
            "CREATE STAGE d.p.s"
        );
        assert_eq!(
            sql(Kind::Stage, &["d", "p"], fetched(true)).unwrap(),
            "CREATE STAGE d.p.s DIRECTORY = (ENABLE = TRUE AUTO_REFRESH = FALSE)"
        );
        let later =
            json!({"name": "s", "directory_table": {"enable": true, "refresh_on_create": false}});
        assert_eq!(
            sql(Kind::Stage, &["d", "p"], later).unwrap(),
            "CREATE STAGE d.p.s DIRECTORY = (ENABLE = TRUE AUTO_REFRESH = FALSE REFRESH_ON_CREATE = FALSE)"
        );
        let queue = json!({"name": "s", "directory_table": {"aws_sns_topic": "t"}});
        assert!(sql(Kind::Stage, &["d", "p"], queue).is_err());
    }

    #[test]
    fn a_task_is_one_statement_of_its_fields() {
        let task = json!({"name": "t", "warehouse": "w", "comment": "c",
            "schedule": {"schedule_type": "MINUTES_TYPE", "minutes": 1, "seconds": 30},
            "config": {"k": "it's"}, "session_parameters": {"timezone": "UTC", "USE_CACHED_RESULT": false},
            "user_task_timeout_ms": 5, "allow_overlapping_execution": true,
            "predecessors": ["a", "\"b c\""], "condition": "1 = 1", "definition": "SELECT 1"});
        assert_eq!(
            sql(Kind::Task, &["d", "s"], task).unwrap(),
            "CREATE TASK d.s.t WAREHOUSE = w SCHEDULE = '90 SECONDS' CONFIG = '{\"k\":\"it''s\"}' \
             USER_TASK_TIMEOUT_MS = 5 ALLOW_OVERLAPPING_EXECUTION = true USE_CACHED_RESULT = false \
             TIMEZONE = 'UTC' COMMENT = 'c' AFTER d.s.a, d.s.\"b c\" WHEN 1 = 1 AS SELECT 1"
        );
        let cron = json!({"name": "t", "definition": "SELECT 1", "schedule":
            {"schedule_type": "CRON_TYPE", "cron_expr": "0 9 * * *", "timezone": "UTC"}});
        assert_eq!(
            sql(Kind::Task, &["d", "s"], cron).unwrap(),
            "CREATE TASK d.s.t SCHEDULE = 'USING CRON 0 9 * * * UTC' AS SELECT 1"
        );
        for refused in [
            json!({"name": "t"}),
            json!({"name": "t", "definition": "SELECT 1", "session_parameters": {"WAREHOUSE": "w"}}),
            json!({"name": "t", "definition": "SELECT 1", "warehouse": "w x"}),
            json!({"name": "t", "definition": "SELECT 1", "target_completion_interval": {}}),
            json!({"name": "t", "definition": "SELECT 1", "predecessors": ["a"], "finalize": "r"}),
        ] {
            assert!(
                sql(Kind::Task, &["d", "s"], refused.clone()).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn the_root_of_a_finalizer_stays_a_short_name() {
        let task = json!({"name": "t", "finalize": "a", "definition": "SELECT 1"});
        assert_eq!(
            sql(Kind::Task, &["d", "s"], task).unwrap(),
            "CREATE TASK d.s.t FINALIZE = a AS SELECT 1"
        );
    }

    #[test]
    fn names_and_types_cannot_hold_more_sql() {
        for definition in [
            json!({"name": "a b"}),
            json!({"name": "\"a\" x \""}),
            json!({"name": "a", "columns": [{"name": "i", "datatype": "int) select (1"}]}),
            json!({"name": "a", "columns": [{"name": "i", "datatype": "int, j int"}]}),
            json!({"name": "a", "columns": [{"name": "i", "datatype": "int primary key"}]}),
            json!({"name": "a", "columns": [{"name": "i", "datatype": "varchar collate x"}]}),
            json!({"name": "a", "columns": [{"name": "i", "datatype": "int", "autoincrement": false,
                "autoincrement_start": 5}]}),
            json!({"name": "a", "columns": [{"name": "i", "datatype": "int", "constraints":
                [{"constraint_type": "UNIQUE", "column_names": ["j"]}]}]}),
            json!({"name": "a", "data_retention_time_in_days": 7,
                "columns": [{"name": "i", "datatype": "int"}]}),
        ] {
            assert!(
                sql(Kind::Table, &["d", "s"], definition.clone()).is_err(),
                "{definition}"
            );
        }
    }
}
