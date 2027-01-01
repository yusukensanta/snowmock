//! Type-specific behaviour (fidelity L2) for warehouses, roles and users,
//! the objects the Terraform provider reads back first (issue #50).
//!
//! Generic objects (see `object_types.rs`) keep their `KEY = value` properties
//! as written. For these three types snowmock also:
//! - validates and normalises properties ([`normalize`]), so equivalent spellings
//!   (`'x-small'`, `XSMALL`) store the same value and SHOW prints Snowflake's
//!   form (`X-Small`) — otherwise Terraform would see drift;
//! - fills in Snowflake's defaults for unset properties when showing them;
//! - returns each command's real SHOW / DESCRIBE columns (golden lists in
//!   `registry/schemas/`).
//!
//! State snowmock tracks itself (a warehouse's `STARTED`/`SUSPENDED` state and
//! timestamps) lives under lower-case `snowmock.*` keys, which no statement can
//! set: the parser upper-cases every user key.

use std::collections::BTreeMap;
use std::fmt::Write;

use snowmock_core::{SfError, SfResult, SfType, Timestamp, Value};

use crate::model::{ColumnDef, Table, TableKind};
use crate::object::CatalogObject;
use crate::show::{ShowColumn, ShowResult, ltz, number, number9, text};

/// Warehouse state key (`STARTED` or `SUSPENDED`).
pub const STATE: &str = "snowmock.state";
/// When the warehouse last resumed (micros since the epoch).
pub const RESUMED_ON: &str = "snowmock.resumed_on";
/// When the object was last altered (micros since the epoch).
pub const UPDATED_ON: &str = "snowmock.updated_on";
/// The user of the last statement that created or changed the object.
pub const CHANGED_BY: &str = "snowmock.changed_by";
/// The statement that created a view, as the client sent it.
pub const TEXT: &str = "snowmock.text";
/// Where the view's name is in [`TEXT`], as `start:end` in bytes.
pub const TEXT_NAME: &str = "snowmock.text_name";
/// Where the `COMMENT = '...'` clause is in [`TEXT`], with one blank behind it.
pub const TEXT_COMMENT: &str = "snowmock.text_comment";
/// The policies whose text `GET_DDL` writes.
pub const POLICIES: [&str; 2] = ["MASKING POLICY", "ROW ACCESS POLICY"];
/// `TRUE` for a stream, task, pipe, tag or one of [`POLICIES`] whose definition is
/// its text as written; an older version wrote it out from the tokens, which lose
/// a string's escapes. A tag or policy loses it with an `ALTER` that changes
/// nothing here, since its text is then not what Snowflake has.
pub const AS_WRITTEN: &str = "snowmock.as_written";
/// The full names of what the statement of a stream (its source) or a task (its
/// predecessors) names, as they were resolved when it ran: the session's
/// database and schema complete them, which nothing keeps. The parts of a name
/// are separated by U+001F, names by U+001E.
pub const REFERS: &str = "snowmock.refers";

/// The full name of a stream's source where [`REFERS`] doesn't have it: a stage,
/// `AT`, `BEFORE`. `SHOW STREAMS` alone reads it. Its parts are separated as
/// those of [`REFERS`].
pub const SOURCE: &str = "snowmock.source";

/// The columns a view had when it was created, as JSON.
const COLUMNS: &str = "snowmock.columns";

/// One of [`COLUMNS`].
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredViewColumn {
    name: String,
    ty: String,
    nullable: bool,
    comment: Option<String>,
}

