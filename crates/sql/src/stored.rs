//! What `GET_DDL` reads again out of the stored text of a stream, a task, a
//! pipe, a tag or a policy: everything after the leading `KEY = value` pairs of its `CREATE`
//! statement. A clause that isn't understood is named, so that the caller can
//! refuse the object and not leave it out.

use std::collections::HashSet;

use crate::literals::Tokenizer;
use snowmock_catalog::routine::{self, Parameter};
use snowmock_core::stack;
use sqlparser::ast::Expr;
use sqlparser::tokenizer::{Span, Token};

use crate::ObjName;
use crate::ddl_text::quoted_comment;
use crate::generic::{Cursor, arguments, name, quoted_part};
use crate::limits::stack_size;

/// The clause that can't be written.
type Clause = String;

/// What a stream reads: `ON { TABLE | VIEW } <name> [APPEND_ONLY = ...]`.
#[derive(Debug, PartialEq, Eq)]
pub struct StreamSource {
    /// `table` or `view`.
    pub kind: &'static str,
    /// The table or view, as named.
    pub name: ObjName,
    /// `APPEND_ONLY = TRUE`.
    pub append_only: bool,
    /// `SHOW_INITIAL_ROWS = TRUE`.
    pub initial_rows: bool,
}

/// The clauses of a task after its parameters.
#[derive(Debug, PartialEq, Eq)]
pub struct TaskClauses {
    /// The tasks named by `AFTER`.
    pub after: Vec<ObjName>,
    /// The condition of `WHEN`, as written.
    pub when: Option<String>,
    /// The statement after `AS`, as written.
    pub body: String,
}

/// The clauses of a tag after its leading `KEY = value` pairs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TagClauses {
    /// The values of `ALLOWED_VALUES`, each once, in the order written. A tag that
    /// lost its last one has the clause without a value (recorded 2026-12-30).
    pub allowed: Option<Vec<String>>,
    /// The comment behind them, as the statement gave it.
    pub comment: Option<String>,
}

/// What `SHOW TAGS` has of the clauses of a tag behind its leading `KEY = value` pairs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TagColumns {
    /// The values of `ALLOWED_VALUES`, each once, in the order written.
    pub allowed: Option<Vec<String>>,
    /// The other clauses, in the order written.
    pub others: Vec<TagClause>,
    /// Whether all of the text could be read.
    pub whole: bool,
}

/// A clause `KEY = value` of a tag.
#[derive(Debug, PartialEq, Eq)]
pub struct TagClause {
    /// The key in upper case.
    pub key: String,
    /// The value of the string or the word.
    pub value: String,
    /// Whether it is a string.
    pub quoted: bool,
}

/// The clauses of a masking policy or a row access policy.
#[derive(Debug, PartialEq, Eq)]
pub struct PolicyClauses {
    /// The arguments with their base types, as `DESCRIBE` shows them: `(V VARCHAR)`.
    pub signature: String,
    /// The arguments, with their types as written.
    pub arguments: Vec<Parameter>,
    /// The type it returns, as written.
    pub returns: String,
    /// The expression, as written.
    pub body: String,
    /// `EXEMPT_OTHER_POLICIES = TRUE`.
    pub exempt: bool,
    /// The comment behind the body, as the statement gave it.
    pub comment: Option<String>,
}

impl TaskClauses {
    /// The clauses as the text that [`task_clauses`] reads.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        if !self.after.is_empty() {
            let after: Vec<String> = self.after.iter().map(quoted_name).collect();
            text = format!("AFTER {} ", after.join(", "));
        }
        if let Some(when) = &self.when {
            text = format!("{text}WHEN {when} ");
        }
        format!("{text}AS {}", self.body)
    }
}

/// A name that reads back as the same one: in quotes where a part needs them.
fn quoted_name(name: &ObjName) -> String {
    let parts: Vec<String> = name.0.iter().map(|part| quoted_part(part)).collect();
    parts.join(".")
}

