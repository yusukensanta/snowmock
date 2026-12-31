//! The words that `CREATE TAG` takes behind the name (#1456, recorded
//! 2026-12-31):
//!
//! ```text
//! [ALLOWED_VALUES '<value>' [, '<value>'...]]
//! [[WITH] KEY = value [[,] KEY = value...]]
//! ```

use std::collections::BTreeSet;

use snowmock_core::SfResult;
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, takes_property};
use snowmock_catalog::object_types::ObjectType;

/// Fails for what Snowflake's grammar has no place for, and for a property
/// written twice.
///
/// # Errors
/// `001003`, or `001424`.
pub(crate) fn check(mut c: Cursor<'_>, ty: &ObjectType) -> SfResult<()> {
    if c.word_at(0).as_deref() == Some("ALLOWED_VALUES") && c.peek_at(1) != Some(&Token::Eq) {
        c.pos += 1;
        // A list in brackets fails there too, but not as syntax (it says
        // `invalid value`), so it is left as it was.
        if c.peek() == Some(&Token::LParen) {
            c.group_text()?;
        } else if !at_end(&c) && !is_property(&c) {
            loop {
                if !matches!(
                    c.peek(),
                    Some(
                        Token::SingleQuotedString(_)
                            | Token::DollarQuotedString(_)
                            | Token::HexStringLiteral(_)
                            | Token::Placeholder(_)
                    )
                ) {
                    return Err(c.unexpected());
                }
                c.next();
                if c.peek() != Some(&Token::Comma) {
                    break;
                }
                c.next();
            }
        } else if !at_end(&c) && c.word_at(0).as_deref() != Some("COMMENT") {
            // Without values only in front of the comment or the end, as
            // `GET_DDL` writes a tag that lost its last one. Snowflake writes
            // that too, and refuses it.
            return Err(c.unexpected());
        }
    }
    if c.word_at(0).as_deref() == Some("WITH") && is_property_at(&c, 1) {
        c.pos += 1;
    }
    let mut seen = BTreeSet::new();
    let mut twice = None;
    while !at_end(&c) {
        let Some(Token::Word(key)) = c.peek() else {
            return Err(c.unexpected());
        };
        if !is_property(&c) {
            return Err(c.unexpected());
        }
        let key = key.to_string();
        c.pos += 2;
        value(&mut c)?;
        // One that the type doesn't have is `001420`, also when written twice.
        if !seen.insert(key.to_ascii_uppercase()) && takes_property(ty, &key, false) {
            twice.get_or_insert(key);
        }
        // A comma stands between two properties.
        if c.peek() == Some(&Token::Comma) {
            c.next();
            if !is_property(&c) {
                return Err(c.unexpected());
            }
        }
    }
    twice.map_or(Ok(()), |key| Err(crate::duplicate_property(&key)))
}

/// One value: a string, a number, a name of one part or more, or a list in
/// brackets, which fails on Snowflake, but not as syntax.
pub(crate) fn value(c: &mut Cursor<'_>) -> SfResult<()> {
    if c.peek() == Some(&Token::LParen) {
        c.group_text()?;
        return Ok(());
    }
    if c.peek() == Some(&Token::Minus) {
        c.next();
    }
    let name = matches!(c.peek(), Some(Token::Word(_)));
    if !matches!(
        c.peek(),
        Some(
            Token::Word(_)
                | Token::SingleQuotedString(_)
                | Token::DollarQuotedString(_)
                | Token::HexStringLiteral(_)
                | Token::Number(..)
                | Token::Placeholder(_)
        )
    ) {
        return Err(c.unexpected());
    }
    let identifier = c.word_at(0).as_deref() == Some("IDENTIFIER");
    c.next();
    // `IDENTIFIER('…')` for a name.
    if identifier && c.peek() == Some(&Token::LParen) {
        c.group_text()?;
        return Ok(());
    }
    while name && c.peek() == Some(&Token::Period) {
        c.next();
        if !matches!(c.peek(), Some(Token::Word(_))) {
            return Err(c.unexpected());
        }
        c.next();
    }
    Ok(())
}

pub(crate) fn at_end(c: &Cursor<'_>) -> bool {
    matches!(c.peek(), None | Some(Token::SemiColon))
}

pub(crate) fn is_property(c: &Cursor<'_>) -> bool {
    is_property_at(c, 0)
}

pub(crate) fn is_property_at(c: &Cursor<'_>, at: usize) -> bool {
    matches!(c.peek_at(at), Some(Token::Word(_))) && c.peek_at(at + 1) == Some(&Token::Eq)
}
