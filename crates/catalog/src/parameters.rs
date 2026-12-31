//! Snowflake parameters and `SHOW PARAMETERS` (issue #54).
//!
//! Parameters are settings with a default that can be overridden at several
//! levels: the account, a user, a session, or an object such as a warehouse.
//! `SHOW PARAMETERS IN <scope>` lists every parameter that applies to the
//! scope with its effective `value`, its `default`, and the `level` it was set
//! at (empty when the default applies). The Terraform provider reads
//! `SHOW PARAMETERS IN USER` / `IN WAREHOUSE` and uses `level` to tell values
//! set in configuration from defaults.
//!
//! The table below holds the parameters snowmock knows: name, type, default
//! and where they can be set. Defaults are snowmock's best knowledge and are to
//! be checked against recorded output (#36). Descriptions are left empty, so no
//! documentation text is copied.

use std::collections::BTreeMap;

use snowmock_core::{SfError, SfResult, Value};

use crate::show::{ShowColumn, ShowFilter, ShowResult, text};

/// A parameter's value type, as SHOW PARAMETERS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamType {
    /// `true` / `false`.
    Boolean,
    /// An integer.
    Number,
    /// Free text.
    String,
}

impl ParamType {
    fn name(self) -> &'static str {
        match self {
            Self::Boolean => "BOOLEAN",
            Self::Number => "NUMBER",
            Self::String => "STRING",
        }
    }
}

/// Where a parameter can be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applies {
    /// Account, user and session (session parameters).
    Session,
    /// Account and warehouse (warehouse object parameters, which can also be
    /// set for a session).
    Warehouse,
    /// Account and user only (user object parameters).
    UserObject,
}

/// One parameter.
#[derive(Debug)]
pub struct Parameter {
    /// Name, upper-case.
    pub name: &'static str,
    /// Value type.
    pub ty: ParamType,
    /// Default value as SHOW prints it.
    pub default: &'static str,
    /// Where it can be set.
    pub applies: Applies,
}

const fn p(
    name: &'static str,
    ty: ParamType,
    default: &'static str,
    applies: Applies,
) -> Parameter {
    Parameter {
        name,
        ty,
        default,
        applies,
    }
}

use Applies::{Session as S, UserObject as U, Warehouse as W};
use ParamType::{Boolean as B, Number as N, String as T};

/// Every parameter snowmock knows, sorted by name.
#[rustfmt::skip]
pub const PARAMETERS: &[Parameter] = &[
    p("ABORT_DETACHED_QUERY", B, "false", S),
    p("AUTOCOMMIT", B, "true", S),
    p("BINARY_INPUT_FORMAT", T, "HEX", S),
    p("BINARY_OUTPUT_FORMAT", T, "HEX", S),
    p("CLIENT_ENABLE_CONSERVATIVE_MEMORY_USAGE", B, "true", S),
    p("CLIENT_ENABLE_DEFAULT_OVERWRITE_IN_PUT", B, "false", S),
    p("CLIENT_ENABLE_LOG_INFO_STATEMENT_PARAMETERS", B, "false", S),
    p("CLIENT_MEMORY_LIMIT", N, "1536", S),
    p("CLIENT_METADATA_REQUEST_USE_CONNECTION_CTX", B, "false", S),
    p("CLIENT_METADATA_USE_SESSION_DATABASE", B, "false", S),
    p("CLIENT_PREFETCH_THREADS", N, "4", S),
    p("CLIENT_RESULT_CHUNK_SIZE", N, "160", S),
    p("CLIENT_RESULT_COLUMN_CASE_INSENSITIVE", B, "false", S),
    p("CLIENT_SESSION_CLONE", B, "false", S),
    p("CLIENT_SESSION_KEEP_ALIVE", B, "false", S),
    p("CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY", N, "3600", S),
    p("CLIENT_TIMESTAMP_TYPE_MAPPING", T, "TIMESTAMP_LTZ", S),
    p("DATE_INPUT_FORMAT", T, "AUTO", S),
    p("DATE_OUTPUT_FORMAT", T, "YYYY-MM-DD", S),
    p("ENABLE_UNLOAD_PHYSICAL_TYPE_OPTIMIZATION", B, "true", S),
    p("ENABLE_UNREDACTED_QUERY_SYNTAX_ERROR", B, "false", U),
    p("ERROR_ON_NONDETERMINISTIC_MERGE", B, "true", S),
    p("ERROR_ON_NONDETERMINISTIC_UPDATE", B, "false", S),
    p("GEOGRAPHY_OUTPUT_FORMAT", T, "GeoJSON", S),
    p("GEOMETRY_OUTPUT_FORMAT", T, "GeoJSON", S),
    p("JDBC_TREAT_DECIMAL_AS_INT", B, "true", S),
    p("JDBC_TREAT_TIMESTAMP_NTZ_AS_UTC", B, "false", S),
    p("JDBC_USE_SESSION_TIMEZONE", B, "true", S),
    p("JSON_INDENT", N, "2", S),
    p("LOCK_TIMEOUT", N, "43200", S),
    p("LOG_LEVEL", T, "OFF", S),
    p("MAX_CONCURRENCY_LEVEL", N, "8", W),
    p("MULTI_STATEMENT_COUNT", N, "1", S),
    p("NETWORK_POLICY", T, "", U),
    p("NOORDER_SEQUENCE_AS_DEFAULT", B, "true", S),
    p("ODBC_TREAT_DECIMAL_AS_INT", B, "false", S),
    p("PREVENT_UNLOAD_TO_INTERNAL_STAGES", B, "false", U),
    p("QUERY_TAG", T, "", S),
    p("QUOTED_IDENTIFIERS_IGNORE_CASE", B, "false", S),
    p("ROWS_PER_RESULTSET", N, "0", S),
    p("S3_STAGE_VPCE_DNS_NAME", T, "", S),
    p("SEARCH_PATH", T, "$current, $public", S),
    p("SIMULATED_DATA_SHARING_CONSUMER", T, "", S),
    p("STATEMENT_QUEUED_TIMEOUT_IN_SECONDS", N, "0", W),
    p("STATEMENT_TIMEOUT_IN_SECONDS", N, "172800", W),
    p("STRICT_JSON_OUTPUT", B, "false", S),
    p("TIMESTAMP_DAY_IS_ALWAYS_24H", B, "false", S),
    p("TIMESTAMP_INPUT_FORMAT", T, "AUTO", S),
    p("TIMESTAMP_LTZ_OUTPUT_FORMAT", T, "", S),
    p("TIMESTAMP_NTZ_OUTPUT_FORMAT", T, "YYYY-MM-DD HH24:MI:SS.FF3", S),
    p("TIMESTAMP_OUTPUT_FORMAT", T, "YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM", S),
    p("TIMESTAMP_TYPE_MAPPING", T, "TIMESTAMP_NTZ", S),
    p("TIMESTAMP_TZ_OUTPUT_FORMAT", T, "", S),
    p("TIMEZONE", T, "America/Los_Angeles", S),
    p("TIME_INPUT_FORMAT", T, "AUTO", S),
    p("TIME_OUTPUT_FORMAT", T, "HH24:MI:SS", S),
    p("TRACE_LEVEL", T, "OFF", S),
    p("TRANSACTION_ABORT_ON_ERROR", B, "false", S),
    p("TRANSACTION_DEFAULT_ISOLATION_LEVEL", T, "READ COMMITTED", S),
    p("TWO_DIGIT_CENTURY_START", N, "1970", S),
    p("UNSUPPORTED_DDL_ACTION", T, "ignore", S),
    p("USE_CACHED_RESULT", B, "true", S),
    p("WEEK_OF_YEAR_POLICY", N, "0", S),
    p("WEEK_START", N, "0", S),
];

