//! What stands behind the body of a new policy (#1456, #1716, recorded 2027-01-01):
//!
//! ```text
//! -> <body> [[WITH] KEY = value [[,] KEY = value]...] [[WITH] TAG (...)]
//! ```

use std::collections::BTreeSet;

use snowmock_catalog::object_types::ObjectType;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, unknown_property};
use crate::stored::is_whole_expression;
use crate::tag_words::{at_end, is_property, value};

/// What a storage lifecycle policy has besides its comment.
const ARCHIVE: [&str; 2] = ["ARCHIVE_FOR_DAYS", "ARCHIVE_TIER"];

/// The words that go on no expression and begin no clause of a policy.
const STRAY: [&str; 15] = [
    "AGGREGATION",
    "ALLOWED_VALUES",
    "CALLED",
    "CHANGE_TRACKING",
    "CLUSTER",
    "COPY",
    "EXECUTE",
    "IMMUTABLE",
    "INCREMENT",
    "LANGUAGE",
    "NOORDER",
    "ORDER",
    "START",
    "STRICT",
    "VOLATILE",
];

/// The words that ask for an operand behind them, so that what follows is a name.
const BEFORE_A_NAME: [&str; 20] = [
    "ALL", "AND", "ANY", "BETWEEN", "BY", "CASE", "DISTINCT", "ELSE", "FROM", "ILIKE", "IN",
    "INTERVAL", "IS", "LIKE", "NOT", "OR", "SELECT", "THEN", "WHEN", "WHERE",
];

/// `001003` for a comma or one of those words behind a body that is whole without
/// it. Anything else that can't be read stays, as part of the body.
fn stray(mut c: Cursor<'_>) -> SfResult<()> {
    while c.peek().is_some_and(|token| *token != Token::Arrow) {
        c.pos += 1;
    }
    c.pos += 1;
    let from = c.pos;
    let mut depth = 0_usize;
    let mut operand = false;
    while let Some(token) = c.peek() {
        let last = matches!(c.peek_at(1), None | Some(Token::SemiColon));
        // `case` or `not` alone can be read as a name, and so be a whole body.
        let suspect = depth == 0
            && c.pos > from
            && !operand
            && match token {
                Token::Comma => true,
                Token::Number(..) => last,
                _ => c.word_at(0).is_some_and(|word| match word.as_str() {
                    "WITH" => last,
                    // Only as the words of a clause: else they can be names.
                    "AT" => c.peek_at(1) == Some(&Token::LParen),
                    "NOT" | "RETURNS" => c.word_at(1).as_deref() == Some("NULL"),
                    "ROW" => c.word_at(1).as_deref() == Some("ACCESS"),
                    "COMMENT" => matches!(c.peek_at(1), Some(Token::SingleQuotedString(_))),
                    word => STRAY.contains(&word),
                }),
            };
        if suspect && is_whole_expression(&c.written_between(from, c.pos)) {
            // A word that isn't reserved is taken for the key of a property, so
            // what is wrong is what stands behind it.
            let reserved = ["INCREMENT", "NOT", "ORDER", "ROW", "START"];
            if c.word_at(0)
                .is_some_and(|w| !reserved.contains(&w.as_str()))
            {
                c.pos += 1;
            }
            return Err(c.unexpected_or_end());
        }
        operand = c
            .word_at(0)
            .is_some_and(|word| BEFORE_A_NAME.contains(&word.as_str()));
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        c.pos += 1;
    }
    Ok(())
}