fn span(properties: &BTreeMap<String, String>, key: &str) -> Option<(usize, usize)> {
    let (start, end) = properties.get(key)?.split_once(':')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

/// The words that are quoted as names, as recorded.
const RESERVED: &[&str] = &[
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "BETWEEN",
    "BY",
    "CHECK",
    "COLUMN",
    "CONNECT",
    "CONSTRAINT",
    "CREATE",
    "CURRENT",
    "DELETE",
    "DISTINCT",
    "DROP",
    "ELSE",
    "EXISTS",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INCREMENT",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "LIKE",
    "MINUS",
    "NOT",
    "NULL",
    "OF",
    "ON",
    "OR",
    "ORDER",
    "PRIMARY",
    "QUALIFY",
    "REGEXP",
    "REVOKE",
    "RLIKE",
    "ROW",
    "ROWS",
    "SAMPLE",
    "SELECT",
    "SET",
    "SOME",
    "START",
    "TABLE",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TRIGGER",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "VALUES",
    "WHENEVER",
    "WHERE",
    "WITH",
];

/// A name as a statement writes it: in quotes unless it can stand without.
#[must_use]
pub fn written_name(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '$');
    if plain && !RESERVED.contains(&name) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// A comment as the text of a view writes it: escaped as a Java string is, with
/// a doubled `'` (recorded 2026-12-30). DEL stays as it is.
fn escaped(comment: &str) -> String {
    let mut out = String::with_capacity(comment.len());
    for unit in comment.encode_utf16() {
        match unit {
            0x08 => out.push_str(r"\b"),
            0x09 => out.push_str(r"\t"),
            0x0a => out.push_str(r"\n"),
            0x0c => out.push_str(r"\f"),
            0x0d => out.push_str(r"\r"),
            0x22 => out.push_str("\\\""),
            0x27 => out.push_str("''"),
            0x5c => out.push_str(r"\\"),
            0x20..=0x7f => out.extend(char::from_u32(unit.into())),
            _ => {
                // Writing to a `String` doesn't fail.
                let _ = write!(out, "\\u{unit:04X}");
            }
        }
    }
    out
}

/// The statement that created `view`, as `SHOW VIEWS` has it, or as
/// `INFORMATION_SCHEMA.VIEWS` does (`in_schema`): its `COMMENT` clause has the
/// comment the view has now, and is left out of the latter (recorded
/// 2026-12-26).
#[must_use]
pub fn view_text(view: &CatalogObject, in_schema: bool) -> Option<String> {
    let text = view.properties.get(TEXT)?;
    let Some((start, end)) = span(&view.properties, TEXT_COMMENT) else {
        return Some(text.clone());
    };
    let (Some(before), Some(after)) = (text.get(..start), text.get(end..)) else {
        return Some(text.clone());
    };
    let clause = match &view.comment {
        Some(comment) if !in_schema => {
            format!("comment = '{}' ", escaped(comment))
        }
        _ => String::new(),
    };
    Some(format!("{before}{clause}{after}"))
}

/// Writes the new name of a renamed view into its text, without its database
/// and schema, as Snowflake does.
pub fn rename_view_text(properties: &mut BTreeMap<String, String>, name: &str) {
    let (Some(text), Some((start, end))) = (properties.get(TEXT), span(properties, TEXT_NAME))
    else {
        return;
    };
    let (Some(before), Some(after)) = (text.get(..start), text.get(end..)) else {
        return;
    };
    let written = written_name(name);
    let text = format!("{before}{written}{after}");
    let comment = span(properties, TEXT_COMMENT).map(|(from, to)| {
        // The clause is behind the name.
        let moved = |at: usize| at + written.len() + start - end;
        format!("{}:{}", moved(from), moved(to))
    });
    properties.insert(TEXT.into(), text);
    properties.insert(
        TEXT_NAME.into(),
        format!("{start}:{}", start + written.len()),
    );
    if let Some(comment) = comment {
        properties.insert(TEXT_COMMENT.into(), comment);
    }
}

/// Keeps `columns` as those of the view with `properties`.
///
/// # Errors
/// When they can't be written.
pub fn keep_view_columns(
    properties: &mut BTreeMap<String, String>,
    columns: &[ColumnDef],
) -> SfResult<()> {
    let stored: Vec<StoredViewColumn> = columns
        .iter()
        .map(|c| StoredViewColumn {
            name: c.name.clone(),
            ty: c.ty.to_string(),
            nullable: c.nullable,
            comment: c.comment.clone(),
        })
        .collect();
    let json = serde_json::to_string(&stored).map_err(|e| SfError::internal(e.to_string()))?;
    properties.insert(COLUMNS.to_string(), json);
    Ok(())
}

/// The columns the view `object` had when it was created; `None` when they
/// weren't kept.
///
/// # Errors
/// When what is stored can't be read, and `SNOWMOCK-0001` for a type that this
/// version doesn't know.
pub fn view_columns(object: &CatalogObject) -> SfResult<Option<Vec<ColumnDef>>> {
    let columns = listed_view_columns(object)?;
    if let Some(columns) = &columns {
        crate::model::check_types(columns, || object.key.qualified())?;
    }
    Ok(columns)
}

/// [`view_columns`] for a list, or for their names alone: one can have an
/// unknown type.
///
/// # Errors
/// When what is stored can't be read.
pub fn listed_view_columns(object: &CatalogObject) -> SfResult<Option<Vec<ColumnDef>>> {
    let Some(json) = object.properties.get(COLUMNS) else {
        return Ok(None);
    };
    let stored: Vec<StoredViewColumn> =
        serde_json::from_str(json).map_err(|e| SfError::internal(e.to_string()))?;
    let columns = stored.into_iter().zip(1..).map(|(c, id)| ColumnDef {
        id,
        nullable: c.nullable,
        comment: c.comment,
        ..ColumnDef::new(c.name, SfType::stored(&c.ty))
    });
    Ok(Some(columns.collect()))
}

/// The views among `objects` whose columns were kept, each as a table with
/// them, for the lists that show the columns of both. Not one with the name of
/// one of the `tables`, which is what the name means.
///
/// # Errors
/// As [`listed_view_columns`].
pub fn views_as_tables(objects: Vec<CatalogObject>, hidden: &[Table]) -> SfResult<Vec<Table>> {
    let taken = |key: &crate::ObjectKey| {
        hidden.iter().any(|t| {
            Some(&t.database) == key.database.as_ref()
                && Some(&t.schema) == key.schema.as_ref()
                && t.name == key.name
        })
    };
    let mut tables = Vec::new();
    for object in objects {
        let Some(columns) = listed_view_columns(&object)? else {
            continue;
        };
        // A temporary view is listed beside the table it hides.
        if taken(&object.key) && !crate::information_schema::is_temporary_view(&object) {
            continue;
        }
        tables.push(Table {
            database: object.key.database.unwrap_or_default(),
            schema: object.key.schema.unwrap_or_default(),
            name: object.key.name,
            kind: TableKind::Permanent,
            created_on: object.created_on,
            owner: object.owner,
            comment: object.comment,
            columns,
            constraints: Vec::new(),
            changed: None,
            settings: crate::TableSettings::default(),
        });
    }
    Ok(tables)
}

/// Whether `kind` (a storage type name) has type-specific behaviour.
#[must_use]
pub fn is_typed(kind: &str) -> bool {
    matches!(kind, "WAREHOUSE" | "ROLE" | "USER" | crate::sequence::KIND)
}

// Errors for invalid values, as recorded on a real account (#118). Each kind
// of failure has its own code. Messages name the key upper-cased: Snowflake
// echoes some keys as the statement spelled them, which the parser does not keep.

/// `001008`: a value of the wrong type (`'abc'` for a number, `'maybe'` for a
/// boolean), or a number outside the 32-bit range.
fn wrong_type(key: &str, value: &str) -> SfError {
    crate::parameters::invalid_value(key, &crate::parameters::as_written(value))
}

/// `001422`: a value of the right type that the property does not allow.
fn not_allowed(key: &str, value: &str) -> SfError {
    SfError::new(
        "001422",
        "22023",
        format!("SQL compilation error:\ninvalid value '{value}' for property '{key}'"),
    )
}

fn boolean(props: &mut BTreeMap<String, String>, key: &str) -> SfResult<()> {
    if let Some(v) = props.get_mut(key) {
        *v = match v.to_ascii_uppercase().as_str() {
            "TRUE" => "TRUE".to_string(),
            "FALSE" => "FALSE".to_string(),
            _ => return Err(wrong_type(key, v)),
        };
    }
    Ok(())
}

/// The value of an integer property, if set. Snowflake takes any 32-bit
/// integer here; ranges are checked by the caller.
fn integer(props: &BTreeMap<String, String>, key: &str) -> SfResult<Option<i64>> {
    props
        .get(key)
        .map(|v| {
            v.parse::<i32>()
                .map(i64::from)
                .map_err(|_| wrong_type(key, v))
        })
        .transpose()
}

/// An integer property that must lie in `min..=max` (`001422` otherwise).
fn bounded(props: &BTreeMap<String, String>, key: &str, min: i64, max: i64) -> SfResult<()> {
    match integer(props, key)? {
        Some(n) if !(min..=max).contains(&n) => Err(not_allowed(key, &n.to_string())),
        _ => Ok(()),
    }
}

fn one_of(props: &mut BTreeMap<String, String>, key: &str, allowed: &[&str]) -> SfResult<()> {
    if let Some(v) = props.get_mut(key) {
        let upper = v.to_ascii_uppercase();
        if !allowed.contains(&upper.as_str()) {
            return Err(not_allowed(key, v));
        }
        *v = upper;
    }
    Ok(())
}

/// Warehouse sizes: canonical key and how SHOW prints it.
const SIZES: &[(&str, &str, &[&str])] = &[
    ("XSMALL", "X-Small", &["XSMALL", "X-SMALL"]),
    ("SMALL", "Small", &["SMALL"]),
    ("MEDIUM", "Medium", &["MEDIUM"]),
    ("LARGE", "Large", &["LARGE"]),
    ("XLARGE", "X-Large", &["XLARGE", "X-LARGE"]),
    ("XXLARGE", "2X-Large", &["XXLARGE", "X2LARGE", "2X-LARGE"]),
    ("XXXLARGE", "3X-Large", &["XXXLARGE", "X3LARGE", "3X-LARGE"]),
    ("X4LARGE", "4X-Large", &["X4LARGE", "4X-LARGE"]),
    ("X5LARGE", "5X-Large", &["X5LARGE", "5X-LARGE"]),
    ("X6LARGE", "6X-Large", &["X6LARGE", "6X-LARGE"]),
];

/// Validates and normalises the properties of a typed object named `name`,
/// in place. Call it with the full property map after every CREATE or ALTER.
///
/// # Errors
/// Snowflake's code for each kind of invalid value (recorded, #118):
/// `001008` (wrong type), `001420`/`001421` (warehouse type and size),
/// `001422` (value not allowed), `001817` (statement timeout out of range),
/// `090074`/`090075` (cluster counts).
pub fn normalize(kind: &str, name: &str, props: &mut BTreeMap<String, String>) -> SfResult<()> {
    match kind {
        "WAREHOUSE" => warehouse(name, props)?,
        "USER" => user(props)?,
        crate::sequence::KIND => return crate::sequence::normalize(props),
        _ => return Ok(()),
    }
    // Parameters set on the object (e.g. TIMEZONE on a user) are typed too.
    crate::parameters::normalize(props)
}

/// The most clusters a warehouse may have.
const MAX_CLUSTERS: i64 = 300;

fn warehouse(name: &str, props: &mut BTreeMap<String, String>) -> SfResult<()> {
    if let Some(v) = props.get_mut("WAREHOUSE_SIZE") {
        let upper = v.to_ascii_uppercase();
        let (key, _, _) = SIZES
            .iter()
            .find(|(_, _, spellings)| spellings.contains(&upper.as_str()))
            .ok_or_else(|| {
                SfError::new(
                    "001421",
                    "22023",
                    format!(
                        "SQL compilation error:\ninvalid type of property '{v}' for 'WAREHOUSE_SIZE'"
                    ),
                )
            })?;
        *v = (*key).to_string();
    }
    if let Some(v) = props.get_mut("WAREHOUSE_TYPE") {
        let upper = v.to_ascii_uppercase().replace('_', "-");
        if upper != "STANDARD" && upper != "SNOWPARK-OPTIMIZED" {
            return Err(SfError::new(
                "001420",
                "22023",
                format!("SQL compilation error:\ninvalid property '{v}' for 'WAREHOUSE_TYPE'"),
            ));
        }
        *v = upper;
    }
    for key in [
        "AUTO_RESUME",
        "INITIALLY_SUSPENDED",
        "ENABLE_QUERY_ACCELERATION",
    ] {
        boolean(props, key)?;
    }
    one_of(props, "SCALING_POLICY", &["STANDARD", "ECONOMY"])?;
    if let Some(v) = props.get("GENERATION")
        && v != "1"
        && v != "2"
    {
        // Snowflake swaps the value and the key in this message (recorded).
        return Err(not_allowed(v, "GENERATION"));
    }
    // Any 32-bit integer, negative ones included (recorded).
    integer(props, "AUTO_SUSPEND")?;
    let mut counts = [1, 1];
    for (count, key) in counts
        .iter_mut()
        .zip(["MIN_CLUSTER_COUNT", "MAX_CLUSTER_COUNT"])
    {
        let Some(n) = integer(props, key)? else {
            continue;
        };
        if n < 1 {
            return Err(not_allowed(key, &n.to_string()));
        }
        if n > MAX_CLUSTERS {
            return Err(SfError::new(
                "090074",
                "22000",
                format!(
                    "Maximum number of clusters for warehouse '{name}' exceeded, requested {n} and limit is {MAX_CLUSTERS}."
                ),
            ));
        }
        *count = n;
    }
    if counts[0] > counts[1] {
        return Err(SfError::new(
            "090075",
            "22000",
            format!(
                "Maximum cluster count of warehouse '{name}' cannot be lower than minimum cluster count"
            ),
        ));
    }
    bounded(props, "QUERY_ACCELERATION_MAX_SCALE_FACTOR", 0, 100)?;
    // 32-bit integers; their ranges are parameter rules
    // (`parameters::check`), shared with ALTER USER and login.
    for key in [
        "MAX_CONCURRENCY_LEVEL",
        "STATEMENT_QUEUED_TIMEOUT_IN_SECONDS",
        "STATEMENT_TIMEOUT_IN_SECONDS",
    ] {
        integer(props, key)?;
    }
    // Only affects the resize itself; Snowflake does not keep it.
    props.remove("WAIT_FOR_COMPLETION");
    Ok(())
}

fn user(props: &mut BTreeMap<String, String>) -> SfResult<()> {
    for key in ["MUST_CHANGE_PASSWORD", "DISABLED", "EXT_AUTHN_DUO"] {
        boolean(props, key)?;
    }
    // Negative DAYS_TO_EXPIRY is accepted (recorded); the other two are
    // assumed to be the same.
    for key in ["DAYS_TO_EXPIRY", "MINS_TO_UNLOCK", "MINS_TO_BYPASS_MFA"] {
        integer(props, key)?;
    }
    one_of(
        props,
        "TYPE",
        &["PERSON", "SERVICE", "LEGACY_SERVICE", "NULL"],
    )?;
    if props.get("TYPE").is_some_and(|t| t == "NULL") {
        props.remove("TYPE");
    }
    Ok(())
}

fn prop<'a>(o: &'a CatalogObject, key: &str) -> Option<&'a str> {
    o.properties.get(key).map(String::as_str)
}