/// Looks a parameter up by (upper-case) name.
#[must_use]
pub fn find(name: &str) -> Option<&'static Parameter> {
    PARAMETERS.iter().find(|p| p.name == name)
}

/// A parameter's effective value given the values set at one level (for
/// example a session's): the value set there, or else the default. `None` for
/// an unknown name.
#[must_use]
pub fn effective(values: &BTreeMap<String, String>, name: &str) -> Option<String> {
    let param = find(name)?;
    Some(
        values
            .get(param.name)
            .cloned()
            .unwrap_or_else(|| param.default.to_string()),
    )
}

/// A value written in `ALTER SESSION SET`, or read from the session variable
/// it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Literal {
    /// How it was written.
    pub kind: LiteralKind,
    /// The value it stands for.
    pub value: String,
    /// As written, quotes and escapes included: the form a type error echoes
    /// it in.
    pub written: String,
}

/// How a [`Literal`] was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiteralKind {
    /// A number.
    Number,
    /// A string or a word.
    Text,
    /// `TRUE` or `FALSE`.
    Boolean,
}

/// The parameter `ALTER SESSION` names with `written`, in any case. A quoted
/// name matches nothing. A user object parameter other than `NETWORK_POLICY`
/// and the warehouse's own `MAX_CONCURRENCY_LEVEL` are as unknown here as a
/// misspelling; `NETWORK_POLICY` is refused later, by [`session_changes`]
/// (recorded, #255).
///
/// # Errors
/// `001006` when a session has no such parameter.
pub fn session_parameter(written: &str) -> SfResult<&'static Parameter> {
    let invalid = |name: &str| {
        SfError::new(
            "001006",
            "22023",
            format!("SQL compilation error:\ninvalid parameter '{name}'"),
        )
    };
    let param = find(&written.to_ascii_uppercase()).ok_or_else(|| invalid(written))?;
    let elsewhere = match param.applies {
        Applies::Session => false,
        Applies::Warehouse => param.name == "MAX_CONCURRENCY_LEVEL",
        Applies::UserObject => param.name != "NETWORK_POLICY",
    };
    if elsewhere {
        return Err(invalid(param.name));
    }
    Ok(param)
}

/// Refuses a name written twice in one `ALTER SESSION`. Names are compared as
/// written: two spellings of a parameter pass (recorded, #255).
///
/// # Errors
/// `001424`.
pub fn check_unique<'a>(names: impl IntoIterator<Item = &'a str>) -> SfResult<()> {
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(SfError::new(
                "001424",
                "22023",
                format!("SQL compilation error:\nduplicate property '{name}';"),
            ));
        }
    }
    Ok(())
}

