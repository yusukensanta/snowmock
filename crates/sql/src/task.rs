//! `ALTER TASK ... { ADD AFTER | REMOVE AFTER | MODIFY AS | MODIFY WHEN |
//! REMOVE WHEN }`, and the order of the clauses of `CREATE TASK`. The stored
//! definition that these read and change is read and written by `stored.rs`,
//! which `GET_DDL` shares.

use snowmock_catalog::parameters;
use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{Cursor, name, properties};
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

/// The task properties that `WHEN` is checked for.
const PROPERTIES: &[&str] = &[
    "ALLOW_OVERLAPPING_EXECUTION",
    "COMMENT",
    "CONFIG",
    "ERROR_INTEGRATION",
    "FINALIZE",
    "SCHEDULE",
    "SUSPEND_TASK_AFTER_NUM_FAILURES",
    "TARGET_COMPLETION_INTERVAL",
    "TASK_AUTO_RETRY_ATTEMPTS",
    "TIMEZONE",
    "USER_TASK_MINIMUM_TRIGGER_INTERVAL_IN_SECONDS",
    "USER_TASK_MANAGED_INITIAL_WAREHOUSE_SIZE",
    "USER_TASK_TIMEOUT_MS",
    "WAREHOUSE",
];

/// What a `CREATE TASK` has behind its properties, from `AFTER`, `EXECUTE AS
/// USER` or `WHEN` on (recorded 2026-12-30, #1520): in that order, then `AS` and
/// the body. A property there was taken as part of the body. A definition that
/// starts in another way is left as it is, also behind tags and more properties.
pub(crate) fn check_create(mut c: Cursor<'_>) -> SfResult<()> {
    skip_to_clauses(&mut c);
    let after = c.eat(&["AFTER"]);
    if after {
        loop {
            if c.word_at(0).as_deref() == Some("AS") || !matches!(c.peek(), Some(Token::Word(_))) {
                return Err(unexpected(&c));
            }
            // `db..name`, which isn't read here: the clauses are left as they are.
            if name(&mut c, 3).is_err() {
                return Ok(());
            }
            if c.peek() != Some(&Token::Comma) {
                break;
            }
            c.next();
        }
    }
    let executes = c.eat(&["EXECUTE", "AS", "USER"]);
    if executes {
        c.next();
    }
    let when = c.eat(&["WHEN"]);
    if when {
        check_when(&mut c)?;
    } else if !after && !executes {
        return Ok(());
    }
    if !when && matches!(c.peek(), None | Some(Token::SemiColon)) {
        return Err(SfError::new(
            "091076",
            "42601",
            "Task definition is missing, add statement.",
        ));
    }
    if !c.eat(&["AS"]) || matches!(c.peek(), None | Some(Token::SemiColon)) {
        return Err(unexpected(&c));
    }
    Ok(())
}

/// `001008` for a number as the `SCHEDULE` (recorded 2026-12-31). The other
/// values are looked at where the task is stored, which has their text only.
pub(crate) fn check_schedule_type(mut c: Cursor<'_>) -> SfResult<()> {
    let mut depth = 0_usize;
    while let Some(token) = c.peek() {
        if depth == 0 {
            match c.word_at(0).as_deref() {
                // Behind it is the body.
                Some("AS") => break,
                Some("SCHEDULE") if c.peek_at(1) == Some(&Token::Eq) => {
                    if let Some(Token::Number(number, _)) = c.peek_at(2) {
                        return Err(SfError::new(
                            "001008",
                            "22023",
                            format!(
                                "SQL compilation error:\ninvalid value [{number}] for parameter \
                                 'schedule'"
                            ),
                        ));
                    }
                }
                _ => {}
            }
        }
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        c.pos += 1;
    }
    Ok(())
}

/// Passes `COPY GRANTS`, tags and properties, which can stand before `AFTER`.
fn skip_to_clauses(c: &mut Cursor<'_>) {
    loop {
        if c.eat(&["COPY", "GRANTS"]) {
            continue;
        }
        let mut tag = c.clone();
        let _ = tag.eat(&["WITH"]);
        if tag.eat(&["TAG"]) && tag.group_text().is_ok() {
            *c = tag;
            continue;
        }
        let mut more = c.clone();
        if more.peek_at(1) != Some(&Token::Eq) || properties(&mut more).is_err() {
            return;
        }
        *c = more;
    }
}

/// Moves to the `AS` behind a condition. A clause right behind what ends a value
/// is no part of one.
fn check_when(c: &mut Cursor<'_>) -> SfResult<()> {
    let mut depth = 0_usize;
    let mut value = false;
    let mut empty = true;
    loop {
        let word = c.word_at(0);
        if depth == 0 {
            match word.as_deref() {
                Some("AS") if empty => return Err(unexpected(c)),
                Some("AS") => return Ok(()),
                Some(w) if value && starts_clause(c, w) => {
                    return Err(unexpected(c));
                }
                _ => {}
            }
        }
        value = matches!(
            c.peek(),
            Some(Token::Number(..) | Token::SingleQuotedString(_) | Token::RParen)
        ) || matches!(word.as_deref(), Some("TRUE" | "FALSE" | "NULL" | "END"));
        empty = false;
        match c.next() {
            Some(Token::LParen) => depth += 1,
            Some(Token::RParen) => depth = depth.saturating_sub(1),
            Some(Token::SemiColon) | None => return Ok(()),
            Some(_) => {}
        }
    }
}

/// Whether the clause or property `word`, the next token, starts here.
fn starts_clause(c: &Cursor<'_>, word: &str) -> bool {
    matches!(word, "AFTER" | "COPY" | "EXECUTE" | "WITH")
        || word == "TAG" && c.peek_at(1) == Some(&Token::LParen)
        || c.peek_at(1) == Some(&Token::Eq)
            && (PROPERTIES.contains(&word) || parameters::find(word).is_some())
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