fn flag(o: &CatalogObject, key: &str, default: bool) -> Value {
    let on = prop(o, key).map_or(default, |v| v == "TRUE");
    Value::text(if on { "true" } else { "false" })
}

fn int(v: i64) -> Value {
    Value::Number {
        unscaled: i128::from(v),
        scale: 0,
    }
}

fn int_prop(o: &CatalogObject, key: &str, default: i64) -> Value {
    int(prop(o, key).and_then(|v| v.parse().ok()).unwrap_or(default))
}

fn micros(o: &CatalogObject, key: &str) -> Value {
    prop(o, key)
        .and_then(|v| v.parse().ok())
        .map_or(Value::Null, |m| {
            Value::timestamp_ltz(Timestamp::from_micros(m))
        })
}

fn yn(b: bool) -> Value {
    Value::text(if b { "Y" } else { "N" })
}

/// Whether a warehouse is Snowpark-optimized.
fn snowpark(o: &CatalogObject) -> bool {
    prop(o, "WAREHOUSE_TYPE") == Some("SNOWPARK-OPTIMIZED")
}

/// SHOW's size for a warehouse, with the type's default.
fn size(o: &CatalogObject) -> &'static str {
    let key = prop(o, "WAREHOUSE_SIZE").unwrap_or(if snowpark(o) { "MEDIUM" } else { "XSMALL" });
    SIZES
        .iter()
        .find(|(k, _, _)| *k == key)
        .map_or("X-Small", |(_, shown, _)| shown)
}

