//! What `CREATE VIEW` takes between the name and `AS` (#1716, recorded 2027-01-01):
//!
//! ```text
//! [(<columns>)] [COPY GRANTS] [COPY TAGS] [[WITH] KEY = value [,]]
//! [[WITH] TAG (...)] [WITH CONTACT (...)] [[WITH] ROW ACCESS POLICY p ON (...)]
//! [[WITH] AGGREGATION POLICY p [ENTITY KEY (...)]]
//! [[WITH] JOIN POLICY p [ALLOWED JOIN KEYS (...)]]
//! ```
//!
//! The clauses come in any order. A comma may follow a property, also the last one,
//! and no other clause. `DATA METRIC FUNCTION` and what follows it isn't looked at.

use std::collections::BTreeSet;

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, is_parameter, name};
use crate::tag_words::{at_end, is_property, value};

/// The properties of a view that are no parameters.
const PROPERTIES: [&str; 4] = ["CHANGE_TRACKING", "COMMENT", "COPY", "DATA_METRIC_SCHEDULE"];

/// The options of a table or a stage that a view can't go together with.
const OF_TABLES: [&str; 5] = [
    "AUTO_REFRESH",
    "ENABLE_SCHEMA_EVOLUTION",
    "FILE_FORMAT",
    "STAGE_COPY_OPTIONS",
    "STAGE_FILE_FORMAT",
];

fn error(code: &str, state: &str, detail: &str) -> SfError {
    SfError::new(code, state, format!("SQL compilation error:\n{detail}"))
}

/// A `( … )` with something in it.
fn group(c: &mut Cursor<'_>) -> SfResult<()> {
    if c.peek() == Some(&Token::LParen) && c.peek_at(1) == Some(&Token::RParen) {
        c.next();
        return Err(c.unexpected());
    }
    c.group_text()?;
    Ok(())
}

/// A clause that `WITH` can stand before: `false` when there is none here.
fn clause(c: &mut Cursor<'_>) -> SfResult<bool> {
    if c.eat(&["TAG"]) || c.eat(&["CONTACT"]) {
        group(c)?;
    } else if c.eat(&["ROW", "ACCESS", "POLICY"]) {
        name(c, 3)?;
        if c.eat(&["ON"]) {
            group(c)?;
        }
    } else if c.eat(&["AGGREGATION", "POLICY"]) {
        name(c, 3)?;
        if c.eat(&["ENTITY", "KEY"]) {
            group(c)?;
        }
    } else if c.eat(&["JOIN", "POLICY"]) {
        name(c, 3)?;
        if c.eat(&["ALLOWED", "JOIN", "KEYS"]) {
            group(c)?;
        }
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// `001008` for a value that the property `key` can't have.
fn check_value(key: &str, token: Option<&Token>) -> SfResult<()> {
    let boolean = |token: &Token| {
        matches!(token, Token::Word(w) if w.quote_style.is_none()
            && (w.value.eq_ignore_ascii_case("true") || w.value.eq_ignore_ascii_case("false")))
    };
    let Some(token) = token else { return Ok(()) };
    let good = match key {
        "COMMENT" => !matches!(token, Token::Number(..)) && !boolean(token),
        "CHANGE_TRACKING" => boolean(token),
        "DATA_RETENTION_TIME_IN_DAYS" => {
            matches!(token, Token::Number(n, _) if n.bytes().all(|b| b.is_ascii_digit()))
        }
        _ => true,
    };
    if good {
        return Ok(());
    }
    let written = match token.to_string() {
        word if boolean(token) => word.to_ascii_uppercase(),
        written => written,
    };
    Err(error(
        "001008",
        "22023",
        &format!("invalid value [{written}] for parameter '{key}'"),
    ))
}

/// Fails for what Snowflake's grammar has no place for, then for a property written
/// twice, then for one that a view doesn't have, then for a value.
///
/// # Errors
/// `001003`; `001424`; `001420`; `001004` for an option of a table; `001008`.
pub(crate) fn check(mut c: Cursor<'_>) -> SfResult<()> {
    let mut seen = BTreeSet::new();
    let (mut twice, mut unknown) = (None, Vec::new());
    let (mut of_tables, mut bad) = (None, None);
    while !at_end(&c) && c.word_at(0).as_deref() != Some("AS") {
        if c.peek() == Some(&Token::LParen) {
            group(&mut c)?;
        } else if c.eat(&["COPY", "GRANTS"]) || c.eat(&["COPY", "TAGS"]) {
        } else {
            let _ = c.eat(&["WITH"]);
            if clause(&mut c)? {
            } else if c.eat(&["DATA", "METRIC", "FUNCTION"]) {
                break;
            // A sequence's words are a syntax error here too.
            } else if is_property(&c)
                && !matches!(c.word_at(0).as_deref(), Some("START" | "INCREMENT"))
            {
                let written = c.peek().map(ToString::to_string).unwrap_or_default();
                let key = written.to_ascii_uppercase();
                if !seen.insert(key.clone()) {
                    twice.get_or_insert_with(|| written.clone());
                }
                c.pos += 2;
                if OF_TABLES.contains(&key.as_str()) {
                    // As written, which is how `auto_refresh` is named (#1728).
                    of_tables.get_or_insert_with(|| written.clone());
                } else if !(PROPERTIES.contains(&key.as_str()) || is_parameter(&key)) {
                    unknown.push(written);
                } else if let Err(e) = check_value(&key, c.peek()) {
                    bad.get_or_insert(e);
                }
                value(&mut c)?;
                if c.peek() == Some(&Token::Comma) {
                    c.next();
                }
            } else {
                // Any other word than `SECURE` is taken for the key of a property.
                if c.word_at(0).is_some_and(|word| word != "SECURE") {
                    c.next();
                }
                return Err(c.unexpected_or_end());
            }
        }
    }
    if let Some(key) = twice {
        return Err(error(
            "001424",
            "22023",
            &format!("duplicate property '{key}';"),
        ));
    }
    // Of several, Snowflake names the first by the alphabet.
    if let Some(key) = unknown.iter().min_by_key(|key| key.to_ascii_uppercase()) {
        let detail = format!("invalid property '{key}' for 'TABLE'");
        return Err(error("001420", "22023", &detail));
    }
    if let Some(key) = of_tables {
        let detail = format!("options {key} and {{1}} are incompatible.");
        return Err(error("001004", "0A000", &detail));
    }
    bad.map_or(Ok(()), Err)
}
