//! What `CREATE PIPE` takes between the name and `AS` (#1456, recorded 2027-01-01):
//!
//! ```text
//! [WITH] TAG (...)
//! [WITH] KEY = value [,]
//! AS COPY ...
//! ```

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, refuse_words_behind, unknown_property};
use crate::tag_words::{at_end, is_property, value};

const PROPERTIES: [&str; 6] = [
    "AUTO_INGEST",
    "AWS_SNS_TOPIC",
    "COMMENT",
    "ERROR_INTEGRATION",
    "INTEGRATION",
    "PIPE_EXECUTION_PAUSED",
];

/// Fails for what Snowflake's grammar has no place for, then for a property that a
/// pipe doesn't have, then for a value that a property doesn't take. Behind `AS` stands
/// one `COPY`, without words behind it.
///
/// # Errors
/// `001003`; `001420`; `001008`.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    let mut unknown = Vec::new();
    let mut invalid = Vec::new();
    while !at_end(&c) && !c.eat(&["AS"]) {
        let _ = c.eat(&["WITH"]);
        if c.eat(&["TAG"]) {
            c.group_text()?;
        } else if is_property(&c) {
            let written = c.peek().map(ToString::to_string).unwrap_or_default();
            let key = written.to_ascii_uppercase();
            c.pos += 2;
            if !PROPERTIES.contains(&key.as_str()) {
                unknown.push(written);
            } else if let Some(shown) = not_taken(&c, &key) {
                let name = match key.as_str() {
                    "PIPE_EXECUTION_PAUSED" => key.clone(),
                    _ => written,
                };
                // Snowflake names the comment before any other.
                let at = if key == "COMMENT" { 0 } else { invalid.len() };
                invalid.insert(at, (shown, name));
            }
            value(&mut c)?;
            if c.peek() == Some(&Token::Comma) {
                c.next();
            }
        } else {
            // A word is taken for the key of a property, so what is wrong is what
            // stands behind it.
            if matches!(c.peek(), Some(Token::Word(_))) {
                c.next();
            }
            return Err(c.unexpected_or_end());
        }
    }
    // A statement without `AS` or without a `COPY` behind it.
    if c.word_at(0).as_deref() != Some("COPY") {
        return Err(c.unexpected_or_end());
    }
    refuse_words_behind(&c, |copy| {
        matches!(crate::stage::compile(copy), Some(Ok(_)))
    })?;
    if unloads(&c) {
        return Err(SfError::new(
            "002076",
            "42601",
            "SQL compilation error:\nInvalid query block: TOK_UNLOAD.",
        ));
    }
    // Of several, Snowflake names the first by the alphabet.
    let first = unknown.iter().min_by_key(|key| key.to_ascii_uppercase());
    if let Some(key) = first {
        return Err(unknown_property(ty, key));
    }
    invalid.first().map_or(Ok(()), |(value, key)| {
        Err(SfError::new(
            "001008",
            "22023",
            format!("SQL compilation error:\ninvalid value [{value}] for parameter '{key}'"),
        ))
    })
}

/// Whether the `COPY` that is next writes to a stage or to a URL.
fn unloads(c: &Cursor<'_>) -> bool {
    let target = c.written_between(c.pos + 2, c.pos + 3);
    c.word_at(1).as_deref() == Some("INTO") && target.starts_with(['@', '\''])
}

/// The value that is next, where the property `key` doesn't take it. Snowflake fails
/// inside on `AUTO_INGEST = NULL`, which is taken here.
fn not_taken(c: &Cursor<'_>, key: &str) -> Option<String> {
    let boolean = matches!(key, "AUTO_INGEST" | "PIPE_EXECUTION_PAUSED");
    let is = |word: &str, among: &[&str]| among.iter().any(|w| word.eq_ignore_ascii_case(w));
    match c.peek()? {
        Token::Placeholder(_) => None,
        Token::Word(word) if boolean => (word.quote_style.is_some()
            || !is(&word.value, &["TRUE", "FALSE", "NULL"]))
        .then(|| word.to_string()),
        Token::Word(word) => {
            (key == "COMMENT" && word.quote_style.is_none() && is(&word.value, &["TRUE", "FALSE"]))
                .then(|| word.value.clone())
        }
        Token::Minus => c.peek_at(1).map(|next| format!("-{next}")),
        Token::LParen => c.peek_at(1).map(ToString::to_string),
        Token::Number(number, _) => Some(number.clone()),
        other => boolean.then(|| other.to_string()),
    }
}