fn with_cursor<T>(
    text: &str,
    read: impl FnOnce(Cursor<'_>) -> Result<T, Clause>,
) -> Result<T, Clause> {
    let tokens = Tokenizer::new(text).tokenize_with_location();
    let (tokens, spans): (Vec<Token>, Vec<Span>) = tokens
        .map_err(|_| "text".to_string())?
        .into_iter()
        .map(|t| (t.token, t.span))
        .unzip();
    read(Cursor::new(&tokens, &spans, text))
}

/// The word here, to name what is refused.
fn here(c: &Cursor<'_>) -> Clause {
    c.word_at(0).unwrap_or_else(|| "text".to_string())
}

/// The source of a stream.
///
/// # Errors
/// The first clause that can't be written: another kind of source, `AT`,
/// `BEFORE`, `INSERT_ONLY`, a tag.
pub fn stream_source(definition: &str) -> Result<StreamSource, Clause> {
    with_cursor(definition, |mut c| {
        // Not written (recorded 2026-12-27).
        let _ = c.eat(&["COPY", "GRANTS"]);
        if !c.eat(&["ON"]) {
            return Err(here(&c));
        }
        let kind = if c.eat(&["TABLE"]) {
            "table"
        } else if c.eat(&["VIEW"]) {
            "view"
        } else {
            return Err(here(&c));
        };
        let name = name(&mut c, 3).map_err(|_| "ON".to_string())?;
        let (mut append_only, mut initial_rows) = (false, false);
        while !c.done() {
            let key = here(&c);
            let value = match (c.peek_at(1), c.peek_at(2)) {
                (Some(Token::Eq), Some(Token::Word(w))) => w.value.to_ascii_uppercase(),
                (
                    Some(Token::Eq),
                    Some(
                        Token::SingleQuotedString(_)
                        | Token::DollarQuotedString(_)
                        | Token::Placeholder(_),
                    ),
                ) if key == "COMMENT" => String::new(),
                _ => return Err(key),
            };
            match (key.as_str(), value.as_str()) {
                ("APPEND_ONLY", "TRUE" | "FALSE") => append_only = value == "TRUE",
                ("SHOW_INITIAL_ROWS", "TRUE" | "FALSE") => initial_rows = value == "TRUE",
                ("INSERT_ONLY", "FALSE") | ("COMMENT", _) => {}
                _ => return Err(key),
            }
            c.pos += 3;
            if c.peek() == Some(&Token::Comma) {
                c.next();
            }
        }
        Ok(StreamSource {
            kind,
            name,
            append_only,
            initial_rows,
        })
    })
}

/// The mode of a stream as `SHOW STREAMS` names it: `APPEND_ONLY`,
/// `INSERT_ONLY` or `DEFAULT`.
#[must_use]
pub fn stream_mode(definition: &str) -> &'static str {
    let read = with_cursor(definition, |mut c| {
        let mut mode = "DEFAULT";
        while !c.done() {
            let on = c.peek_at(1) == Some(&Token::Eq)
                && matches!(c.peek_at(2), Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("TRUE"));
            match c.word_at(0).as_deref() {
                Some("APPEND_ONLY") if on => mode = "APPEND_ONLY",
                Some("INSERT_ONLY") if on => mode = "INSERT_ONLY",
                _ => {}
            }
            c.pos += 1;
        }
        Ok(mode)
    });
    read.unwrap_or("DEFAULT")
}

/// What a stream is on, as `TABLE`, `VIEW`, `STAGE`, `EXTERNAL TABLE` and the like,
/// and its name, whatever stands behind it. `None` for another kind of source and for
/// a `CREATE STREAM` without one.
#[must_use]
pub fn stream_target(definition: &str) -> Option<(&'static str, ObjName)> {
    const KINDS: [&[&str]; 7] = [
        &["TABLE"],
        &["VIEW"],
        &["STAGE"],
        &["EXTERNAL", "TABLE"],
        &["DYNAMIC", "TABLE"],
        &["EVENT", "TABLE"],
        &["DIRECTORY", "TABLE"],
    ];
    const NAMES: [&str; 7] = [
        "TABLE",
        "VIEW",
        "STAGE",
        "EXTERNAL TABLE",
        "DYNAMIC TABLE",
        "EVENT TABLE",
        "DIRECTORY TABLE",
    ];
    with_cursor(definition, |mut c| {
        let _ = c.eat(&["COPY", "GRANTS"]);
        if !c.eat(&["ON"]) {
            return Err(here(&c));
        }
        let at = KINDS.iter().position(|words| c.eat(words));
        let kind = NAMES[at.ok_or_else(|| here(&c))?];
        let name = name(&mut c, 3).map_err(|_| "ON".to_string())?;
        Ok((kind, name))
    })
    .ok()
}