/// `SHOW WAREHOUSES` columns.
pub const SHOW_WAREHOUSES: &[ShowColumn] = &[
    text("name"),
    text("state"),
    text("type"),
    text("size"),
    number9("min_cluster_count"),
    number9("max_cluster_count"),
    number9("started_clusters"),
    number9("running"),
    number9("queued"),
    text("is_default"),
    text("is_current"),
    number9("auto_suspend"),
    text("auto_resume"),
    text("available"),
    text("provisioning"),
    text("quiescing"),
    text("other"),
    ltz("created_on"),
    ltz("resumed_on"),
    ltz("updated_on"),
    text("owner"),
    text("comment"),
    text("enable_query_acceleration"),
    number9("query_acceleration_max_scale_factor"),
    text("resource_monitor"),
    number9("actives"),
    number9("pendings"),
    number9("failed"),
    number9("suspended"),
    text("uuid"),
    text("scaling_policy"),
    text("owner_role_type"),
    text("resource_constraint"),
    text("generation"),
    number9("query_throughput_multiplier"),
    text("max_query_performance_level"),
    text("disabled_reasons"),
    text("tables"),
];

/// `SHOW ROLES` columns.
pub const SHOW_ROLES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("is_default"),
    text("is_current"),
    text("is_inherited"),
    number("assigned_to_users"),
    number("granted_to_roles"),
    number("granted_roles"),
    text("owner"),
    text("comment"),
    text("is_from_organization_user_group"),
];

