//! The code of a `CREATE TABLE` or `CREATE SEQUENCE` that doesn't read because of
//! a property (#1716, recorded 2027-01-01). Only a statement that fails anyway is
//! looked at here, so that nothing new is refused.

use std::collections::BTreeSet;

use snowmock_core::SfError;
use sqlparser::tokenizer::{Span, Token};

use crate::generic::{Cursor, is_parameter};
use crate::literals::Tokenizer;
use crate::tag_words::{at_end, is_property, value};

/// The parameters of a table or a schema that other objects don't have.
const OF_TABLES: [&str; 3] = [
    "DATA_RETENTION_TIME_IN_DAYS",
    "DEFAULT_DDL_COLLATION",
    "MAX_DATA_EXTENSION_TIME_IN_DAYS",
];

/// The words of a plain table in front of `TABLE`: other kinds have properties
/// of their own.
const PLAIN: [&str; 8] = [
    "GLOBAL",
    "LOCAL",
    "OR",
    "REPLACE",
    "TEMP",
    "TEMPORARY",
    "TRANSIENT",
    "VOLATILE",
];

const TABLE: [&str; 13] = [
    "CHANGE_TRACKING",
    "COMMENT",
    "DATA_METRIC_SCHEDULE",
    "DATA_RETENTION_TIME_IN_DAYS",
    "DEFAULT_DDL_COLLATION",
    "ENABLE_DATA_COMPACTION",
    "ENABLE_SCHEMA_EVOLUTION",
    "ERROR_LOGGING",
    "MAX_DATA_EXTENSION_TIME_IN_DAYS",
    "ROW_TIMESTAMP",
    "STAGE_COPY_OPTIONS",
    "STAGE_FILE_FORMAT",
    "COPY",
];

fn error(code: &str, state: &str, detail: &str) -> SfError {
    SfError::new(code, state, format!("SQL compilation error:\n{detail}"))
}

fn invalid(key: &str, token: &Token) -> SfError {
    let detail = format!("invalid value [{token}] for parameter '{key}'");
    error("001008", "22023", &detail)
}

fn whole_number(token: &Token) -> bool {
    matches!(token, Token::Number(n, _) if n.bytes().all(|b| b.is_ascii_digit()))
}

/// The error of `CREATE … TABLE name [(…)] <properties>`, `None` to keep the one
/// there is.
pub(crate) fn table(sql: &str) -> Option<SfError> {
    let (tokens, spans): (Vec<Token>, Vec<Span>) = Tokenizer::new(sql)
        .tokenize_with_location()
        .ok()?
        .into_iter()
        .map(|t| (t.token, t.span))
        .unzip();
    let mut c = Cursor::new(&tokens, &spans, sql);
    if !c.eat(&["CREATE"]) {
        return None;
    }
    while !c.eat(&["TABLE"]) {
        let word = c.word_at(0)?;
        if !PLAIN.contains(&word.as_str()) {
            return None;
        }
        c.pos += 1;
    }
    let _ = c.eat(&["IF", "NOT", "EXISTS"]);
    crate::generic::name(&mut c, 3).ok()?;
    if c.peek() == Some(&Token::LParen) {
        c.group_text().ok()?;
    }
    let mut found = Vec::new();
    while !at_end(&c) && c.word_at(0).as_deref() != Some("AS") {
        if c.peek() == Some(&Token::Comma) {
            c.next();
        }
        // A sequence's words stay the syntax error they are.
        if !is_property(&c) || matches!(c.word_at(0).as_deref(), Some("START" | "INCREMENT")) {
            return None;
        }
        let written = c.peek()?.to_string();
        c.pos += 2;
        // A negative number is two tokens.
        let token = match (c.peek()?, c.peek_at(1)) {
            (Token::Minus, Some(Token::Number(n, long))) => Token::Number(format!("-{n}"), *long),
            (token, _) => token.clone(),
        };
        found.push((written, token));
        value(&mut c).ok()?;
    }
    let known = |key: &str| TABLE.contains(&key) || key == "FILE_FORMAT" || is_parameter(key);
    let keys = found.iter().map(|(k, v)| (k.to_ascii_uppercase(), k, v));
    // Of several, Snowflake names the first by the alphabet.
    if let Some((_, written, _)) = keys
        .clone()
        .filter(|(key, ..)| !known(key))
        .min_by(|a, b| a.0.cmp(&b.0))
    {
        let detail = format!("invalid property '{written}' for 'TABLE'");
        return Some(error("001420", "22023", &detail));
    }
    for (key, _, token) in keys {
        let boolean = matches!(token, Token::Word(w) if w.quote_style.is_none()
            && (w.value.eq_ignore_ascii_case("true") || w.value.eq_ignore_ascii_case("false")));
        match key.as_str() {
            "FILE_FORMAT" => {
                return Some(SfError::new(
                    "000002",
                    "0A000",
                    "Unsupported feature 'FILE_FORMAT'.",
                ));
            }
            "CHANGE_TRACKING" | "ENABLE_SCHEMA_EVOLUTION" if !boolean => {
                return Some(invalid(&key, token));
            }
            "DATA_RETENTION_TIME_IN_DAYS" if !whole_number(token) => {
                return Some(invalid(&key, token));
            }
            _ => {}
        }
    }
    None
}

/// The error of the options of a sequence, which stand at `c`.
pub(crate) fn sequence(mut c: Cursor<'_>) -> Option<SfError> {
    let mut seen = BTreeSet::new();
    let (mut unknown, mut twice, mut refused) = (Vec::new(), None, None);
    let _ = c.eat(&["WITH"]);
    while !at_end(&c) {
        // Between two properties.
        if c.peek() == Some(&Token::Comma) {
            c.next();
        }
        if c.eat(&["ORDER"]) || c.eat(&["NOORDER"]) {
            continue;
        }
        if c.eat(&["START"]) || c.eat(&["INCREMENT"]) {
            let _ = c.eat(&["WITH"]) || c.eat(&["BY"]);
            if c.peek() == Some(&Token::Eq) {
                c.next();
            }
            value(&mut c).ok()?;
            continue;
        }
        if !is_property(&c) {
            return None;
        }
        let written = c.peek()?.to_string();
        let key = written.to_ascii_uppercase();
        c.pos += 2;
        let token = c.peek()?.clone();
        value(&mut c).ok()?;
        if !seen.insert(key.clone()) {
            twice.get_or_insert_with(|| key.clone());
        }
        if OF_TABLES.contains(&key.as_str()) {
            let bad = key == "DATA_RETENTION_TIME_IN_DAYS"
                && !matches!(token, Token::Minus)
                && !whole_number(&token);
            refused.get_or_insert_with(|| {
                if bad {
                    invalid(&key, &token)
                } else {
                    let detail = format!("cannot set parameter '{key}' at 'SEQUENCE'");
                    error("001009", "22023", &detail)
                }
            });
        } else if key != "COMMENT" {
            if is_parameter(&key) {
                return None;
            }
            unknown.push(written);
        }
    }
    if let Some(written) = unknown.iter().min_by_key(|k| k.to_ascii_uppercase()) {
        let detail = format!("invalid property '{written}' for 'SEQUENCE'");
        return Some(error("001420", "22023", &detail));
    }
    if let Some(key) = twice {
        let detail = format!("duplicate property '{key}';");
        return Some(error("001424", "22023", &detail));
    }
    refused
}