/// Checks the changes of one `ALTER SESSION`, a parameter without a value
/// being unset, and gives each value in the form SHOW prints it. Nothing may
/// be applied unless all pass.
///
/// Unlike login ([`session_values`]), a value must be written as the
/// parameter's type: `TRUE` or `FALSE`, an integer, or a string or word. As
/// recorded (#255), a wrong type anywhere is reported first, then a parameter
/// that no session can set, then the parameters' own rules by name.
///
/// # Errors
/// `001008` for a wrong type, `001009` for `NETWORK_POLICY`, and what
/// [`check`] gives.
pub fn session_changes(
    mut changes: Vec<(&'static Parameter, Option<Literal>)>,
) -> SfResult<Vec<(&'static str, Option<String>)>> {
    // Stable: of two spellings of one parameter, the later still wins.
    changes.sort_by_key(|(param, _)| param.name);
    let mut out = Vec::with_capacity(changes.len());
    for (param, literal) in &changes {
        let value = match literal {
            Some(literal) => Some(typed(param, literal)?),
            None => None,
        };
        out.push((param.name, value));
    }
    if let Some((param, _)) = changes
        .iter()
        .find(|(param, _)| param.applies == Applies::UserObject)
    {
        return Err(SfError::new(
            "001009",
            "22023",
            format!(
                "SQL compilation error:\ncannot set parameter '{}' at 'SESSION'",
                param.name
            ),
        ));
    }
    for ((param, _), (_, value)) in changes.iter().zip(&out) {
        if let Some(value) = value {
            check(param, value)?;
            check_in_session(param, value)?;
        }
    }
    Ok(out)
}

/// Refuses a value that a session would take and then not follow. A user
/// object may still hold it: no session reads it from there.
///
/// # Errors
/// `SNOWMOCK-0001` for `TIMESTAMP_TYPE_MAPPING` of `TIMESTAMP_LTZ` or
/// `TIMESTAMP_TZ` (#814), `001008` for another word, as on Snowflake.
fn check_in_session(param: &Parameter, value: &str) -> SfResult<()> {
    if param.name != "TIMESTAMP_TYPE_MAPPING" || value.eq_ignore_ascii_case("TIMESTAMP_NTZ") {
        return Ok(());
    }
    if ["TIMESTAMP_LTZ", "TIMESTAMP_TZ"]
        .iter()
        .any(|other| value.eq_ignore_ascii_case(other))
    {
        // TIMESTAMP is TIMESTAMP_NTZ wherever a statement is read.
        return Err(SfError::not_supported(
            "a TIMESTAMP_TYPE_MAPPING other than TIMESTAMP_NTZ",
        ));
    }
    Err(invalid_value(param.name, value))
}

/// `literal` as `param`'s value, when it is written as the parameter's type.
fn typed(param: &Parameter, literal: &Literal) -> SfResult<String> {
    let value = literal.value.as_str();
    let typed = match (param.ty, literal.kind) {
        (ParamType::Boolean, LiteralKind::Boolean) => normalized(param, value),
        (ParamType::Number, LiteralKind::Number) => {
            value.parse::<i64>().ok().map(|n| n.to_string())
        }
        (ParamType::String, LiteralKind::Text) => Some(value.to_string()),
        _ => None,
    };
    typed.ok_or_else(|| invalid_value(param.name, &literal.written))
}

/// Where `SHOW PARAMETERS` looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamLevel {
    /// The session (default scope).
    Session,
    /// The account.
    Account,
    /// A user.
    User,
    /// A warehouse.
    Warehouse,
}

impl ParamLevel {
    fn applies(self, p: &Parameter) -> bool {
        match self {
            Self::Account => true,
            Self::Session => p.applies != Applies::UserObject,
            Self::User => p.applies != Applies::Warehouse,
            Self::Warehouse => p.applies == Applies::Warehouse,
        }
    }
}

/// `SHOW PARAMETERS` columns.
pub const SHOW_PARAMETERS: &[ShowColumn] = &[
    text("key"),
    text("value"),
    text("default"),
    text("level"),
    text("description"),
    text("type"),
];

/// Values set somewhere, most specific first, with the level name to report:
/// e.g. `[("SESSION", session overrides), ("USER", user properties)]`.
pub type Overrides<'a> = &'a [(&'a str, &'a BTreeMap<String, String>)];

/// `SHOW PARAMETERS [LIKE ...] IN <level>`. `overrides` lists explicitly set
/// values, most specific level first; the first that sets a parameter wins.
#[must_use]
pub fn show_parameters(
    level: ParamLevel,
    overrides: Overrides<'_>,
    filter: &ShowFilter,
) -> ShowResult {
    let applicable: Vec<&Parameter> = PARAMETERS.iter().filter(|p| level.applies(p)).collect();
    let rows = filter
        .apply(applicable, |p| p.name)
        .into_iter()
        .map(|p| {
            let set = overrides
                .iter()
                .find_map(|(lvl, values)| values.get(p.name).map(|v| (v.as_str(), *lvl)));
            let (value, lvl) = set.unwrap_or((p.default, ""));
            vec![
                Value::text(p.name),
                Value::text(value),
                Value::text(p.default),
                Value::text(lvl),
                Value::text(""),
                Value::text(p.ty.name()),
            ]
        })
        .collect();
    ShowResult {
        columns: SHOW_PARAMETERS,
        rows,
    }
}

/// A parameter value in the form SHOW prints it (`true`/`false` for
/// booleans), or `None` when it does not fit the parameter's type.
fn normalized(param: &Parameter, value: &str) -> Option<String> {
    match param.ty {
        ParamType::Boolean => match value.to_ascii_lowercase().as_str() {
            "true" => Some("true".to_string()),
            "false" => Some("false".to_string()),
            _ => None,
        },
        ParamType::Number => value.parse::<i64>().ok().map(|_| value.to_string()),
        ParamType::String => Some(value.to_string()),
    }
}

