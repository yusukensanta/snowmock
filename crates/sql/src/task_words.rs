//! What `CREATE TASK` takes between the name and `AS`, and `CREATE ALERT` between the
//! name and `IF` (#1456, recorded 2027-01-01):
//!
//! ```text
//! [[WITH] TAG (...)] [WITH CONTACT (...)]            (a contact: a task only)
//! [KEY = value [,]...]
//! [AFTER ... ] [EXECUTE AS USER ...] [WHEN ...]      (a task's, `task.rs`)
//! ```

use std::collections::BTreeSet;

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, is_parameter, unknown_property};
use crate::tag_words::{at_end, is_property, value};

/// What `CREATE` of one of the two types takes.
struct Kind {
    /// The properties of its own.
    own: &'static [&'static str],
    /// The words at which the properties end.
    ends: &'static [&'static str],
    /// Words that Snowflake names itself, where any other is taken for the key of a
    /// property and what stands behind it is wrong.
    reserved: &'static [&'static str],
}

const TASK: Kind = Kind {
    own: &[
        "ALLOW_OVERLAPPING_EXECUTION",
        "COMMENT",
        "CONFIG",
        "ERROR_INTEGRATION",
        "FINALIZE",
        "LOG_LEVEL",
        "OVERLAP_POLICY",
        "SCHEDULE",
        "SERVERLESS_TASK_MAX_STATEMENT_SIZE",
        "SERVERLESS_TASK_MIN_STATEMENT_SIZE",
        "SUCCESS_INTEGRATION",
        "SUSPEND_TASK_AFTER_NUM_FAILURES",
        "TARGET_COMPLETION_INTERVAL",
        "TASK_AUTO_RETRY_ATTEMPTS",
        "USER_TASK_MANAGED_INITIAL_WAREHOUSE_SIZE",
        "USER_TASK_MINIMUM_TRIGGER_INTERVAL_IN_SECONDS",
        "USER_TASK_TIMEOUT_MS",
        "WAREHOUSE",
    ],
    ends: &["AS", "AFTER", "EXECUTE", "WHEN"],
    reserved: &[
        "AS",
        "COMMENT",
        "COPY",
        "STARTED",
        "SUSPENDED",
        "TAG",
        "WITH",
    ],
};

const ALERT: Kind = Kind {
    own: &[
        "COMMENT",
        "CONFIG",
        "RUNBOOK",
        "SCHEDULE",
        "SUSPEND_ALERT_AFTER_NUM_FAILURES",
        "WAREHOUSE",
    ],
    // `FROM TEMPLATE` isn't read.
    ends: &["IF", "FROM"],
    reserved: &["COMMENT", "TAG", "WITH"],
};

/// The names of session parameters that the account has and that `parameters.rs` may
/// not (`SHOW PARAMETERS IN SESSION`, 2027-01-01): a task takes any of them. A name
/// that ends with `_` stands for all that begin with it.
const SESSION_PARAMETERS: &[&str] = &[
    "AI_",
    "CLIENT_",
    "DYNAMIC_",
    "ENABLE_",
    "INCLUDE_",
    "JDBC_",
    "ODBC_",
    "PYTHON_",
    "QUERY_",
    "SHOW_",
    "SNOWPARK_",
    "SQL_API_",
    "TIMESTAMP_",
    "TRANSACTION_",
    "ACTIVE_PYTHON_PROFILER",
    "AUTOCOMMIT_API_SUPPORTED",
    "CORTEX_CLIENT_READ_ONLY",
    "CSV_TIMESTAMP_FORMAT",
    "C_API_QUERY_RESULT_FORMAT",
    "DATAFRAME_PROCESSOR_PKG_VERSION",
    "DEFAULT_NULL_ORDERING",
    "DEFAULT_TABLE_BRANCH",
    "DOTNET_QUERY_RESULT_FORMAT",
    "ERROR_ON_NONDETERMINISTIC_MERGE",
    "ERROR_ON_NONDETERMINISTIC_UPDATE",
    "GEOGRAPHY_OUTPUT_FORMAT",
    "GEOMETRY_OUTPUT_FORMAT",
    "GO_QUERY_RESULT_FORMAT",
    "HYBRID_TABLE_LOCK_TIMEOUT",
    "ICEBERG_TIMESTAMP_DEFAULT_PRECISION",
    "JSON_INDENT",
    "JS_QUERY_RESULT_FORMAT",
    "JS_TREAT_INTEGER_AS_BIGINT",
    "LANGUAGE",
    "LOG_EVENT_LEVEL",
    "MULTI_STATEMENT_COUNT",
    "NOORDER_SEQUENCE_AS_DEFAULT",
    "OPT_OUT_ERROR_LOGGING",
    "QA_TEST_NAME",
    "QUOTED_IDENTIFIERS_IGNORE_CASE",
    "READ_LATEST_WRITES",
    "ROWS_PER_RESULTSET",
    "S3_STAGE_VPCE_DNS_NAME",
    "SEARCH_PATH",
    "SIMULATED_DATA_SHARING_CONSUMER",
    "STRICT_JSON_OUTPUT",
    "TELEMETRY_ENABLE_INTERACTIVE_MODE",
    "TWO_DIGIT_CENTURY_START",
    "UI_QUERY_RESULT_FORMAT",
    "UNLOAD_PARQUET_TIME_TIMESTAMP_MILLIS",
    "UNSUPPORTED_DDL_ACTION",
    "VERSIONED_STAGE_ACTIVE_CHECKPOINT_ALIASES",
    "WORKSHEETS_MIGRATED",
    "WORKSPACE_USER_SETTINGS",
];

