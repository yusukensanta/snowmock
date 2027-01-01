//! What `CREATE FUNCTION` and `CREATE PROCEDURE` take between the arguments and
//! `AS` (#1716, recorded 2027-01-01), in this order:
//!
//! ```text
//! [COPY GRANTS] RETURNS <type> [[NOT] NULL] [LANGUAGE <name>]
//! [CALLED ON NULL INPUT | RETURNS NULL ON NULL INPUT | STRICT]
//! [VOLATILE | IMMUTABLE] [MEMOIZABLE]
//! [KEY = value] ...
//! [EXECUTE AS ...]
//! ```
//!
//! No commas. A word where a property can stand is taken for the key of one.

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, is_parameter, name};
use crate::tag_words::{at_end, is_property, value};

/// What the code of a routine in another language than SQL is described with.
const OF_CODE: [&str; 10] = [
    "ARTIFACT_REPOSITORY",
    "ARTIFACT_REPOSITORY_PACKAGES",
    "EXTERNAL_ACCESS_INTEGRATIONS",
    "HANDLER",
    "IMPORTS",
    "PACKAGES",
    "RESOURCE_CONSTRAINT",
    "RUNTIME_VERSION",
    "SECRETS",
    "TARGET_PATH",
];

/// What a function that calls out, to an API or a service, is described with.
const OF_CALLS_OUT: [&str; 12] = [
    "API_INTEGRATION",
    "BATCH_TIMEOUT_SECS",
    "COMPRESSION",
    "CONTEXT_HEADERS",
    "ENDPOINT",
    "HEADERS",
    "MAX_BATCH_RETRIES",
    "MAX_BATCH_ROWS",
    "ON_BATCH_FAILURE",
    "REQUEST_TRANSLATOR",
    "RESPONSE_TRANSLATOR",
    "SERVICE",
];

/// The parameters that Snowflake refuses for a routine (`001009`).
const NOT_OF_ROUTINES: [&str; 3] = [
    "DATA_RETENTION_TIME_IN_DAYS",
    "DEFAULT_DDL_COLLATION",
    "MAX_DATA_EXTENSION_TIME_IN_DAYS",
];

const LANGUAGES: [&str; 5] = ["JAVA", "JAVASCRIPT", "PYTHON", "SCALA", "SQL"];

fn error(code: &str, state: &str, detail: &str) -> SfError {
    SfError::new(code, state, format!("SQL compilation error:\n{detail}"))
}

/// Past the words that go on a type: `DOUBLE PRECISION`, `TIMESTAMP WITH TIME ZONE`.
fn type_words(c: &mut Cursor<'_>) {
    while c.eat(&["PRECISION"])
        || c.eat(&["VARYING"])
        || c.eat(&["WITH", "TIME", "ZONE"])
        || c.eat(&["WITH", "LOCAL", "TIME", "ZONE"])
        || c.eat(&["WITHOUT", "TIME", "ZONE"])
    {}
}

/// Past `YEAR TO MONTH`, `DAY(9) TO SECOND(3)` and the like, behind `INTERVAL`.
fn interval(c: &mut Cursor<'_>) -> SfResult<()> {
    loop {
        let _ = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"]
            .iter()
            .any(|unit| c.eat(&[unit]));
        if c.peek() == Some(&Token::LParen) {
            c.group_text()?;
        }
        if !c.eat(&["TO"]) {
            return Ok(());
        }
    }
}

/// Past the type behind `RETURNS`.
fn returned(c: &mut Cursor<'_>) -> SfResult<()> {
    if c.eat(&["TABLE"]) {
        c.group_text()?;
        return Ok(());
    }
    if c.eat(&["INTERVAL"]) {
        return interval(c);
    }
    name(c, usize::MAX)?;
    type_words(c);
    if c.peek() == Some(&Token::LParen) {
        if c.peek_at(1) == Some(&Token::RParen) {
            return Err(c.unexpected());
        }
        c.group_text()?;
        type_words(c);
    }
    Ok(())
}

/// Past the clauses that are words, each at most once and in this order.
fn words(c: &mut Cursor<'_>) {
    let _ = c.eat(&["NOT", "NULL"]) || c.eat(&["NULL"]);
    if c.eat(&["LANGUAGE"]) {
        c.next();
    }
    let _ = c.eat(&["CALLED", "ON", "NULL", "INPUT"])
        || c.eat(&["RETURNS", "NULL", "ON", "NULL", "INPUT"])
        || c.eat(&["STRICT"]);
    let _ = c.eat(&["VOLATILE"]) || c.eat(&["IMMUTABLE"]);
    let _ = c.eat(&["MEMOIZABLE"]);
}