/// How a value was probably written, for echoing it in an error: numbers
/// bare, anything else in quotes. Snowflake echoes the literal as written
/// (`['abc']`, `[1.5]`, an unquoted word bare); the parser keeps only the
/// value, so an unquoted word comes out quoted here.
pub(crate) fn as_written(value: &str) -> String {
    let digits = value.strip_prefix(['-', '+']).unwrap_or(value);
    let numeric = !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.chars().filter(|&c| c == '.').count() <= 1
        && digits != ".";
    if numeric {
        value.to_string()
    } else {
        format!("'{value}'")
    }
}

/// `001008`: a value that does not fit the parameter or property (recorded,
/// #118). `shown` is the value as the message prints it.
pub(crate) fn invalid_value(key: &str, shown: &str) -> SfError {
    SfError::new(
        "001008",
        "22023",
        format!("SQL compilation error:\ninvalid value [{shown}] for parameter '{key}'"),
    )
}

/// Validates and normalises known parameters in a property map (booleans to
/// `true`/`false`, numbers checked, then each parameter's own rules, see
/// [`check`]). Unknown keys are left alone.
///
/// # Errors
/// `001008` for a value of the wrong type or one a parameter does not allow,
/// `001817` for a statement timeout out of range, as Snowflake reports them
/// (#118, #102).
pub fn normalize(props: &mut BTreeMap<String, String>) -> SfResult<()> {
    for (key, value) in props.iter_mut() {
        let Some(param) = find(key) else { continue };
        if param.ty != ParamType::String {
            *value =
                normalized(param, value).ok_or_else(|| invalid_value(key, &as_written(value)))?;
        }
        check(param, value)?;
    }
    Ok(())
}

/// The longest `QUERY_TAG`, in characters (recorded, #102).
const MAX_QUERY_TAG: usize = 2000;

/// Inclusive ranges for numeric parameters (recorded, #102: the first value
/// outside each bound fails). `i64::MAX` marks an upper bound not recorded.
const RANGES: &[(&str, i64, i64)] = &[
    ("CLIENT_PREFETCH_THREADS", 1, 10),
    ("CLIENT_RESULT_CHUNK_SIZE", 16, 160),
    ("CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY", 900, 3600),
    ("MAX_CONCURRENCY_LEVEL", 0, i64::MAX),
    ("STATEMENT_QUEUED_TIMEOUT_IN_SECONDS", 0, i64::MAX),
    ("STATEMENT_TIMEOUT_IN_SECONDS", 0, 604_800),
    ("TWO_DIGIT_CENTURY_START", 1900, 2100),
    ("WEEK_OF_YEAR_POLICY", 0, 1),
    ("WEEK_START", 0, 7),
];

/// Checks a value that already fits the parameter's type against the
/// parameter's own rules: a time zone name, a length, a numeric range.
///
/// # Errors
/// `001008` (SQLSTATE `22023`) with the value echoed, numbers with grouping
/// commas (`[1,000]`); `001817` (`42601`) for `STATEMENT_TIMEOUT_IN_SECONDS`,
/// whose message names the range.
pub fn check(param: &Parameter, value: &str) -> SfResult<()> {
    let name = param.name;
    let known: &[&str] = match name {
        "BINARY_INPUT_FORMAT" => &["HEX", "BASE64", "UTF-8", "UTF8"],
        "BINARY_OUTPUT_FORMAT" => &["HEX", "BASE64"],
        _ => &[],
    };
    if !known.is_empty() && !known.iter().any(|k| value.eq_ignore_ascii_case(k)) {
        let choice = if known.len() == 2 {
            "'HEX' or 'BASE64'"
        } else {
            "'HEX', 'BASE64', or 'UTF-8'"
        };
        return Err(SfError::new(
            "002104",
            "42601",
            format!(
                "SQL compilation error:\nInvalid binary format string '{value}': Must be {choice}"
            ),
        ));
    }
    let allowed = match name {
        "TIMEZONE" => is_time_zone(value),
        // Only an input format can be detected (recorded, #355).
        "DATE_OUTPUT_FORMAT"
        | "TIME_OUTPUT_FORMAT"
        | "TIMESTAMP_OUTPUT_FORMAT"
        | "TIMESTAMP_NTZ_OUTPUT_FORMAT"
        | "TIMESTAMP_LTZ_OUTPUT_FORMAT"
        | "TIMESTAMP_TZ_OUTPUT_FORMAT" => !value.eq_ignore_ascii_case("auto"),
        "QUERY_TAG" => value.chars().count() <= MAX_QUERY_TAG,
        _ => true,
    };
    if !allowed {
        // A string parameter: Snowflake prints the value without quotes.
        return Err(invalid_value(name, value));
    }
    let Some(&(_, min, max)) = RANGES.iter().find(|(n, _, _)| *n == name) else {
        return Ok(());
    };
    let Ok(n) = value.parse::<i64>() else {
        return Ok(());
    };
    if (min..=max).contains(&n) {
        return Ok(());
    }
    if name == "STATEMENT_TIMEOUT_IN_SECONDS" {
        return Err(SfError::new(
            "001817",
            "42601",
            format!(
                "SQL compilation error: \nparameter value out of range: {}. Must be between {} and {}.",
                grouped(n),
                grouped(min),
                grouped(max)
            ),
        ));
    }
    Err(invalid_value(name, &grouped(n)))
}