/// `SHOW USERS` columns.
pub const SHOW_USERS: &[ShowColumn] = &[
    text("name"),
    ltz("created_on"),
    text("login_name"),
    text("display_name"),
    text("first_name"),
    text("last_name"),
    text("email"),
    text("mins_to_unlock"),
    text("days_to_expiry"),
    text("comment"),
    text("disabled"),
    text("must_change_password"),
    text("snowflake_lock"),
    text("default_warehouse"),
    text("default_namespace"),
    text("default_role"),
    text("default_secondary_roles"),
    text("ext_authn_duo"),
    text("ext_authn_uid"),
    text("mins_to_bypass_mfa"),
    text("owner"),
    ltz("last_success_login"),
    ltz("expires_at_time"),
    ltz("locked_until_time"),
    text("has_password"),
    text("has_rsa_public_key"),
    text("type"),
    text("has_mfa"),
    text("has_pat"),
    text("has_workload_identity"),
    text("allowed_interfaces"),
    text("is_from_organization_user"),
];

/// `DESCRIBE USER` columns.
pub const DESCRIBE_USER: &[ShowColumn] = &[
    text("property"),
    text("value"),
    text("default"),
    text("description"),
];

/// `DESCRIBE WAREHOUSE` columns.
pub const DESCRIBE_WAREHOUSE: &[ShowColumn] = &[ltz("created_on"), text("name"), text("kind")];

/// The session's current role and warehouse, for `is_current`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Session<'a> {
    /// Current role.
    pub role: Option<&'a str>,
    /// Current warehouse.
    pub warehouse: Option<&'a str>,
}

/// A stable numeric id for SHOW's (internal) `uuid` column, derived from the
/// name and creation time. Never NULL: drivers scan it into a plain string.
fn uuid(o: &CatalogObject) -> String {
    // FNV-1a: deterministic across runs and platforms, unlike std's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in o
        .key
        .name
        .bytes()
        .chain(o.created_on.as_micros().to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash % 10_000_000_000).to_string()
}