/// The clauses of a task: `[AFTER <task>, ...] [WHEN <condition>] AS <body>`.
///
/// # Errors
/// The first clause that can't be written.
pub fn task_clauses(definition: &str) -> Result<TaskClauses, Clause> {
    with_cursor(definition, |mut c| {
        let _ = c.eat(&["COPY", "GRANTS"]);
        let mut after = Vec::new();
        if c.eat(&["AFTER"]) {
            loop {
                after.push(name(&mut c, 3).map_err(|_| "AFTER".to_string())?);
                if c.peek() != Some(&Token::Comma) {
                    break;
                }
                c.next();
            }
        }
        let when = if c.eat(&["WHEN"]) {
            let from = c.pos;
            let mut depth = 0_usize;
            // The `AS` of a `CAST` is within its brackets.
            while !(depth == 0 && c.word_at(0).as_deref() == Some("AS")) {
                match c.next() {
                    Some(Token::LParen) => depth += 1,
                    Some(Token::RParen) => depth = depth.saturating_sub(1),
                    Some(_) => {}
                    None => return Err("WHEN".to_string()),
                }
            }
            Some(c.written_between(from, c.pos))
        } else {
            None
        };
        let body = body_after_as(&mut c)?;
        Ok(TaskClauses { after, when, body })
    })
}

fn body_after_as(c: &mut Cursor<'_>) -> Result<String, Clause> {
    if c.eat(&["AS"]) && !c.done() {
        Ok(c.written_text())
    } else {
        Err(here(c))
    }
}

/// The statement of a pipe: `AS <copy>`.
///
/// # Errors
/// The first clause that can't be written.
pub fn pipe_body(definition: &str) -> Result<String, Clause> {
    with_cursor(definition, |mut c| {
        let _ = c.eat(&["COPY", "GRANTS"]);
        body_after_as(&mut c)
    })
}

/// A string literal, consumed.
fn string(c: &mut Cursor<'_>) -> Option<String> {
    let text = match c.peek()? {
        Token::SingleQuotedString(text) => text.clone(),
        Token::DollarQuotedString(text) => text.value.clone(),
        _ => return None,
    };
    c.next();
    Some(text)
}

/// Whether `COMMENT =` comes next.
fn is_comment(c: &Cursor<'_>) -> bool {
    c.word_at(0).as_deref() == Some("COMMENT") && c.peek_at(1) == Some(&Token::Eq)
}

/// The values `'<value>', ...`, consumed: those that `into` doesn't have go to its end.
fn values(c: &mut Cursor<'_>, into: &mut Vec<String>) -> Option<()> {
    let mut seen: HashSet<String> = into.iter().cloned().collect();
    loop {
        let value = string(c)?;
        if seen.insert(value.clone()) {
            into.push(value);
        }
        if c.peek() != Some(&Token::Comma) {
            return Some(());
        }
        c.next();
    }
}

/// The text of a new tag without the `WITH` behind its values, which means nothing and
/// which the readers of stored text don't take (#1667).
pub(crate) fn without_with(definition: String) -> String {
    let stripped = with_cursor(&definition, |mut c| {
        let missing = || "ALLOWED_VALUES".to_string();
        if !c.eat(&["ALLOWED_VALUES"]) {
            return Err(missing());
        }
        values(&mut c, &mut Vec::new()).ok_or_else(missing)?;
        let values = c.written_between(0, c.pos);
        if !c.eat(&["WITH"]) {
            return Err(missing());
        }
        Ok(format!("{values} {}", c.written_text()))
    });
    stripped.unwrap_or(definition)
}

/// The clauses of a tag: `[ALLOWED_VALUES '<value>', ...] [COMMENT = '<text>']`.
///
/// # Errors
/// The first clause that can't be written.
pub fn tag_clauses(definition: &str) -> Result<TagClauses, Clause> {
    with_cursor(definition, |mut c| {
        let mut clauses = TagClauses::default();
        if c.eat(&["ALLOWED_VALUES"]) {
            let mut allowed = Vec::new();
            // Without a value also in front of a comment, as the text of a tag that
            // lost its last one has it.
            if !c.done() && !is_comment(&c) {
                values(&mut c, &mut allowed).ok_or("ALLOWED_VALUES")?;
            }
            clauses.allowed = Some(allowed);
        }
        if is_comment(&c) {
            c.pos += 2;
            clauses.comment = Some(string(&mut c).ok_or("COMMENT")?);
        }
        if c.done() { Ok(clauses) } else { Err(here(&c)) }
    })
}