/// `n` with a comma between groups of three digits, as Snowflake prints
/// numbers in parameter errors (`604,800`).
pub(crate) fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// Whether `name` is a time zone Snowflake accepts: a name from the tz
/// database, spelled exactly (recorded, #118: `UTC`, `EST` and `Etc/GMT+9`
/// pass; `utc`, `JST` and `+09:00` fail).
#[must_use]
pub fn is_time_zone(name: &str) -> bool {
    // The lookup ignores case and returns the canonical spelling.
    jiff_tzdb::get(name).is_some_and(|(canonical, _)| canonical == name)
}

/// The values among the parameters of one query request that a session takes,
/// in the form SHOW prints them. Other names are dropped, as at login: drivers
/// send settings of their own here. A value is checked as `ALTER SESSION`
/// checks it, but may come as text whatever the parameter's type.
///
/// # Errors
/// `001008` for a value that the parameter doesn't take, and what [`check`]
/// gives.
pub fn request_values(sent: &[(String, String)]) -> SfResult<Vec<(&'static str, String)>> {
    let mut out = Vec::new();
    for (name, value) in sent {
        let Some(param) = find(&name.to_ascii_uppercase()) else {
            continue;
        };
        if !ParamLevel::Session.applies(param) {
            continue;
        }
        let typed = match param.ty {
            ParamType::Boolean => ["true", "false"]
                .iter()
                .find(|b| value.eq_ignore_ascii_case(b))
                .map(ToString::to_string),
            ParamType::Number => value.parse::<i64>().ok().map(|n| n.to_string()),
            ParamType::String => Some(value.clone()),
        };
        let typed = typed.ok_or_else(|| invalid_value(param.name, value))?;
        check(param, &typed)?;
        check_in_session(param, &typed)?;
        out.push((param.name, typed));
    }
    Ok(out)
}

