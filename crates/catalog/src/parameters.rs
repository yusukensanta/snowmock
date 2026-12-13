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

/// Validates and normalises known parameters in a property map (booleans to
/// `true`/`false`, numbers checked). Unknown keys are left alone.
///
/// # Errors
/// `SNOWMOCK-0400` for a value of the wrong type (Snowflake's code is to be
/// recorded, #36).
pub fn normalize(props: &mut BTreeMap<String, String>) -> SfResult<()> {
    for (key, value) in props.iter_mut() {
        let Some(param) = find(key) else { continue };
        let bad = || {
            SfError::new(
                "SNOWMOCK-0400",
                "22023",
                format!("SQL compilation error:\ninvalid value [{value}] for parameter '{key}'"),
            )
        };
        match param.ty {
            ParamType::Boolean => {
                *value = match value.to_ascii_lowercase().as_str() {
                    "true" => "true".to_string(),
                    "false" => "false".to_string(),
                    _ => return Err(bad()),
                };
            }
            ParamType::Number => {
                value.parse::<i64>().map_err(|_| bad())?;
            }
            ParamType::String => {}
        }
    }
    Ok(())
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
    fn normalize_checks_types() {
        let mut ok: BTreeMap<String, String> = [
            ("AUTOCOMMIT".into(), "FALSE".into()),
            ("UNKNOWN".into(), "x".into()),
        ]
        .into();
        normalize(&mut ok).unwrap();
        assert_eq!(ok["AUTOCOMMIT"], "false");
        let mut bad: BTreeMap<String, String> = [("LOCK_TIMEOUT".into(), "soon".into())].into();
        assert_eq!(normalize(&mut bad).unwrap_err().code, "SNOWMOCK-0400");
    }
}
