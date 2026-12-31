//! The clauses of a `CREATE STREAM` behind its source (recorded on Snowflake
//! 2026-12-31, #1545). The source itself is kept as text, which `stored.rs` reads.

use std::collections::{BTreeMap, BTreeSet};

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, name};

/// The comment of a stream whose `ON` is next, where `before` are the properties that
/// were read before it. Another type than `STREAM`, another word than `ON`, or a source that isn't known, leaves the
/// statement as it is.
///
/// # Errors
/// - `001003` for a property before `ON`, and for anything behind the source but
///   `AT (...)`, `BEFORE (...)` and `<property> = <value> [,] ...`.
/// - `001424` for a property written twice.
/// - `001008` for a number as the comment.
pub(crate) fn comment(
    ty: &str,
    mut c: Cursor<'_>,
    before: &BTreeMap<String, String>,
) -> SfResult<Option<String>> {
    // Before `ON` only: behind the source it is `001003`.
    c.eat(&["COPY", "GRANTS"]);
    if ty != "STREAM" || c.word_at(0).as_deref() != Some("ON") {
        return Ok(None);
    }
    if !before.is_empty() {
        return Err(c.unexpected());
    }
    c.pos += 1;
    // `EXTERNAL TABLE`, `DYNAMIC TABLE` and the like.
    if c.word_at(1).as_deref() == Some("TABLE") {
        c.pos += 1;
    }
    if !(c.eat(&["TABLE"]) || c.eat(&["VIEW"]) || c.eat(&["STAGE"])) || name(&mut c, 3).is_err() {
        return Ok(None);
    }
    if c.eat(&["AT"]) || c.eat(&["BEFORE"]) {
        c.group_text()?;
    }
    let mut comment = None;
    let mut seen = BTreeSet::new();
    while !matches!(c.peek(), None | Some(Token::SemiColon)) {
        let written = c.peek().map(ToString::to_string).unwrap_or_default();
        let Some(key) = c.word_at(0).filter(|_| c.peek_at(1) == Some(&Token::Eq)) else {
            // At the word that no `=` follows, or what is no word.
            c.pos += usize::from(c.word_at(0).is_some() && c.peek_at(1).is_some());
            return Err(c.unexpected());
        };
        c.pos += 2;
        if !seen.insert(key.clone()) {
            return Err(SfError::new(
                "001424",
                "42601",
                format!("SQL compilation error:\nduplicate property '{written}';"),
            ));
        }
        match c.next() {
            Some(Token::SingleQuotedString(text)) if key == "COMMENT" => {
                comment = Some(text.clone());
            }
            Some(Token::DollarQuotedString(text)) if key == "COMMENT" => {
                comment = Some(text.value.clone());
            }
            Some(Token::Word(word)) if key == "COMMENT" => {
                // A bare word is read as a name, and `NULL` is no comment.
                let word = word.value.to_ascii_uppercase();
                comment = (word != "NULL").then_some(word);
            }
            Some(Token::Number(number, _)) if key == "COMMENT" => {
                return Err(SfError::new(
                    "001008",
                    "22023",
                    format!(
                        "SQL compilation error:\ninvalid value [{number}] for parameter 'comment'"
                    ),
                ));
            }
            Some(Token::Minus) => {
                c.next();
            }
            Some(_) => {}
            None => return Err(c.unexpected()),
        }
        if c.peek() == Some(&Token::Comma) {
            c.next();
        }
    }
    Ok(comment)
}