/// `001008` or `001009` for the value of a parameter that a routine can't have.
fn parameter(ty: &ObjectType, key: &str, token: Option<&Token>) -> SfError {
    let whole = |n: &str| n.bytes().all(|b| b.is_ascii_digit());
    let number = match token {
        Some(Token::Number(n, _)) => whole(n),
        Some(Token::Minus) => true,
        _ => false,
    };
    if key == "DATA_RETENTION_TIME_IN_DAYS" && !number {
        let written = token.map(ToString::to_string).unwrap_or_default();
        return error(
            "001008",
            "22023",
            &format!("invalid value [{written}] for parameter '{key}'"),
        );
    }
    let detail = format!("cannot set parameter '{key}' at '{}'", ty.name);
    error("001009", "22023", &detail)
}

/// Fails for what Snowflake's grammar has no place for, then for a property that a
/// routine doesn't have, then for a value.
///
/// # Errors
/// `001003`; `001420`, which names `FUNCTION` also for a procedure; `001009`;
/// `001008`; `090243` for `EXECUTE AS` of a function.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let _ = c.eat(&["COPY", "GRANTS"]);
    // Without `RETURNS` the statement fails elsewhere.
    if !c.eat(&["RETURNS"]) {
        return Ok(());
    }
    returned(&mut c)?;
    let mut probe = c.clone();
    let _ = probe.eat(&["NOT", "NULL"]) || probe.eat(&["NULL"]);
    let language = probe.eat(&["LANGUAGE"]).then(|| probe.word_at(0)).flatten();
    let sql = language.as_deref().is_none_or(|l| l == "SQL");
    words(&mut c);
    if let Some(language) = language.filter(|l| !LANGUAGES.contains(&l.as_str())) {
        let detail = format!("Unknown function language: {language}.");
        return Err(SfError::new("002072", "42601", detail));
    }
    let mut properties = Vec::new();
    let (mut bad, mut runs_as) = (None, false);
    while !at_end(&c) && c.word_at(0).as_deref() != Some("AS") {
        if c.eat(&["EXECUTE", "AS"]) {
            runs_as = true;
            let _ = c.eat(&["RESTRICTED"]);
            if c.eat(&["USER"]) {
                name(&mut c, 1)?;
            } else {
                c.next();
            }
            // Nothing but the body follows it.
            if !at_end(&c) && c.word_at(0).as_deref() != Some("AS") {
                return Err(c.unexpected());
            }
            break;
        }
        // A sequence's words are a syntax error here too.
        if !is_property(&c) || matches!(c.word_at(0).as_deref(), Some("START" | "INCREMENT")) {
            if c.word_at(0).is_some() {
                c.next();
            }
            return Err(c.unexpected_or_end());
        }
        let written = c.peek().map(ToString::to_string).unwrap_or_default();
        let key = written.to_ascii_uppercase();
        c.pos += 2;
        if key == "COMMENT" {
            if let Some(token @ Token::Number(..)) = c.peek() {
                let detail = format!("invalid value [{token}] for parameter 'COMMENT'");
                bad.get_or_insert_with(|| error("001008", "22023", &detail));
            }
        } else if NOT_OF_ROUTINES.contains(&key.as_str()) {
            bad.get_or_insert_with(|| parameter(ty, &key, c.peek()));
        }
        properties.push((key, written));
        value(&mut c)?;
        // A comma stands between two properties and nowhere else.
        if c.peek() == Some(&Token::Comma)
            && c.peek_at(1).is_some_and(|t| matches!(t, Token::Word(_)))
            && c.peek_at(2) == Some(&Token::Eq)
        {
            c.next();
        }
    }
    let calls_out = properties
        .iter()
        .any(|(key, _)| key == "API_INTEGRATION" || key == "SERVICE");
    let known = |key: &str| {
        matches!(key, "COMMENT" | "COPY")
            || is_parameter(key)
            || NOT_OF_ROUTINES.contains(&key)
            || (!sql || calls_out) && OF_CODE.contains(&key)
            || calls_out && OF_CALLS_OUT.contains(&key)
    };
    // Of several, Snowflake names the first by the alphabet.
    let unknown = properties
        .iter()
        .filter(|(key, _)| !known(key))
        .min_by_key(|(key, _)| key);
    if let Some((_, written)) = unknown {
        let detail = format!("invalid property '{written}' for 'FUNCTION'");
        return Err(error("001420", "22023", &detail));
    }
    if let Some(bad) = bad {
        return Err(bad);
    }
    if runs_as && ty.name == "FUNCTION" {
        return Err(SfError::new(
            "090243",
            "42601",
            "SQL compilation error:\nUnsupported invocation type for function.",
        ));
    }
    Ok(())
}
