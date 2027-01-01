//! What stands behind the body of a policy that is only kept as text: an aggregation,
//! projection, join, privacy or storage lifecycle policy (#1456, recorded 2027-01-01):
//!
//! ```text
//! -> <body> [[WITH] KEY = value [[,] KEY = value]...] [[WITH] TAG (...)]
//! ```

use std::collections::BTreeSet;

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::Cursor;
use crate::stored::is_whole_expression;
use crate::tag_words::{at_end, is_property, value};

/// The keys that a body is known to end in front of.
const KEYS: [&str; 3] = ["ARCHIVE_FOR_DAYS", "ARCHIVE_TIER", "COMMENT"];

/// Goes to where what follows the body begins: the first `WITH`, `TAG (` or known
/// property outside brackets in front of which the body is a whole expression. `false`
/// where there is no such place.
fn behind_body(c: &mut Cursor<'_>) -> bool {
    while c.peek().is_some_and(|token| *token != Token::Arrow) {
        c.pos += 1;
    }
    c.pos += 1;
    let from = c.pos;
    let mut depth = 0_usize;
    while let Some(token) = c.peek() {
        let starts = depth == 0
            && c.word_at(0).is_some_and(|word| match word.as_str() {
                // Not `TIMESTAMP WITH TIME ZONE`, whose words no `=` follows.
                "WITH" => {
                    matches!(c.peek_at(1), None | Some(Token::SemiColon))
                        || c.word_at(1).as_deref() == Some("TAG")
                        || c.peek_at(2) == Some(&Token::Eq)
                }
                "TAG" => c.peek_at(1) == Some(&Token::LParen),
                key => KEYS.contains(&key) && c.peek_at(1) == Some(&Token::Eq),
            });
        if starts && is_whole_expression(&c.written_between(from, c.pos)) {
            return true;
        }
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        c.pos += 1;
    }
    false
}

/// Fails for what Snowflake's grammar has no place for behind the body, then for a
/// property written twice. A body that isn't found to end is left as it is; one with
/// only words behind it is `generic.rs`'s to refuse.
///
/// # Errors
/// `001003`; `001424`.
pub(crate) fn check(mut c: Cursor<'_>) -> SfResult<()> {
    if !behind_body(&mut c) {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    let mut twice = None;
    while !at_end(&c) {
        let _ = c.eat(&["WITH"]);
        if c.eat(&["TAG"]) {
            c.group_text()?;
        } else if is_property(&c) {
            let written = c.peek().map(ToString::to_string).unwrap_or_default();
            if !seen.insert(written.to_ascii_uppercase()) {
                twice.get_or_insert(written);
            }
            c.pos += 2;
            if at_end(&c) {
                return Err(c.unexpected_or_end());
            }
            value(&mut c)?;
            if c.peek() == Some(&Token::Comma) {
                c.next();
                if at_end(&c) {
                    return Err(c.unexpected_or_end());
                }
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
    twice.map_or(Ok(()), |key| {
        Err(SfError::new(
            "001424",
            "42601",
            format!("SQL compilation error:\nduplicate property '{key}';"),
        ))
    })
}
