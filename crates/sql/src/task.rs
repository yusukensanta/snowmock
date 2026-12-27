//! `ALTER TASK ... { ADD AFTER | REMOVE AFTER | MODIFY AS | MODIFY WHEN |
//! REMOVE WHEN }`. The stored definition that these change is read and written
//! by `stored.rs`, which `GET_DDL` shares.

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, name};
use crate::names::ObjName;

/// What an `ALTER TASK` changes in the definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAlter {
    /// `ADD AFTER <task> [, ...]`
    AddAfter(Vec<ObjName>),
    /// `REMOVE AFTER <task> [, ...]`
    RemoveAfter(Vec<ObjName>),
    /// `MODIFY AS <body>`
    ModifyBody(String),
    /// `MODIFY WHEN <condition>`
    ModifyWhen(String),
    /// `REMOVE WHEN`
    RemoveWhen,
}

/// The `001003` at the current token.
fn unexpected(c: &Cursor<'_>) -> SfError {
    let (line, position) = c.location();
    let found = c
        .peek()
        .map_or_else(|| "<EOF>".to_string(), Token::to_string);
    SfError::new(
        "001003",
        "42000",
        format!(
            "SQL compilation error:\nsyntax error line {line} at position {position} unexpected '{found}'."
        ),
    )
}

/// The rest of the statement as written, without the `;` that ends it.
fn text(c: &Cursor<'_>) -> SfResult<String> {
    let text = c.written_text();
    let text = text.trim_end_matches(';').trim_end();
    if text.is_empty() || text.starts_with("$$") {
        return Err(unexpected(c));
    }
    Ok(text.to_string())
}

/// The body of `MODIFY AS`. A block has to begin and end.
fn body(c: &Cursor<'_>) -> SfResult<String> {
    let body = text(c)?;
    if crate::calls::is_script(&body) {
        crate::script::check_task_body(&body)?;
    }
    Ok(body)
}

/// The condition of `MODIFY WHEN`, which has to end where the statement does:
/// an `AS` outside brackets would be read as the one before the body.
fn condition(c: &mut Cursor<'_>) -> SfResult<String> {
    let written = text(c)?;
    let mut depth = 0_usize;
    while let Some(token) = c.peek() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen if depth > 0 => depth -= 1,
            Token::RParen => return Err(unexpected(c)),
            _ if depth == 0 && c.word_at(0).as_deref() == Some("AS") => {
                return Err(unexpected(c));
            }
            _ => {}
        }
        c.pos += 1;
    }
    if depth > 0 {
        return Err(unexpected(c));
    }
    Ok(written)
}

/// The names of `ADD AFTER` or `REMOVE AFTER`, to the end of the statement.
fn predecessors(c: &mut Cursor<'_>) -> SfResult<Vec<ObjName>> {
    let mut found = Vec::new();
    loop {
        if !matches!(c.peek(), Some(Token::Word(_))) {
            return Err(unexpected(c));
        }
        found.push(name(c, 3)?);
        match c.peek() {
            Some(Token::Comma) => c.pos += 1,
            None | Some(Token::SemiColon) => return Ok(found),
            Some(_) => return Err(unexpected(c)),
        }
    }
}

/// Reads the action of an `ALTER TASK`, after the name. `None` for an action
/// that doesn't change the definition.
pub(crate) fn alter(c: &mut Cursor<'_>) -> Option<SfResult<TaskAlter>> {
    if c.eat(&["ADD", "AFTER"]) {
        return Some(predecessors(c).map(TaskAlter::AddAfter));
    }
    if c.eat(&["REMOVE", "AFTER"]) {
        return Some(predecessors(c).map(TaskAlter::RemoveAfter));
    }
    if c.eat(&["REMOVE", "WHEN"]) {
        return Some(match c.peek() {
            None | Some(Token::SemiColon) => Ok(TaskAlter::RemoveWhen),
            Some(_) => Err(unexpected(c)),
        });
    }
    if !c.eat(&["MODIFY"]) {
        return None;
    }
    Some(if c.eat(&["AS"]) {
        body(c).map(TaskAlter::ModifyBody)
    } else if c.eat(&["WHEN"]) {
        condition(c).map(TaskAlter::ModifyWhen)
    } else {
        Err(unexpected(c))
    })
}