/// The session-level values among parameters a client sent at login, keyed by
/// upper-case name in the form SHOW prints them. Names match case-insensitively,
/// and when one is sent twice the later value counts. Unknown names, parameters
/// that cannot be set for a session, and numbers not written as integers are
/// dropped without an error, as Snowflake does at login: drivers send client-side
/// settings here too.
///
/// Login parses values more loosely than DDL ([`normalize`]), as recorded on
/// Snowflake (#121): a boolean is true only for `true` in any case and false
/// for any other value, and a number may carry a sign or leading zeros
/// (`+7` and `007` are stored as `7`).
///
/// # Errors
/// A value that fits its type but breaks the parameter's own rules ([`check`])
/// fails the whole login, with the code [`check`] gives and SQLSTATE `08001`
/// (recorded, #102).
pub fn session_values<K, V>(
    sent: impl IntoIterator<Item = (K, V)>,
) -> SfResult<BTreeMap<String, String>>
where
    K: AsRef<str>,
    V: AsRef<str>,
{
    let values: BTreeMap<String, String> = sent
        .into_iter()
        .filter_map(|(name, value)| {
            let param = find(&name.as_ref().to_ascii_uppercase())?;
            if !ParamLevel::Session.applies(param) {
                return None;
            }
            let value = value.as_ref();
            let value = match param.ty {
                ParamType::Boolean => value.eq_ignore_ascii_case("true").to_string(),
                ParamType::Number => value.parse::<i64>().ok()?.to_string(),
                ParamType::String => value.to_string(),
            };
            Some((param.name.to_string(), value))
        })
        .collect();
    for (name, value) in &values {
        if let Some(param) = find(name) {
            check(param, value)
                .and_then(|()| check_in_session(param, value))
                .map_err(|e| SfError::new(e.code, "08001", e.message))?;
        }
    }
    Ok(values)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_typed_defaults_parse() {
        assert!(PARAMETERS.windows(2).all(|w| w[0].name < w[1].name));
        for p in PARAMETERS {
            match p.ty {
                ParamType::Boolean => assert!(["true", "false"].contains(&p.default), "{}", p.name),
                ParamType::Number => assert!(p.default.parse::<i64>().is_ok(), "{}", p.name),
                ParamType::String => {}
            }
        }
    }

    #[test]
    fn session_client_parameters_match_snowflake() {
        // `show parameters like 'CLIENT_%' in session` on a real account
        // (2026-12-13, #94): every key, its type and its default.
        let expected = [
            ("CLIENT_ENABLE_CONSERVATIVE_MEMORY_USAGE", "true", "BOOLEAN"),
            ("CLIENT_ENABLE_DEFAULT_OVERWRITE_IN_PUT", "false", "BOOLEAN"),
            (
                "CLIENT_ENABLE_LOG_INFO_STATEMENT_PARAMETERS",
                "false",
                "BOOLEAN",
            ),
            ("CLIENT_MEMORY_LIMIT", "1536", "NUMBER"),
            (
                "CLIENT_METADATA_REQUEST_USE_CONNECTION_CTX",
                "false",
                "BOOLEAN",
            ),
            ("CLIENT_METADATA_USE_SESSION_DATABASE", "false", "BOOLEAN"),
            ("CLIENT_PREFETCH_THREADS", "4", "NUMBER"),
            ("CLIENT_RESULT_CHUNK_SIZE", "160", "NUMBER"),
            ("CLIENT_RESULT_COLUMN_CASE_INSENSITIVE", "false", "BOOLEAN"),
            ("CLIENT_SESSION_CLONE", "false", "BOOLEAN"),
            ("CLIENT_SESSION_KEEP_ALIVE", "false", "BOOLEAN"),
            (
                "CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY",
                "3600",
                "NUMBER",
            ),
            ("CLIENT_TIMESTAMP_TYPE_MAPPING", "TIMESTAMP_LTZ", "STRING"),
        ];
        let none = BTreeMap::new();
        let filter = ShowFilter {
            like: Some("CLIENT_%".into()),
            ..ShowFilter::default()
        };
        let shown = show_parameters(ParamLevel::Session, &[("SESSION", &none)], &filter);
        let rows: Vec<(Value, Value, Value)> = shown
            .rows
            .iter()
            .map(|r| (r[0].clone(), r[2].clone(), r[5].clone()))
            .collect();
        let expected: Vec<(Value, Value, Value)> = expected
            .iter()
            .map(|(k, d, t)| (Value::text(*k), Value::text(*d), Value::text(*t)))
            .collect();
        assert_eq!(rows, expected);
    }

    #[test]
    fn levels_and_overrides() {
        let user: BTreeMap<String, String> =
            [("STATEMENT_TIMEOUT_IN_SECONDS".to_string(), "60".to_string())].into();
        let none = BTreeMap::new();
        let filter = ShowFilter {
            like: Some("statement_%".into()),
            ..ShowFilter::default()
        };
        let wh = show_parameters(ParamLevel::Warehouse, &[("WAREHOUSE", &user)], &filter);
        let rows: Vec<(String, String, String)> = wh
            .rows
            .iter()
            .map(|r| match (&r[0], &r[1], &r[3]) {
                (Value::Text(k), Value::Text(v), Value::Text(l)) => {
                    (k.clone(), v.clone(), l.clone())
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "STATEMENT_QUEUED_TIMEOUT_IN_SECONDS".into(),
                    "0".into(),
                    String::new()
                ),
                (
                    "STATEMENT_TIMEOUT_IN_SECONDS".into(),
                    "60".into(),
                    "WAREHOUSE".into()
                ),
            ]
        );
        // User object parameters are not session parameters.
        let session = show_parameters(
            ParamLevel::Session,
            &[("SESSION", &none)],
            &ShowFilter::default(),
        );
        assert!(
            !session
                .rows
                .iter()
                .any(|r| r[0] == Value::text("NETWORK_POLICY"))
        );
        let user_rows = show_parameters(ParamLevel::User, &[], &ShowFilter::default());
        assert!(
            user_rows
                .rows
                .iter()
                .any(|r| r[0] == Value::text("NETWORK_POLICY"))
        );
        assert!(
            !user_rows
                .rows
                .iter()
                .any(|r| r[0] == Value::text("MAX_CONCURRENCY_LEVEL"))
        );
    }

    #[test]
    fn session_values_keep_known_session_parameters_only() {
        let sent = [
            ("timezone", "Europe/Paris"),
            ("QUERY_TAG", ""),
            ("AUTOCOMMIT", "FALSE"),
            ("Client_Prefetch_Threads", "7"),
            // Warehouse parameters can be set for a session too.
            ("STATEMENT_TIMEOUT_IN_SECONDS", "60"),
            // Any boolean other than `true` is false.
            ("USE_CACHED_RESULT", "maybe"),
            // Dropped: unknown, not a whole number, or not a session parameter.
            ("NOT_A_PARAMETER_XYZ", "x"),
            ("LOCK_TIMEOUT", "soon"),
            ("CLIENT_RESULT_CHUNK_SIZE", "2.5"),
            ("NETWORK_POLICY", "p"),
        ];
        let values = session_values(sent).unwrap();
        let expected: BTreeMap<String, String> = [
            ("AUTOCOMMIT", "false"),
            ("CLIENT_PREFETCH_THREADS", "7"),
            ("QUERY_TAG", ""),
            ("STATEMENT_TIMEOUT_IN_SECONDS", "60"),
            ("TIMEZONE", "Europe/Paris"),
            ("USE_CACHED_RESULT", "false"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(values, expected);

        let show = show_parameters(
            ParamLevel::Session,
            &[("SESSION", &values)],
            &ShowFilter {
                like: Some("autocommit".into()),
                ..ShowFilter::default()
            },
        );
        assert_eq!(
            show.rows,
            [vec![
                Value::text("AUTOCOMMIT"),
                Value::text("false"),
                Value::text("true"),
                Value::text("SESSION"),
                Value::text(""),
                Value::text("BOOLEAN"),
            ]]
        );
    }

    // The tables below were recorded on a real account (2026-12-14, #121):
    // `SESSION_PARAMETERS` sent at login, read back with `SHOW PARAMETERS … IN
    // SESSION`. JSON `true` and `1` reach `session_values` as the text `true`
    // and `1` (the server spells them out); JSON null never reaches it.

    #[test]
    fn session_values_store_only_true_as_a_true_boolean() {
        for sent in ["true", "TRUE", "True"] {
            let values = session_values([("ABORT_DETACHED_QUERY", sent)]).unwrap();
            assert_eq!(values["ABORT_DETACHED_QUERY"], "true", "{sent}");
        }
    }

    #[test]
    fn session_values_store_any_other_boolean_as_false() {
        for sent in ["1", "yes", "on", "abc", "0", "false", "No"] {
            let values = session_values([("ABORT_DETACHED_QUERY", sent)]).unwrap();
            assert_eq!(values["ABORT_DETACHED_QUERY"], "false", "{sent:?}");
        }
        // DDL stays strict: only true/false.
        let mut ddl: BTreeMap<String, String> = [("AUTOCOMMIT".into(), "no".into())].into();
        assert!(normalize(&mut ddl).is_err());
    }

    #[test]
    fn session_values_normalise_whole_numbers() {
        for (sent, stored) in [("+7", "7"), ("007", "7"), ("7", "7")] {
            let values = session_values([("STATEMENT_TIMEOUT_IN_SECONDS", sent)]).unwrap();
            assert_eq!(values["STATEMENT_TIMEOUT_IN_SECONDS"], stored, "{sent}");
        }
        for sent in ["7.0", " 7", "abc"] {
            let values = session_values([("STATEMENT_TIMEOUT_IN_SECONDS", sent)]).unwrap();
            assert_eq!(values, BTreeMap::new(), "{sent:?}");
        }
        // DDL keeps the number as written.
        let mut ddl: BTreeMap<String, String> =
            [("STATEMENT_TIMEOUT_IN_SECONDS".into(), "+7".into())].into();
        normalize(&mut ddl).unwrap();
        assert_eq!(ddl["STATEMENT_TIMEOUT_IN_SECONDS"], "+7");
    }

    #[test]
    fn session_values_keep_the_later_of_two_spellings() {
        let values =
            session_values([("TIMEZONE", "Asia/Tokyo"), ("timezone", "Europe/Paris")]).unwrap();
        assert_eq!(values["TIMEZONE"], "Europe/Paris");
        let values =
            session_values([("timezone", "Europe/Paris"), ("TIMEZONE", "Asia/Tokyo")]).unwrap();
        assert_eq!(values["TIMEZONE"], "Asia/Tokyo");
        // A wrongly typed later value is dropped, so the earlier one stays.
        let values = session_values([
            ("CLIENT_PREFETCH_THREADS", "7"),
            ("client_prefetch_threads", "abc"),
        ])
        .unwrap();
        assert_eq!(values["CLIENT_PREFETCH_THREADS"], "7");
        let values = session_values([
            ("statement_timeout_in_seconds", "7"),
            ("STATEMENT_TIMEOUT_IN_SECONDS", "abc"),
        ])
        .unwrap();
        assert_eq!(values["STATEMENT_TIMEOUT_IN_SECONDS"], "7");
    }

    #[test]
    fn normalize_checks_types() {
        let mut ok: BTreeMap<String, String> = [
            ("AUTOCOMMIT".into(), "FALSE".into()),
            ("UNKNOWN".into(), "x".into()),
        ]
        .into();
        normalize(&mut ok).unwrap();
        assert_eq!(ok["AUTOCOMMIT"], "false");
        let mut bad: BTreeMap<String, String> = [("LOCK_TIMEOUT".into(), "soon".into())].into();
        assert_eq!(normalize(&mut bad).unwrap_err().code, "001008");
    }

    fn error(key: &str, value: &str) -> SfError {
        let mut props: BTreeMap<String, String> = [(key.into(), value.into())].into();
        normalize(&mut props).unwrap_err()
    }

    // Recorded on a real account (#118).
    #[test]
    fn wrongly_typed_values_fail_with_001008() {
        for (key, value, message) in [
            (
                "LOCK_TIMEOUT",
                "abc",
                "invalid value ['abc'] for parameter 'LOCK_TIMEOUT'",
            ),
            (
                "STATEMENT_TIMEOUT_IN_SECONDS",
                "1.5",
                "invalid value [1.5] for parameter 'STATEMENT_TIMEOUT_IN_SECONDS'",
            ),
            (
                "ABORT_DETACHED_QUERY",
                "maybe",
                "invalid value ['maybe'] for parameter 'ABORT_DETACHED_QUERY'",
            ),
        ] {
            let err = error(key, value);
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("001008", "22023")
            );
            assert_eq!(err.message, format!("SQL compilation error:\n{message}"));
        }
    }

    #[test]
    fn time_zones_are_tz_database_names_spelled_exactly() {
        for good in [
            "America/Los_Angeles",
            "Asia/Tokyo",
            "UTC",
            "EST",
            "Etc/GMT+9",
        ] {
            let mut props: BTreeMap<String, String> = [("TIMEZONE".into(), good.into())].into();
            normalize(&mut props).unwrap();
            assert_eq!(props["TIMEZONE"], good);
        }
        for bad in [
            "Not/AZone",
            "asia/tokyo",
            "utc",
            "JST",
            "+09:00",
            "Asia/Tokyo ",
            "",
            "123",
        ] {
            let err = error("TIMEZONE", bad);
            assert_eq!(err.code, "001008", "{bad}");
            assert_eq!(
                err.message,
                format!("SQL compilation error:\ninvalid value [{bad}] for parameter 'TIMEZONE'")
            );
        }
    }

    // Recorded on a real account (#102), at login and with `ALTER USER … SET`:
    // (parameter, value, value as the message echoes it).
    const RULE_FAILURES: &[(&str, &str, &str)] = &[
        ("TIMEZONE", "Not/AZone", "Not/AZone"),
        ("TIMEZONE", "5", "5"),
        ("TIMEZONE", "utc", "utc"),
        ("CLIENT_PREFETCH_THREADS", "0", "0"),
        ("CLIENT_PREFETCH_THREADS", "-3", "-3"),
        ("CLIENT_PREFETCH_THREADS", "11", "11"),
        ("CLIENT_PREFETCH_THREADS", "1000", "1,000"),
        ("STATEMENT_QUEUED_TIMEOUT_IN_SECONDS", "-1", "-1"),
        (
            "CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY",
            "899",
            "899",
        ),
        (
            "CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY",
            "3601",
            "3,601",
        ),
        (
            "CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY",
            "99999",
            "99,999",
        ),
        ("CLIENT_RESULT_CHUNK_SIZE", "15", "15"),
        ("CLIENT_RESULT_CHUNK_SIZE", "161", "161"),
        ("CLIENT_RESULT_CHUNK_SIZE", "1000", "1,000"),
        ("WEEK_START", "-1", "-1"),
        ("WEEK_START", "8", "8"),
        ("WEEK_OF_YEAR_POLICY", "-1", "-1"),
        ("WEEK_OF_YEAR_POLICY", "2", "2"),
        ("TWO_DIGIT_CENTURY_START", "1899", "1,899"),
        ("TWO_DIGIT_CENTURY_START", "2101", "2,101"),
        ("TWO_DIGIT_CENTURY_START", "1000", "1,000"),
    ];

    // Accepted on the same account (#102).
    const RULE_PASSES: &[(&str, &str)] = &[
        ("TIMEZONE", "UTC"),
        ("CLIENT_PREFETCH_THREADS", "1"),
        ("CLIENT_PREFETCH_THREADS", "10"),
        ("STATEMENT_TIMEOUT_IN_SECONDS", "0"),
        ("STATEMENT_TIMEOUT_IN_SECONDS", "604800"),
        ("STATEMENT_QUEUED_TIMEOUT_IN_SECONDS", "0"),
        ("CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY", "900"),
        ("CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY", "3600"),
        ("CLIENT_RESULT_CHUNK_SIZE", "16"),
        ("CLIENT_RESULT_CHUNK_SIZE", "160"),
        ("TWO_DIGIT_CENTURY_START", "1900"),
        ("TWO_DIGIT_CENTURY_START", "2100"),
        ("WEEK_START", "0"),
        ("WEEK_START", "7"),
        ("WEEK_OF_YEAR_POLICY", "0"),
        ("WEEK_OF_YEAR_POLICY", "1"),
        ("LOCK_TIMEOUT", "-1"),
        ("ROWS_PER_RESULTSET", "-1"),
        ("JSON_INDENT", "17"),
    ];

    #[test]
    fn values_breaking_a_parameter_rule_fail_in_ddl_and_at_login() {
        for &(key, value, shown) in RULE_FAILURES {
            let message =
                format!("SQL compilation error:\ninvalid value [{shown}] for parameter '{key}'");
            let err = error(key, value);
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                ("001008", "22023", message.as_str()),
                "{key}={value}"
            );
            let err = session_values([(key, value)]).unwrap_err();
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                ("001008", "08001", message.as_str()),
                "login {key}={value}"
            );
        }
        for &(key, value) in RULE_PASSES {
            let mut props: BTreeMap<String, String> = [(key.into(), value.into())].into();
            normalize(&mut props).unwrap();
            assert_eq!(session_values([(key, value)]).unwrap()[key], value);
        }
    }

    #[test]
    fn a_statement_timeout_out_of_range_names_the_range() {
        for (value, shown) in [("-1", "-1"), ("604801", "604,801")] {
            let message = format!(
                "SQL compilation error: \nparameter value out of range: {shown}. Must be between 0 and 604,800."
            );
            let err = error("STATEMENT_TIMEOUT_IN_SECONDS", value);
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                ("001817", "42601", message.as_str())
            );
            let err = session_values([("STATEMENT_TIMEOUT_IN_SECONDS", value)]).unwrap_err();
            assert_eq!(
                (
                    err.code.as_str(),
                    err.sqlstate.as_str(),
                    err.message.as_str()
                ),
                ("001817", "08001", message.as_str())
            );
        }
    }

    #[test]
    fn a_query_tag_holds_at_most_2000_characters() {
        let longest = "x".repeat(2000);
        assert_eq!(
            session_values([("QUERY_TAG", &longest)]).unwrap()["QUERY_TAG"],
            longest
        );
        let longer = "x".repeat(2001);
        let err = session_values([("QUERY_TAG", &longer)]).unwrap_err();
        assert_eq!(
            err.message,
            format!("SQL compilation error:\ninvalid value [{longer}] for parameter 'QUERY_TAG'")
        );
        assert_eq!(error("QUERY_TAG", &longer).code, "001008");
    }

    #[test]
    fn grouped_puts_commas_between_thousands() {
        for (n, text) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (604_800, "604,800"),
            (-1000, "-1,000"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(grouped(n), text);
        }
    }

    #[test]
    fn effective_values_fall_back_to_the_default() {
        let set: BTreeMap<String, String> = [("TIMEZONE".into(), "Asia/Tokyo".into())].into();
        assert_eq!(effective(&set, "TIMEZONE").as_deref(), Some("Asia/Tokyo"));
        let none = BTreeMap::new();
        assert_eq!(
            effective(&none, "TIMEZONE").as_deref(),
            Some("America/Los_Angeles")
        );
        assert_eq!(effective(&none, "NOT_A_PARAMETER_XYZ"), None);
    }

    #[test]
    fn values_are_echoed_as_probably_written() {
        assert_eq!(as_written("1.5"), "1.5");
        assert_eq!(as_written("-1"), "-1");
        assert_eq!(as_written("abc"), "'abc'");
        assert_eq!(as_written("."), "'.'");
        assert_eq!(as_written("1.2.3"), "'1.2.3'");
        assert_eq!(as_written(""), "''");
    }
}