/// The clauses of a tag as far as they can be read, in any order behind
/// `ALLOWED_VALUES`: `PROPAGATE`, `ON_CONFLICT`, `MULTI_VALUE` and `COMMENT` too.
#[must_use]
pub fn tag_columns(definition: &str) -> TagColumns {
    let read = with_cursor(definition, |mut c| {
        let mut columns = TagColumns::default();
        if c.eat(&["ALLOWED_VALUES"]) {
            let mut allowed = Vec::new();
            // None are left after a `DROP` of the last one.
            let none = c.done() || c.peek_at(1) == Some(&Token::Eq);
            if !none && values(&mut c, &mut allowed).is_none() {
                return Ok(columns);
            }
            columns.allowed = Some(allowed);
        }
        while let (Some(key), Some(Token::Eq)) = (c.word_at(0), c.peek_at(1)) {
            c.pos += 2;
            let text = string(&mut c);
            let quoted = text.is_some();
            let word = || {
                let word = c.word_at(0);
                c.next();
                word
            };
            let Some(value) = text.or_else(word) else {
                return Ok(columns);
            };
            columns.others.push(TagClause { key, value, quoted });
            // `SET` takes a comma between them.
            c.pos += usize::from(c.peek() == Some(&Token::Comma));
        }
        columns.whole = c.done();
        Ok(columns)
    });
    read.unwrap_or_default()
}

/// An `ALTER` of a tag or a policy that changes its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextAlter {
    /// `ADD ALLOWED_VALUES '<value>', ...`
    AddValues(Vec<String>),
    /// `DROP ALLOWED_VALUES '<value>', ...`
    DropValues(Vec<String>),
    /// `SET ALLOWED_VALUES '<value>', ...`, in place of those that it has.
    SetValues(Vec<String>),
    /// `UNSET ALLOWED_VALUES`
    UnsetValues,
    /// `SET BODY -> <expression>`, as written.
    Body(String),
}

/// The change that the rest of an `ALTER TAG`, or of an `ALTER` of a policy, makes;
/// `None`, with the cursor where it was, for any other action.
pub(crate) fn text_alter(c: &mut Cursor<'_>, policy: bool) -> Option<TextAlter> {
    let mut at = c.clone();
    let change = if policy {
        if !at.eat(&["SET", "BODY"]) || at.next() != Some(&Token::Arrow) || at.done() {
            return None;
        }
        let body = at.written_text();
        while at.next().is_some() {}
        TextAlter::Body(body)
    } else if at.eat(&["UNSET", "ALLOWED_VALUES"]) {
        TextAlter::UnsetValues
    } else {
        let change = match at.word_at(0)?.as_str() {
            "ADD" => TextAlter::AddValues,
            "DROP" => TextAlter::DropValues,
            "SET" => TextAlter::SetValues,
            _ => return None,
        };
        at.next();
        if !at.eat(&["ALLOWED_VALUES"]) {
            return None;
        }
        let mut listed = Vec::new();
        values(&mut at, &mut listed)?;
        change(listed)
    };
    if !at.done() {
        return None;
    }
    *c = at;
    Some(change)
}

/// The text of a tag or a policy once `change` is made (recorded 2026-12-30). The
/// comment isn't in it, since the object has it. `None` when the text can't be read,
/// or a new body isn't one alone.
#[must_use]
pub fn altered_text(definition: &str, change: &TextAlter) -> Option<String> {
    if let TextAlter::Body(body) = change {
        return with_body(definition, body);
    }
    let read = tag_columns(definition);
    if !read.whole {
        return None;
    }
    let others = read.others.iter().filter(|clause| clause.key != "COMMENT");
    let others: Vec<String> = others.map(written).collect();
    let others = others.join(" ");
    let values = match change {
        TextAlter::Body(_) | TextAlter::UnsetValues => return Some(others),
        TextAlter::SetValues(values) => values.clone(),
        TextAlter::AddValues(added) => {
            let mut values = read.allowed.unwrap_or_default();
            let seen: HashSet<String> = values.iter().cloned().collect();
            values.extend(added.iter().filter(|v| !seen.contains(*v)).cloned());
            values
        }
        TextAlter::DropValues(dropped) => {
            let Some(mut values) = read.allowed else {
                return Some(others);
            };
            let dropped: HashSet<&String> = dropped.iter().collect();
            values.retain(|value| !dropped.contains(value));
            values
        }
    };
    let values: Vec<String> = values.iter().map(|v| quoted_comment(v)).collect();
    Some(
        [&format!("ALLOWED_VALUES {}", values.join(", ")), &others]
            .map(|part| part.trim_end())
            .join(" ")
            .trim_end()
            .to_string(),
    )
}

