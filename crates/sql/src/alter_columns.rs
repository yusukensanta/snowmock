//! The list of changes of columns behind `ALTER TABLE … ALTER | MODIFY`.
//!
//! ```text
//! [(] [COLUMN] <c>
//!     { COMMENT '<text>' | UNSET COMMENT | [SET] NOT NULL | DROP NOT NULL
//!     | DROP DEFAULT | SET DEFAULT <expr> | [[SET DATA] TYPE] <type> }
//! [, ...] [)]
//! ```
//!
//! sqlparser reads one action of one column, so the list is read here. What
//! Snowflake takes was recorded on 2026-12-26.

use sqlparser::tokenizer::{Token, Word};

use crate::generic::{Cursor, name};
use crate::types::sf_type;
use crate::{ColumnAction, ColumnAlter, ColumnComment, ObjName, TableChange};

/// The words that begin an `ALTER` of a key, which no column is named by
/// without quotes.
const KEYS: &[&str] = &["CONSTRAINT", "PRIMARY", "UNIQUE", "FOREIGN"];

/// The change of the list from here to its end, or `None` for a statement that
/// is none. A list of comments only is [`TableChange::CommentColumns`].
pub(crate) fn list(c: &mut Cursor<'_>) -> Option<TableChange> {
    let brackets = c.peek() == Some(&Token::LParen);
    if brackets {
        c.next();
    }
    let mut changes = Vec::new();
    loop {
        let _ = c.eat(&["COLUMN"]);
        // A reserved word: only a quoted name can be this one.
        let word = c.word_at(0);
        if word.is_some_and(|w| w == "COLUMN" || KEYS.contains(&w.as_str())) {
            return None;
        }
        let at = c.location();
        let column = name(c, 1).ok()?.last().to_string();
        let action = action(c, brackets)?;
        changes.push(ColumnAlter { column, at, action });
        if c.peek() != Some(&Token::Comma) {
            break;
        }
        c.next();
    }
    if brackets && c.next() != Some(&Token::RParen) {
        return None;
    }
    let comments = changes
        .iter()
        .map(|change| match &change.action {
            ColumnAction::Comment(comment) => Some(ColumnComment {
                column: change.column.clone(),
                comment: comment.clone(),
                at: Some(change.at),
            }),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    Some(comments.map_or(
        TableChange::AlterColumns(changes),
        TableChange::CommentColumns,
    ))
}

fn action(c: &mut Cursor<'_>, brackets: bool) -> Option<ColumnAction> {
    if c.eat(&["UNSET", "COMMENT"]) {
        return Some(ColumnAction::Comment(None));
    }
    if c.eat(&["COMMENT"]) {
        return Some(ColumnAction::Comment(Some(crate::comment::text(c).ok()?)));
    }
    if c.eat(&["SET", "NOT", "NULL"]) || c.eat(&["NOT", "NULL"]) {
        return Some(ColumnAction::SetNotNull);
    }
    if c.eat(&["DROP", "NOT", "NULL"]) {
        return Some(ColumnAction::DropNotNull);
    }
    if c.eat(&["DROP", "DEFAULT"]) {
        return Some(ColumnAction::DropDefault);
    }
    if c.eat(&["SET", "DEFAULT"]) {
        let tokens = rest_of_item(c, brackets)?;
        if tokens.is_empty() {
            return None;
        }
        let sequence = sequence_named(&tokens);
        return Some(ColumnAction::SetDefault { sequence });
    }
    // `DATA TYPE` without `SET` is a syntax error on Snowflake.
    if !c.eat(&["SET", "DATA", "TYPE"]) {
        let _ = c.eat(&["TYPE"]);
    }
    let words: Vec<String> = rest_of_item(c, brackets)?
        .iter()
        .map(ToString::to_string)
        .collect();
    // What can follow a type of a new column is an error here.
    let more = [
        "NOT", "NULL", "DEFAULT", "COMMENT", "COLLATE", "SET", "DROP",
    ];
    if words
        .iter()
        .any(|w| more.contains(&w.to_uppercase().as_str()))
    {
        return None;
    }
    let mut declared = String::new();
    for word in &words {
        let joined = matches!(word.as_str(), "(" | ")" | ",")
            || declared.is_empty()
            || declared.ends_with(['(', ',']);
        if !joined {
            declared.push(' ');
        }
        declared.push_str(&word.to_uppercase());
    }
    let ty = sf_type(&declared).ok()?;
    Some(ColumnAction::SetType { ty, declared })
}

/// The tokens up to the comma or bracket that ends an item of the list, or
/// `None` when their brackets don't match.
fn rest_of_item(c: &mut Cursor<'_>, brackets: bool) -> Option<Vec<Token>> {
    let mut words = Vec::new();
    let mut depth = 0_usize;
    while let Some(token) = c.peek() {
        match token {
            Token::Comma if depth == 0 => break,
            Token::RParen if depth == 0 && brackets => break,
            Token::SemiColon => break,
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.checked_sub(1)?,
            _ => {}
        }
        words.push(token.clone());
        c.next();
    }
    (depth == 0).then_some(words)
}

/// The sequence of a value that is `<name>.NEXTVAL`, in brackets or not, and
/// nothing else. The name is taken from the tokens: written back as text, a
/// quoted one with quotes in it would be another.
fn sequence_named(mut value: &[Token]) -> Option<ObjName> {
    while let [Token::LParen, inner @ .., Token::RParen] = value {
        value = inner;
    }
    let [name @ .., Token::Period, Token::Word(last)] = value else {
        return None;
    };
    let folded = |w: &Word| match w.quote_style {
        Some(_) => w.value.clone(),
        None => w.value.to_uppercase(),
    };
    if folded(last) != "NEXTVAL" || !matches!(name.len(), 1 | 3 | 5) {
        return None;
    }
    let parts = name.iter().enumerate().map(|(i, token)| match token {
        Token::Word(w) if i % 2 == 0 => Some(Some(folded(w))),
        Token::Period if i % 2 == 1 => Some(None),
        _ => None,
    });
    let parts: Option<Vec<_>> = parts.collect();
    Some(ObjName(parts?.into_iter().flatten().collect()))
}