fn takes(kind: &Kind, key: &str) -> bool {
    kind.own.contains(&key)
        || is_parameter(key)
        || SESSION_PARAMETERS
            .iter()
            .any(|name| key == *name || name.ends_with('_') && key.starts_with(name))
}

/// Fails for what Snowflake's grammar has no place for, then for a property written
/// twice, then for one that the type doesn't have. `COPY GRANTS`, which Snowflake
/// refuses, is left as it ran.
///
/// # Errors
/// `001003`; `001424`; `001420`.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let kind = if ty.name == "ALERT" { &ALERT } else { &TASK };
    let mut seen = BTreeSet::new();
    let (mut twice, mut unknown) = (None, Vec::new());
    // Behind a comma stands a property, and no word ends the list there.
    let mut after_comma = false;
    while !at_end(&c) {
        let word = c.word_at(0);
        let is = |words: &[&str]| word.as_deref().is_some_and(|w| words.contains(&w));
        if !after_comma && is(kind.ends) {
            break;
        }
        if c.eat(&["COPY", "GRANTS"]) {
            after_comma = false;
            continue;
        }
        if seen.is_empty() {
            let contact = ty.name == "TASK" && c.eat(&["WITH", "CONTACT"]);
            if contact || c.eat(&["WITH", "TAG"]) || c.eat(&["TAG"]) {
                c.group_text()?;
                continue;
            }
            // A `WITH` here is read, and what stands behind it is wrong.
            if c.eat(&["WITH"]) {
                if c.word_at(0).as_deref() == Some("CONTACT") {
                    return Err(c.unexpected_pair());
                }
                if c.word_at(0).as_deref() != Some("COMMENT") {
                    c.next();
                }
                return Err(c.unexpected_or_end());
            }
        }
        if is_property(&c) {
            let written = c.peek().map(ToString::to_string).unwrap_or_default();
            let key = written.to_ascii_uppercase();
            if !seen.insert(key.clone()) {
                twice.get_or_insert_with(|| written.clone());
            }
            if !takes(kind, &key) {
                unknown.push(written);
            }
            c.pos += 2;
            if at_end(&c) {
                return Err(c.unexpected_or_end());
            }
            value(&mut c)?;
            after_comma = c.peek() == Some(&Token::Comma);
            if after_comma {
                c.next();
                if at_end(&c) {
                    return Err(c.unexpected_or_end());
                }
            }
        } else {
            if matches!(c.peek(), Some(Token::Word(_))) && !is(kind.reserved) {
                c.next();
            }
            // The condition of an alert takes a second line.
            if c.word_at(0).as_deref() == Some("IF") && c.peek_at(1) == Some(&Token::LParen) {
                return Err(c.unexpected_pair());
            }
            return Err(c.unexpected_or_end());
        }
    }
    if let Some(key) = twice {
        return Err(SfError::new(
            "001424",
            "42601",
            format!("SQL compilation error:\nduplicate property '{key}';"),
        ));
    }
    // Of several, Snowflake names the first by the alphabet.
    let first = unknown.iter().min_by_key(|key| key.to_ascii_uppercase());
    first.map_or(Ok(()), |key| Err(unknown_property(ty, key)))
}