fn written(clause: &TagClause) -> String {
    let value = if clause.quoted {
        quoted_comment(&clause.value)
    } else {
        clause.value.clone()
    };
    format!("{} = {value}", clause.key)
}

fn with_body(definition: &str, body: &str) -> Option<String> {
    let old = policy_clauses(definition).ok()?;
    let head = with_cursor(definition, |mut c| {
        while c.next().ok_or("RETURNS")? != &Token::Arrow {}
        Ok(c.written_between(0, c.pos))
    });
    let bare = format!("{} {body}", head.ok()?);
    // Read alone, so that no clause at its end is taken for a part of it.
    let new = policy_clauses(&bare).ok()?;
    if new.body != body || new.exempt || new.comment.is_some() {
        return None;
    }
    if !old.exempt {
        return Some(bare);
    }
    let text = format!("{bare} EXEMPT_OTHER_POLICIES = TRUE");
    (policy_clauses(&text).ok()?.body == body).then_some(text)
}

/// Whether `text` is one whole expression.
fn is_expression(text: &str) -> bool {
    // What follows an expression is no error on its own, but it is in brackets.
    // Several with commas are a tuple there.
    let read = crate::limits::parse_expr(&format!("({text}\n)"));
    read.is_ok_and(|expr| !matches!(expr, Expr::Tuple(_)))
}

/// [`is_expression`] with the stack that `text` needs.
pub(crate) fn is_whole_expression(text: &str) -> bool {
    stack::on_stack(stack_size(text), || is_expression(text)).unwrap_or(false)
}

/// The clauses of a policy: `AS (<name> <type>, ...) RETURNS <type> -> <body>
/// [COMMENT = '<text>' [,]] [EXEMPT_OTHER_POLICIES = { TRUE | FALSE }]
/// [[WITH] TAG (...)]`. The tags aren't written (recorded 2026-12-30).
///
/// It reads the body as an expression, with the stack that its text needs: the
/// statement that asks for it can be a short one.
///
/// # Errors
/// The first clause that can't be written.
pub fn policy_clauses(definition: &str) -> Result<PolicyClauses, Clause> {
    let read = || with_cursor(definition, read_policy);
    stack::on_stack(stack_size(definition), read).unwrap_or_else(|_| Err("text".to_string()))
}

fn read_policy(mut c: Cursor<'_>) -> Result<PolicyClauses, Clause> {
    if !c.eat(&["AS"]) || c.peek() != Some(&Token::LParen) {
        return Err(here(&c));
    }
    let listed = arguments(&mut c, true).map_err(|_| "AS".to_string())?;
    let parameters = routine::parameters(&listed.parameters);
    if parameters.is_empty() || parameters.iter().any(|p| p.default.is_some()) {
        return Err("AS".to_string());
    }
    if !c.eat(&["RETURNS"]) {
        return Err(here(&c));
    }
    let from = c.pos;
    while c.peek() != Some(&Token::Arrow) {
        c.next().ok_or("RETURNS")?;
    }
    let returns = c.written_between(from, c.pos);
    c.next();
    let from = c.pos;
    while c.next().is_some() {}
    let mut to = before_tags(&mut c, from);
    let (mut comment, mut exempt) = (None, None);
    // An argument can be named `COMMENT`, and compared at the end of the body.
    while to > from + 3 && !is_expression(&c.written_between(from, to)) {
        c.pos = to - 1;
        if c.peek() == Some(&Token::Comma) {
            return Err(",".to_string());
        }
        c.pos = to - 3;
        // A body can be more than the parser reads, so it stays as written
        // where no clause follows it.
        let (Some(key), Some(Token::Eq)) = (c.word_at(0), c.peek_at(1)) else {
            // But no `KEY = (...)`, which can be credentials.
            c.pos = opening(&c, from, to).unwrap_or(from).saturating_sub(2);
            match c.word_at(0) {
                Some(key) if c.pos > from && c.peek_at(1) == Some(&Token::Eq) => return Err(key),
                _ => break,
            }
        };
        c.pos += 2;
        match (key.as_str(), c.word_at(0).as_deref()) {
            ("COMMENT", _) if comment.is_none() => {
                comment = Some(string(&mut c).ok_or(key)?);
            }
            ("EXEMPT_OTHER_POLICIES", Some(value @ ("TRUE" | "FALSE"))) if exempt.is_none() => {
                exempt = Some(value == "TRUE");
            }
            // Not a part of the body, which isn't an expression with it.
            _ => return Err(key),
        }
        to -= 3;
        // Between these two clauses, and nowhere else (recorded 2026-12-30).
        c.pos = to - 1;
        if c.peek() == Some(&Token::Comma) {
            to -= 1;
            c.pos = to.saturating_sub(3);
            let before = c.word_at(0);
            let clause = matches!(before.as_deref(), Some("COMMENT" | "EXEMPT_OTHER_POLICIES"));
            if !clause || c.peek_at(1) != Some(&Token::Eq) {
                return Err(",".to_string());
            }
        }
    }
    // `WITH` can stand in front of the first property (#1667, recorded 2027-01-01).
    if comment.is_some() || exempt.is_some() {
        c.pos = to - 1;
        to -= usize::from(to > from + 1 && c.word_at(0).as_deref() == Some("WITH"));
    }
    let body = c.written_between(from, to);
    if returns.is_empty() || body.is_empty() {
        return Err("RETURNS".to_string());
    }
    Ok(PolicyClauses {
        signature: listed.named,
        arguments: parameters,
        returns,
        body,
        exempt: exempt == Some(true),
        comment,
    })
}