fn warehouse_row(o: &CatalogObject, s: Session<'_>) -> Vec<Value> {
    let started = prop(o, STATE) != Some("SUSPENDED");
    vec![
        Value::text(&o.key.name),
        Value::text(if started { "STARTED" } else { "SUSPENDED" }),
        Value::text(prop(o, "WAREHOUSE_TYPE").unwrap_or("STANDARD")),
        Value::text(size(o)),
        int_prop(o, "MIN_CLUSTER_COUNT", 1),
        int_prop(o, "MAX_CLUSTER_COUNT", 1),
        int(i64::from(started)),
        int(0),
        int(0),
        yn(false),
        yn(s.warehouse == Some(o.key.name.as_str())),
        int_prop(o, "AUTO_SUSPEND", 600),
        flag(o, "AUTO_RESUME", true),
        Value::text(if started { "100" } else { "" }),
        Value::text(""),
        Value::text(""),
        Value::text(""),
        Value::timestamp_ltz(o.created_on),
        // Never NULL: a warehouse that was never resumed reports its creation
        // time (the Terraform provider scans this into a non-null time).
        prop(o, RESUMED_ON).map_or_else(
            || Value::timestamp_ltz(o.created_on),
            |_| micros(o, RESUMED_ON),
        ),
        prop(o, UPDATED_ON).map_or_else(
            || Value::timestamp_ltz(o.created_on),
            |_| micros(o, UPDATED_ON),
        ),
        Value::text(&o.owner),
        Value::text(o.comment.clone().unwrap_or_default()),
        flag(o, "ENABLE_QUERY_ACCELERATION", false),
        int_prop(o, "QUERY_ACCELERATION_MAX_SCALE_FACTOR", 8),
        Value::text(prop(o, "RESOURCE_MONITOR").unwrap_or("null")),
        int(0),
        int(0),
        int(0),
        int(0),
        Value::text(uuid(o)),
        Value::text(prop(o, "SCALING_POLICY").unwrap_or("STANDARD")),
        Value::text("ROLE"),
        // Since Snowflake's 2025_07 behaviour change this is always set: the
        // memory size for Snowpark-optimized warehouses, STANDARD_GEN_<n> for
        // standard ones (the Terraform provider derives `generation` from it).
        Value::text(prop(o, "RESOURCE_CONSTRAINT").map_or_else(
            || {
                if snowpark(o) {
                    "MEMORY_16X".to_string()
                } else {
                    format!("STANDARD_GEN_{}", prop(o, "GENERATION").unwrap_or("1"))
                }
            },
            str::to_string,
        )),
        if snowpark(o) {
            Value::Null
        } else {
            Value::text(prop(o, "GENERATION").unwrap_or("1"))
        },
        // query_throughput_multiplier, max_query_performance_level and
        // disabled_reasons: features snowmock doesn't model.
        Value::Null,
        Value::Null,
        Value::Null,
        // tables
        Value::Null,
    ]
}

fn role_row(o: &CatalogObject, s: Session<'_>) -> Vec<Value> {
    vec![
        Value::timestamp_ltz(o.created_on),
        Value::text(&o.key.name),
        yn(false),
        yn(s.role == Some(o.key.name.as_str())),
        yn(false),
        int(0),
        int(0),
        int(0),
        Value::text(&o.owner),
        Value::text(o.comment.clone().unwrap_or_default()),
        // is_from_organization_user_group: no organization users.
        yn(false),
    ]
}

/// `SHOW DATABASE ROLES` columns (recorded 2026-12-27).
pub const SHOW_DATABASE_ROLES: &[ShowColumn] = &[
    ltz("created_on"),
    text("name"),
    text("is_default"),
    text("is_current"),
    text("is_inherited"),
    number("granted_to_roles"),
    number("granted_to_database_roles"),
    number("granted_database_roles"),
    text("owner"),
    text("comment"),
    text("owner_role_type"),
];

/// The rows of `SHOW DATABASE ROLES IN DATABASE <database>`. `held` are the
/// database roles of it that the session's role has by grants. None is a
/// default or the current role: a session can't use one as its role.
#[must_use]
pub fn show_database_roles(
    objects: &[CatalogObject],
    database: &str,
    grants: &[crate::Grant],
    held: &std::collections::BTreeSet<&str>,
) -> ShowResult {
    use crate::grant::{DATABASE_ROLE, Grantee, Securable};
    let rows = objects.iter().map(|o| {
        let name = o.key.name.as_str();
        let (mut to_roles, mut to_database_roles, mut granted) = (0, 0, 0);
        for g in grants {
            let Securable::Object(key) = &g.on else {
                continue;
            };
            if key.kind != DATABASE_ROLE {
                continue;
            }
            let it = key.database.as_deref() == Some(database) && key.name == name;
            match &g.grantee {
                Grantee::Role(_) if it => to_roles += 1,
                Grantee::DatabaseRole { .. } if it => to_database_roles += 1,
                Grantee::DatabaseRole {
                    database: d,
                    name: parent,
                } if d == database && parent == name => granted += 1,
                _ => {}
            }
        }
        vec![
            Value::timestamp_ltz(o.created_on),
            Value::text(name),
            yn(false),
            yn(false),
            yn(held.contains(name)),
            int(to_roles),
            int(to_database_roles),
            int(granted),
            Value::text(&o.owner),
            Value::text(o.comment.clone().unwrap_or_default()),
            Value::text("ROLE"),
        ]
    });
    ShowResult {
        columns: SHOW_DATABASE_ROLES,
        rows: rows.collect(),
    }
}