/// Goes to where what follows the body begins: a `WITH`, `TAG (` or `KEY =` outside
/// brackets in front of which the body is a whole expression, the last such place, so
/// that `d::double precision = 1` stays whole. `false` where there is none, or where all
/// of it is an expression.
fn behind_body(c: &mut Cursor<'_>) -> bool {
    while c.peek().is_some_and(|token| *token != Token::Arrow) {
        c.pos += 1;
    }
    c.pos += 1;
    let from = c.pos;
    let mut depth = 0_usize;
    let mut places = Vec::new();
    // Where the last token stands, a `;` aside.
    let mut end = from;
    while let Some(token) = c.peek() {
        let starts = depth == 0
            && match c.word_at(0).as_deref() {
                // Not `TIMESTAMP WITH TIME ZONE`, whose words no `=` follows.
                Some("WITH") => {
                    matches!(c.peek_at(1), None | Some(Token::SemiColon))
                        || c.word_at(1).as_deref() == Some("TAG")
                        || c.peek_at(2) == Some(&Token::Eq)
                }
                Some("TAG") if c.peek_at(1) == Some(&Token::LParen) => true,
                _ => is_property(c),
            };
        if starts {
            places.push(c.pos);
        }
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        c.pos += 1;
        if *token != Token::SemiColon {
            end = c.pos;
        }
    }
    let whole = |to: usize| is_whole_expression(&c.written_between(from, to));
    if places.is_empty() || whole(end) {
        return false;
    }
    // From the end, so that a long body is read few times.
    let found = places.into_iter().rev().find(|&place| whole(place));
    found.is_some_and(|place| {
        c.pos = place;
        true
    })
}

/// Fails for what Snowflake's grammar has no place for behind the body, then for a
/// property written twice, one that the policy doesn't have, and a comment that is no
/// text. A body that isn't found to end is left as it is, but for a [`stray`] word;
/// one with only words behind it is `generic.rs`'s to refuse.
///
/// # Errors
/// `001003`; `001424`; `001420`; `001008`.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    stray(c.clone())?;
    if !behind_body(&mut c) {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    let (mut twice, mut unknown, mut not_text) = (None, Vec::new(), None);
    let archives = ty.name == "STORAGE LIFECYCLE POLICY";
    let exempts = matches!(ty.name, "MASKING POLICY" | "ROW ACCESS POLICY");
    while !at_end(&c) {
        let _ = c.eat(&["WITH"]);
        if c.eat(&["TAG"]) {
            c.group_text()?;
            // Nothing stands behind the tags.
            if !at_end(&c) {
                return Err(c.unexpected());
            }
        } else if is_property(&c) {
            let written = c.peek().map(ToString::to_string).unwrap_or_default();
            let key = written.to_ascii_uppercase();
            if !seen.insert(key.clone()) {
                twice.get_or_insert_with(|| written.clone());
            }
            if !(key == "COMMENT"
                || archives && ARCHIVE.contains(&key.as_str())
                || exempts && key == "EXEMPT_OTHER_POLICIES")
            {
                unknown.push(written.clone());
            }
            c.pos += 2;
            if at_end(&c) {
                return Err(c.unexpected_or_end());
            }
            if key == "COMMENT" {
                not_text = not_text.or_else(|| no_text(&c));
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
    if let Some(key) = twice {
        return Err(SfError::new(
            "001424",
            // Recorded for these two; the others have the state they had.
            if exempts { "22023" } else { "42601" },
            format!("SQL compilation error:\nduplicate property '{key}';"),
        ));
    }
    // Of several, Snowflake names the first by the alphabet.
    if let Some(key) = unknown.iter().min_by_key(|key| key.to_ascii_uppercase()) {
        return Err(unknown_property(ty, key));
    }
    not_text.map_or(Ok(()), |value| {
        Err(SfError::new(
            "001008",
            "22023",
            format!("SQL compilation error:\ninvalid value [{value}] for parameter 'comment'"),
        ))
    })
}

/// The value that is next, where it is no text of a comment.
fn no_text(c: &Cursor<'_>) -> Option<String> {
    match c.peek()? {
        Token::Number(number, _) => Some(number.clone()),
        Token::Word(word)
            if word.quote_style.is_none()
                && ["TRUE", "FALSE"]
                    .iter()
                    .any(|w| word.value.eq_ignore_ascii_case(w)) =>
        {
            Some(word.value.clone())
        }
        _ => None,
    }
}