/// Whether the cursor is at `(<tag> = '<value>', ...)`, which ends at `end`.
fn lists_tags(mut c: Cursor<'_>, end: usize) -> bool {
    loop {
        // The bracket or a comma.
        c.next();
        if name(&mut c, 3).is_err() || c.next() != Some(&Token::Eq) || string(&mut c).is_none() {
            return false;
        }
        if c.peek() != Some(&Token::Comma) {
            return c.pos + 1 == end;
        }
    }
}

/// Where the bracket opens that closes in front of `to`, if one does.
fn opening(c: &Cursor<'_>, from: usize, to: usize) -> Option<usize> {
    let mut c = c.clone();
    c.pos = to;
    let mut depth = 0_usize;
    while c.pos > from {
        c.pos -= 1;
        match c.peek() {
            Some(Token::RParen) => depth += 1,
            Some(Token::LParen) => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return (c.pos + 1 < to).then_some(c.pos);
        }
    }
    None
}

/// Where the text between `from` and the cursor, which is at its end, stops when
/// `[WITH] TAG (...)` is left out behind it.
fn before_tags(c: &mut Cursor<'_>, from: usize) -> usize {
    let end = c.pos;
    let Some(open) = opening(c, from, end) else {
        return end;
    };
    c.pos = open;
    let listed = lists_tags(c.clone(), end);
    let mut start = c.pos.saturating_sub(1);
    c.pos = start;
    if !listed || start <= from || c.word_at(0).as_deref() != Some("TAG") {
        return end;
    }
    c.pos = start - 1;
    if start - 1 > from && c.word_at(0).as_deref() == Some("WITH") {
        start -= 1;
    } else if is_expression(&c.written_between(from, end)) {
        // A function of that name.
        return end;
    }
    start
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The body, the comment and `EXEMPT_OTHER_POLICIES` of what follows `->`.
    fn behind(text: &str) -> Result<(String, Option<String>, bool), Clause> {
        policy_clauses(&format!(
            "as (v varchar, comment varchar) returns varchar -> {text}"
        ))
        .map(|p| (p.body, p.comment, p.exempt))
    }

    /// Which of them Snowflake takes, and what it keeps, is recorded on 2026-12-30.
    #[test]
    fn what_stands_behind_the_body_of_a_policy_is_no_part_of_it() {
        for (text, body, comment, exempt) in [
            ("v", "v", None, false),
            ("v with tag (d.s.t = 'x')", "v", None, false),
            ("v tag (t = 'x')", "v", None, false),
            (
                "v comment = 'c' with tag (d.s.t = 'x', u = 'y')",
                "v",
                Some("c"),
                false,
            ),
            (
                "case when true then v end comment = 'q', exempt_other_policies = true",
                "case when true then v end",
                Some("q"),
                true,
            ),
            (
                "v exempt_other_policies = false comment = $$d'd$$",
                "v",
                Some("d'd"),
                false,
            ),
            ("comment = 'x'", "comment = 'x'", None, false),
            (
                "v = 'a' and comment = 'x' comment = 'r'",
                "v = 'a' and comment = 'x'",
                Some("r"),
                false,
            ),
            ("v = tag(v)", "v = tag(v)", None, false),
            // Not read by the parser, and still no tag.
            ("{*} = tag(v)", "{*} = tag(v)", None, false),
            ("arr[0:1] || tag end", "arr[0:1] || tag end", None, false),
            ("(v)", "(v)", None, false),
            (
                "v = (select max(a) from t)",
                "v = (select max(a) from t)",
                None,
                false,
            ),
        ] {
            let want = (body.to_string(), comment.map(str::to_string), exempt);
            assert_eq!(behind(text), Ok(want), "{text}");
        }
    }

    #[test]
    fn clauses_that_a_policy_does_not_have_are_named() {
        for (text, clause) in [
            ("true with = 1", "WITH"),
            ("v credentials = (aws_key_id = 'a')", "CREDENTIALS"),
            ("v password = 'a'", "PASSWORD"),
            ("v comment = 'a' comment = 'b'", "COMMENT"),
            ("v, comment = 'b'", ","),
            ("v = 'a', comment = 'b'", ","),
            ("v comment = 'c',", ","),
            ("v comment = 'c', with tag (t = 'x')", ","),
            ("v exempt_other_policies = 1", "EXEMPT_OTHER_POLICIES"),
        ] {
            assert_eq!(behind(text), Err(clause.to_string()), "{text}");
        }
        let none = policy_clauses("as () returns boolean -> true");
        assert_eq!(none, Err("AS".to_string()));
    }

    #[test]
    fn a_text_is_altered_as_snowflake_does() {
        let strings = |values: &[&str]| values.iter().map(|v| (*v).to_string()).collect();
        let added = |text: &str, values: &[&str]| {
            altered_text(text, &TextAlter::AddValues(strings(values))).unwrap()
        };
        let dropped = |text: &str, values: &[&str]| {
            altered_text(text, &TextAlter::DropValues(strings(values))).unwrap()
        };
        assert_eq!(added("", &["z", "y"]), "ALLOWED_VALUES 'z', 'y'");
        let text = r"allowed_values 'it''s', 'x\\y' comment = 'c'";
        assert_eq!(
            added(text, &["it's", "n"]),
            r"ALLOWED_VALUES 'it''s', 'x\\y', 'n'"
        );
        assert_eq!(dropped(text, &["it's", "nope"]), r"ALLOWED_VALUES 'x\\y'");
        assert_eq!(dropped(text, &["it's", "x\\y"]), "ALLOWED_VALUES");
        assert_eq!(dropped("", &["a"]), "");
        assert_eq!(added("ALLOWED_VALUES", &["a"]), "ALLOWED_VALUES 'a'");
        assert_eq!(altered_text(text, &TextAlter::UnsetValues).unwrap(), "");
        assert_eq!(altered_text("propagate x", &TextAlter::UnsetValues), None);

        let body = |text: &str, new: &str| altered_text(text, &TextAlter::Body(new.into()));
        let text = "as (v int) returns int -> v -- c\n comment = 'c' exempt_other_policies = true";
        let new = body(text, "v + 1").unwrap();
        assert_eq!(
            new,
            "as (v int) returns int -> v + 1 EXEMPT_OTHER_POLICIES = TRUE"
        );
        assert_eq!(
            body(&new, "v").unwrap(),
            "as (v int) returns int -> v EXEMPT_OTHER_POLICIES = TRUE"
        );
        // Syntax errors on Snowflake.
        assert_eq!(body(text, "v comment = 'zz'"), None);
        assert_eq!(body(text, "v with tag (t = 'n')"), None);
    }

    /// `DESCRIBE` reads it on the stack of a short statement.
    #[test]
    fn a_long_body_is_read_on_a_stack_of_its_own() {
        let body = vec!["v"; 200_000].join(" || ");
        assert_eq!(behind(&body), Ok((body.clone(), None, false)));
        let joins = format!("exists (select 1 from t{})", " join t".repeat(5_000));
        assert_eq!(behind(&joins), Ok((joins.clone(), None, false)));
    }
}