/// Fills the three counters of `SHOW ROLES` rows from the grants: the users a
/// role is granted to, the roles it is granted to, and the roles granted to it.
pub(crate) fn count_role_grants(rows: &mut [Vec<Value>], grants: &[crate::Grant]) {
    use crate::grant::{Grantee, ROLE, Securable};
    for row in rows {
        let Some(Value::Text(name)) = row.get(1).cloned() else {
            continue;
        };
        let (mut users, mut parents, mut children) = (0, 0, 0);
        for g in grants {
            let Securable::Object(key) = &g.on else {
                continue;
            };
            if key.kind != ROLE {
                continue;
            }
            match &g.grantee {
                Grantee::User(_) if key.name == name => users += 1,
                Grantee::Role(_) if key.name == name => parents += 1,
                Grantee::Role(parent) if *parent == name => children += 1,
                _ => {}
            }
        }
        for (column, count) in [(5, users), (6, parents), (7, children)] {
            if let Some(cell) = row.get_mut(column) {
                *cell = int(count);
            }
        }
    }
}

/// Whether a user's sessions start with all of the user's roles as secondary
/// roles (`DEFAULT_SECONDARY_ROLES`, `('ALL')` unless it is set to `()`).
#[must_use]
pub fn starts_with_secondary_roles(user: &CatalogObject) -> bool {
    secondary_roles(user) != "[]"
}

/// `DEFAULT_SECONDARY_ROLES = ('ALL')` is shown as `["ALL"]`.
fn secondary_roles(o: &CatalogObject) -> String {
    prop(o, "DEFAULT_SECONDARY_ROLES").map_or_else(
        || r#"["ALL"]"#.to_string(),
        |v| {
            let inner: Vec<String> = v
                .trim_matches(|c| c == '(' || c == ')')
                .split(',')
                .map(|r| r.trim().trim_matches('\'').to_ascii_uppercase())
                .filter(|r| !r.is_empty())
                .map(|r| format!("\"{r}\""))
                .collect();
            format!("[{}]", inner.join(","))
        },
    )
}

/// `ALLOWED_INTERFACES` shown upper-cased in brackets: the default is `[ALL]`.
/// A list value (`('A', 'B')`) renders as `[A, B]`, the form Snowflake uses in its
/// 001422 error message; no valid multi-value list was found to record, so this is an
/// assumption, not recorded from Snowflake.
fn allowed_interfaces(o: &CatalogObject) -> String {
    let items: Vec<String> = prop(o, "ALLOWED_INTERFACES")
        .unwrap_or("ALL")
        .trim_matches(|c| c == '(' || c == ')')
        .split(',')
        .map(|r| r.trim().trim_matches('\'').to_ascii_uppercase())
        .filter(|r| !r.is_empty())
        .collect();
    format!("[{}]", items.join(", "))
}

fn user_row(o: &CatalogObject) -> Vec<Value> {
    let opt = |k: &str| Value::opt_text(prop(o, k).map(str::to_string));
    let has = |k: &str| {
        Value::text(if prop(o, k).is_some() {
            "true"
        } else {
            "false"
        })
    };
    vec![
        Value::text(&o.key.name),
        Value::timestamp_ltz(o.created_on),
        Value::text(
            prop(o, "LOGIN_NAME").map_or_else(|| o.key.name.clone(), str::to_ascii_uppercase),
        ),
        Value::text(prop(o, "DISPLAY_NAME").unwrap_or(&o.key.name)),
        opt("FIRST_NAME"),
        opt("LAST_NAME"),
        opt("EMAIL"),
        opt("MINS_TO_UNLOCK"),
        opt("DAYS_TO_EXPIRY"),
        Value::text(o.comment.clone().unwrap_or_default()),
        flag(o, "DISABLED", false),
        flag(o, "MUST_CHANGE_PASSWORD", false),
        Value::text("false"),
        opt("DEFAULT_WAREHOUSE"),
        opt("DEFAULT_NAMESPACE"),
        opt("DEFAULT_ROLE"),
        Value::text(secondary_roles(o)),
        flag(o, "EXT_AUTHN_DUO", false),
        opt("EXT_AUTHN_UID"),
        opt("MINS_TO_BYPASS_MFA"),
        Value::text(&o.owner),
        Value::Null,
        Value::Null,
        Value::Null,
        has("PASSWORD"),
        has("RSA_PUBLIC_KEY"),
        opt("TYPE"),
        Value::text("false"),
        Value::text("false"),
        Value::text("false"),
        Value::text(allowed_interfaces(o)),
        Value::text("false"),
    ]
}

