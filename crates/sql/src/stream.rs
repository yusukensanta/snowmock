//! The clauses of a `CREATE STREAM` behind its source (recorded on Snowflake
//! 2026-12-31, #1545). The source itself is kept as text, which `stored.rs` reads.

use std::collections::{BTreeMap, BTreeSet};

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::Token;

use crate::generic::{
    Cursor, ObjectAlter, is_parameter, name, no_such_alter, syntax, unknown_property,
};
use crate::tag_words::{at_end, value};
use snowmock_catalog::object_types::ObjectType;

/// The properties that are `TRUE` or `FALSE`, in the order in which Snowflake names
/// one of several with another value (recorded 2026-12-31).
const BOOLEANS: [&str; 3] = ["APPEND_ONLY", "SHOW_INITIAL_ROWS", "INSERT_ONLY"];

/// `091063`: what a stream can't be on.
#[must_use]
pub fn unsupported_target(kind: &str) -> SfError {
    SfError::new(
        "091063",
        "42601",
        format!(
            "Stream target type \"{kind}\" unsupported. Expected one of the following: Table, \
             View, External Table, Directory Table, Event Table, Dynamic Table, \
             Interactive Table."
        ),
    )
}

/// The comment of a stream whose `ON` is next, where `before` are the properties that
/// were read before it. Another type than `STREAM`, or a name of the source that can't
/// be read, leaves the statement as it is.
///
/// # Errors
/// - `091062` without `ON`, `091063` for a materialized view as the source.
/// - `001003` for another kind of source, for a property before `ON`, and for anything behind the source but
///   `AT (...)`, `BEFORE (...)` and `<property> = <value> [,] ...`.
/// - `001424` for a property written twice.
/// - `001008` for a number as the comment, and for a boolean property whose value
///   is another than `TRUE`, `FALSE`, `NULL` or a placeholder.
pub(crate) fn comment(
    ty: &str,
    mut c: Cursor<'_>,
    before: &BTreeMap<String, String>,
) -> SfResult<Option<String>> {
    // Before `ON` only: behind the source it is `001003`.
    c.eat(&["COPY", "GRANTS"]);
    if ty != "STREAM" {
        return Ok(None);
    }
    if c.word_at(0).as_deref() != Some("ON") {
        if matches!(c.peek(), None | Some(Token::SemiColon)) {
            return Err(SfError::new(
                "091062",
                "42601",
                "Stream target table name is not specified.",
            ));
        }
        // A word that no `=` follows.
        c.pos += 1;
        return Err(c.unexpected());
    }
    if !before.is_empty() {
        return Err(c.unexpected());
    }
    c.pos += 1;
    if c.eat(&["MATERIALIZED", "VIEW"]) {
        return Err(unsupported_target("Materialized View"));
    }
    let of_tables = ["EXTERNAL", "DYNAMIC", "EVENT", "DIRECTORY"];
    if c.word_at(1).as_deref() == Some("TABLE")
        && c.word_at(0)
            .is_some_and(|w| of_tables.contains(&w.as_str()))
    {
        c.pos += 1;
    }
    if !(c.eat(&["TABLE"]) || c.eat(&["VIEW"]) || c.eat(&["STAGE"]))
        || matches!(c.peek(), None | Some(Token::SemiColon))
    {
        return Err(c.unexpected());
    }
    if name(&mut c, 3).is_err() {
        return Ok(None);
    }
    if c.eat(&["AT"]) || c.eat(&["BEFORE"]) {
        c.group_text()?;
    }
    let mut comment = None;
    let mut seen = BTreeSet::new();
    let mut not_boolean: Option<(usize, SfError)> = None;
    while !matches!(c.peek(), None | Some(Token::SemiColon)) {
        let written = c.peek().map(ToString::to_string).unwrap_or_default();
        let Some(key) = c.word_at(0).filter(|_| c.peek_at(1) == Some(&Token::Eq)) else {
            // At the word that no `=` follows, or what is no word.
            c.pos += usize::from(c.word_at(0).is_some() && c.peek_at(1).is_some());
            return Err(c.unexpected());
        };
        c.pos += 2;
        let boolean = BOOLEANS.iter().position(|b| *b == key);
        if !seen.insert(key.clone()) {
            return Err(SfError::new(
                "001424",
                "42601",
                format!("SQL compilation error:\nduplicate property '{written}';"),
            ));
        }
        if boolean.is_some() {
            without_value(&mut c)?;
        }
        if let Some(rank) = boolean
            && not_boolean.as_ref().is_none_or(|(first, _)| rank < *first)
            && let Some(value) = not_a_boolean(&c)
        {
            not_boolean = Some((rank, invalid(&value, &written)));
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
                return Err(invalid(number, "comment"));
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
    not_boolean.map_or(Ok(comment), |(_, error)| Err(error))
}

/// Refuses what ends before a value, as a syntax error (recorded 2026-12-31).
fn without_value(c: &mut Cursor<'_>) -> SfResult<()> {
    if c.peek() == Some(&Token::Minus) && c.peek_at(1).is_none() {
        c.pos += 1;
    }
    match c.peek() {
        None | Some(Token::Comma | Token::SemiColon | Token::RParen) => Err(c.unexpected()),
        Some(_) => Ok(()),
    }
}

/// The value that is next, where it is one that a boolean property doesn't take.
/// Snowflake fails inside on `NULL` and on `$<variable>`, which are taken here, as is
/// a `?`.
fn not_a_boolean(c: &Cursor<'_>) -> Option<String> {
    match c.peek()? {
        Token::Word(word)
            if word.quote_style.is_none()
                && ["TRUE", "FALSE", "NULL"]
                    .iter()
                    .any(|w| word.value.eq_ignore_ascii_case(w)) =>
        {
            None
        }
        Token::Placeholder(_) => None,
        Token::Minus => c.peek_at(1).map(|next| format!("-{next}")),
        value => Some(value.to_string()),
    }
}

fn invalid(value: &str, key: &str) -> SfError {
    SfError::new(
        "001008",
        "22023",
        format!("SQL compilation error:\ninvalid value [{value}] for parameter '{key}'"),
    )
}

/// The `SET` or `UNSET` of an `ALTER STREAM`, but for tags, which `None` leaves to the
/// reader of any type (#1456, recorded 2027-01-01): a stream has only its comment,
/// and the parameters that are refused in another way.
///
/// # Errors
/// In this order: `001003` for what is no list of `<property> = <value> [,] ...`, or
/// of names apart by commas; `001424` for a property written twice; `001420` for
/// another one; `001008` for a comment that is a number, `TRUE` or `FALSE`.
pub(crate) fn alter(mut c: Cursor<'_>, ty: &ObjectType) -> Option<SfResult<ObjectAlter>> {
    // `SET TAG t = '…'`, and no property named `TAG`.
    if ty.name != "STREAM"
        || c.word_at(1).as_deref() == Some("TAG")
            && !matches!(c.peek_at(2), None | Some(Token::Eq | Token::Comma))
    {
        return None;
    }
    let set = c.eat(&["SET"]);
    if !set && !c.eat(&["UNSET"]) {
        return None;
    }
    Some(properties(c, ty, set))
}

fn properties(mut c: Cursor<'_>, ty: &ObjectType, set: bool) -> SfResult<ObjectAlter> {
    let no_list = no_such_alter(c.text(), ty.name);
    let mut seen = BTreeSet::new();
    let mut twice = None;
    let mut unknown = Vec::new();
    let mut not_text = None;
    let mut values = BTreeMap::new();
    let mut names = Vec::new();
    loop {
        let Some(Token::Word(word)) = c.next() else {
            return Err(no_list);
        };
        let written = word.to_string();
        let key = written.to_ascii_uppercase();
        if !seen.insert(key.clone()) {
            twice.get_or_insert(written.clone());
        }
        if key != "COMMENT" && !is_parameter(&key) {
            unknown.push(written);
        }
        if set {
            if c.next() != Some(&Token::Eq) {
                return Err(no_list);
            }
            let (text, refused) = comment_value(&mut c, &no_list)?;
            if key == "COMMENT" {
                not_text = not_text.or(refused);
            }
            values.insert(key, text);
        } else {
            names.push(key);
        }
        if at_end(&c) {
            break;
        }
        if c.peek() == Some(&Token::Comma) {
            c.next();
        } else if !set {
            return Err(no_list);
        }
        if at_end(&c) {
            return Err(no_list);
        }
    }
    if let Some(key) = twice {
        return Err(SfError::new(
            "001424",
            "42601",
            format!("SQL compilation error:\nduplicate property '{key}';"),
        ));
    }
    // Of several, Snowflake names the first by the alphabet.
    if let Some(key) = unknown.iter().min_by_key(|key| key.to_ascii_uppercase()) {
        return Err(unknown_property(ty, key));
    }
    if let Some(value) = not_text {
        return Err(invalid(&value, "comment"));
    }
    Ok(if set {
        ObjectAlter::Set(values)
    } else {
        ObjectAlter::Unset(names)
    })
}

/// The value that is next, as the text of a comment, and what `001008` names where it
/// is none (recorded 2027-01-01). Another property than the comment is refused before
/// its value is looked at.
fn comment_value(c: &mut Cursor<'_>, no_list: &SfError) -> SfResult<(String, Option<String>)> {
    let (first, second, from) = (c.peek(), c.peek_at(1), c.pos);
    // Not read here, and not recorded.
    if matches!(first, Some(Token::Placeholder(_))) {
        return Err(syntax("expected a property value"));
    }
    value(c).map_err(|_| no_list.clone())?;
    // A name of several parts is kept as written.
    let written = c.written_between(from, c.pos);
    let text = match first {
        Some(Token::SingleQuotedString(text)) => text.clone(),
        Some(Token::DollarQuotedString(text)) => text.value.clone(),
        Some(Token::Word(word)) if word.quote_style.is_none() => {
            let upper = word.value.to_ascii_uppercase();
            match upper.as_str() {
                _ if c.pos > from + 1 => written,
                // A bare word is read as a name, `NULL` is no comment, and no
                // comment is `TRUE` or `FALSE`.
                "TRUE" | "FALSE" => return Ok((written.clone(), Some(written))),
                "NULL" => String::new(),
                _ => upper,
            }
        }
        Some(Token::Word(word)) if c.pos == from + 1 => word.value.clone(),
        Some(Token::Number(number, _)) => return Ok((written, Some(number.clone()))),
        Some(Token::Minus | Token::LParen) => {
            let shown = match (first, second) {
                (Some(Token::Minus), Some(next)) => format!("-{next}"),
                (_, Some(next)) => next.to_string(),
                _ => String::new(),
            };
            return Ok((written, Some(shown)));
        }
        _ => written,
    };
    Ok((text, None))
}