/// Type-specific `SHOW` output, or `None` for generic types.
#[must_use]
pub fn show(kind: &str, objects: &[CatalogObject], s: Session<'_>) -> Option<ShowResult> {
    let (columns, rows): (&'static [ShowColumn], Vec<Vec<Value>>) = match kind {
        "WAREHOUSE" => (
            SHOW_WAREHOUSES,
            objects.iter().map(|o| warehouse_row(o, s)).collect(),
        ),
        "ROLE" => (SHOW_ROLES, objects.iter().map(|o| role_row(o, s)).collect()),
        "USER" => (SHOW_USERS, objects.iter().map(user_row).collect()),
        _ => return None,
    };
    Some(ShowResult { columns, rows })
}

/// `DESCRIBE USER` properties in Snowflake's order, with their defaults.
/// `None` as a default prints as `null`, as Snowflake does.
const USER_PROPERTIES: &[(&str, Option<&str>)] = &[
    ("NAME", None),
    ("COMMENT", None),
    ("DISPLAY_NAME", None),
    ("TYPE", None),
    ("LOGIN_NAME", None),
    ("FIRST_NAME", None),
    ("MIDDLE_NAME", None),
    ("LAST_NAME", None),
    ("EMAIL", None),
    ("PASSWORD", None),
    ("MUST_CHANGE_PASSWORD", Some("false")),
    ("DISABLED", Some("false")),
    ("SNOWFLAKE_LOCK", Some("false")),
    ("SNOWFLAKE_SUPPORT", Some("false")),
    ("DAYS_TO_EXPIRY", None),
    ("MINS_TO_UNLOCK", None),
    ("DEFAULT_WAREHOUSE", None),
    ("DEFAULT_NAMESPACE", None),
    ("DEFAULT_ROLE", None),
    ("DEFAULT_SECONDARY_ROLES", None),
    ("EXT_AUTHN_DUO", Some("false")),
    ("EXT_AUTHN_UID", None),
    ("DEFAULT_MFA_METHOD", None),
    ("HAS_MFA", Some("false")),
    ("HAS_PAT", Some("false")),
    ("HAS_WORKLOAD_IDENTITY", Some("false")),
    ("MINS_TO_BYPASS_MFA", Some("0")),
    ("MINS_TO_BYPASS_NETWORK_POLICY", Some("0")),
    ("RSA_PUBLIC_KEY", None),
    ("RSA_PUBLIC_KEY_FP", None),
    ("RSA_PUBLIC_KEY_LAST_SET_TIME", None),
    ("RSA_PUBLIC_KEY_2", None),
    ("RSA_PUBLIC_KEY_2_FP", None),
    ("RSA_PUBLIC_KEY_2_LAST_SET_TIME", None),
    ("PASSWORD_LAST_SET_TIME", None),
    ("CUSTOM_LANDING_PAGE_URL", None),
    ("CUSTOM_LANDING_PAGE_URL_FLUSH_NEXT_UI_LOAD", Some("false")),
    ("IS_FROM_ORGANIZATION_USER", Some("false")),
    ("ALLOWED_INTERFACES", Some("ALL")),
];

fn describe_user(o: &CatalogObject) -> Vec<Vec<Value>> {
    USER_PROPERTIES
        .iter()
        .map(|(key, default)| {
            let value = match *key {
                "NAME" => Some(o.key.name.clone()),
                "COMMENT" => o.comment.clone(),
                "DISPLAY_NAME" => Some(prop(o, key).unwrap_or(&o.key.name).to_string()),
                "LOGIN_NAME" => {
                    Some(prop(o, key).map_or_else(|| o.key.name.clone(), str::to_ascii_uppercase))
                }
                "DEFAULT_SECONDARY_ROLES" => Some(secondary_roles(o)),
                "MUST_CHANGE_PASSWORD" | "DISABLED" | "EXT_AUTHN_DUO" => {
                    prop(o, key).map(str::to_ascii_lowercase)
                }
                _ => prop(o, key).map(str::to_string),
            };
            let shown = value.or_else(|| default.map(str::to_string));
            vec![
                Value::text(*key),
                Value::text(shown.unwrap_or_else(|| "null".to_string())),
                Value::text(default.unwrap_or("null")),
                // Snowflake describes each property here; snowmock leaves it
                // empty (no documentation text copied) but never NULL, since
                // drivers scan it into a plain string.
                Value::text(""),
            ]
        })
        .collect()
}

/// Type-specific `DESCRIBE` output, or `None` for generic types (and roles,
/// which Snowflake cannot describe).
#[must_use]
pub fn describe(o: &CatalogObject) -> Option<ShowResult> {
    match o.key.kind.as_str() {
        "USER" => Some(ShowResult {
            columns: DESCRIBE_USER,
            rows: describe_user(o),
        }),
        "WAREHOUSE" => Some(ShowResult {
            columns: DESCRIBE_WAREHOUSE,
            rows: vec![vec![
                Value::timestamp_ltz(o.created_on),
                Value::text(&o.key.name),
                Value::text("WAREHOUSE"),
            ]],
        }),
        // One row with the columns of `SHOW SEQUENCES`.
        crate::sequence::KIND => crate::sequence::show(std::slice::from_ref(o)).ok(),
        _ => None,
    }
}
