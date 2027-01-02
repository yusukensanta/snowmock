//! The words of `CREATE TABLE` that sqlparser doesn't read, and `ALTER TABLE
//! ... SET` of the properties of a table (#1716, recorded 2027-01-01).
//!
//! A property that would change what a later statement does, and that snowmock
//! doesn't model, is refused (`SNOWMOCK-0001`): ignored, it would give other
//! answers than Snowflake without a word.

use snowmock_core::{SfError, SfResult};
use sqlparser::tokenizer::{Location, Token, TokenWithSpan};

use crate::generic::{Cursor, RESERVED_WORDS, is_parameter, name, offset, syntax};
use crate::literals::Tokenizer;
use crate::tag_words::{at_end, is_property};
use crate::{Compiled, TableChange};

/// The properties that `ALTER TABLE ... SET` knows. Another one that is no
/// parameter is `001420`.
const PROPERTIES: &[&str] = &[
    "CHANGE_TRACKING",
    "COMMENT",
    "DATA_METRIC_SCHEDULE",
    "DATA_RETENTION_TIME_IN_DAYS",
    "DEFAULT_DDL_COLLATION",
    "ENABLE_DATA_COMPACTION",
    "ENABLE_SCHEMA_EVOLUTION",
    "ERROR_LOGGING",
    "MAX_DATA_EXTENSION_TIME_IN_DAYS",
    "ROW_TIMESTAMP",
    "STAGE_COPY_OPTIONS",
    "STAGE_FILE_FORMAT",
];

/// A value as its tokens, the brackets of a list included.
type Written<'a> = Vec<&'a Token>;

fn invalid(key: &str, value: &[&Token]) -> SfError {
    let value: String = value.iter().map(ToString::to_string).collect();
    let value = match value.to_ascii_uppercase().as_str() {
        word @ ("TRUE" | "FALSE") => word.to_string(),
        _ => value,
    };
    SfError::new(
        "001008",
        "22023",
        format!("SQL compilation error:\ninvalid value [{value}] for parameter '{key}'"),
    )
}

/// `TRUE` or `FALSE`, unquoted.
fn flag(value: &[&Token]) -> Option<bool> {
    match value {
        [Token::Word(w)] if w.quote_style.is_none() => w.value.to_ascii_lowercase().parse().ok(),
        _ => None,
    }
}

/// The comment that `COMMENT = <value>` gives, `None` for `NULL`. A word
/// without quotes is taken in capitals, a quoted one as it is.
fn comment_of(value: &[&Token]) -> SfResult<Option<String>> {
    match value {
        [Token::SingleQuotedString(text)] => Ok(Some(text.clone())),
        [Token::DollarQuotedString(text)] => Ok(Some(text.value.clone())),
        [Token::Word(w)] if w.quote_style.is_some() => Ok(Some(w.value.clone())),
        [Token::Word(w)] => {
            let word = w.value.to_ascii_uppercase();
            match word.as_str() {
                "NULL" => Ok(None),
                "TRUE" | "FALSE" => Err(invalid("COMMENT", value)),
                word if RESERVED_WORDS.contains(&word) => Err(SfError::new(
                    "001003",
                    "42000",
                    format!(
                        "SQL compilation error:\nsyntax error unexpected '{}'.",
                        w.value
                    ),
                )),
                _ => Ok(Some(w.value.to_uppercase())),
            }
        }
        _ => Err(invalid("COMMENT", value)),
    }
}

/// The comment of a sequence behind `COMMENT =`: as a table's, but `NULL` isn't
/// recorded and stays refused.
pub(crate) fn comment_value(c: &mut Cursor<'_>) -> SfResult<String> {
    let value = take(c)?;
    comment_of(&value)?.ok_or_else(|| syntax("expected a string after COMMENT ="))
}

/// `(TYPE = CSV)`, the format of a table's stage as it is.
fn is_csv(value: &[&Token]) -> bool {
    let word = |t: &Token, expected: &str| match t {
        Token::Word(w) => w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected),
        Token::SingleQuotedString(s) => s.eq_ignore_ascii_case(expected),
        _ => false,
    };
    matches!(value, [Token::LParen, key, Token::Eq, format, Token::RParen]
        if word(key, "TYPE") && word(format, "CSV"))
}

/// What the property `key` with `value` changes, `None` for nothing.
fn change(key: &str, value: &[&Token]) -> SfResult<Option<TableChange>> {
    let unsupported = || {
        Err(SfError::not_supported(format!(
            "ALTER TABLE ... SET {key} with that value"
        )))
    };
    match key {
        "COMMENT" => Ok(Some(TableChange::SetComment(comment_of(value)?))),
        "CHANGE_TRACKING" => flag(value)
            .map(|on| Some(TableChange::SetChangeTracking(on)))
            .ok_or_else(|| invalid(key, value)),
        "ENABLE_SCHEMA_EVOLUTION" => flag(value)
            .map(|on| Some(TableChange::SetSchemaEvolution(on)))
            .ok_or_else(|| invalid(key, value)),
        // How Snowflake stores the table: no statement answers differently.
        "ENABLE_DATA_COMPACTION" => flag(value).map(|_| None).ok_or_else(|| invalid(key, value)),
        "DATA_RETENTION_TIME_IN_DAYS" => match value {
            // As `UNSET`.
            [Token::Word(w)] if w.value.eq_ignore_ascii_case("null") => {
                Ok(Some(TableChange::SetRetention(None)))
            }
            [Token::Number(days, _)] => days
                .parse()
                .map(|days| Some(TableChange::SetRetention(Some(days))))
                .map_err(|_| invalid(key, value)),
            _ => Err(invalid(key, value)),
        },
        "ERROR_LOGGING" if flag(value) == Some(false) => Ok(None),
        "STAGE_FILE_FORMAT" if is_csv(value) => Ok(None),
        _ => unsupported(),
    }
}

/// The value at the cursor: a token, a signed number, or a list in brackets.
fn take<'a>(c: &mut Cursor<'a>) -> SfResult<Written<'a>> {
    let mut value = Vec::new();
    let mut depth = 0_usize;
    loop {
        let Some(token) = c.peek() else {
            return Err(c.unexpected_or_end());
        };
        match token {
            Token::LParen => depth += 1,
            Token::RParen if depth > 0 => depth -= 1,
            Token::RParen | Token::Comma | Token::SemiColon if depth == 0 => {
                return Err(c.unexpected());
            }
            _ => {}
        }
        c.next();
        value.push(token);
        if depth == 0 && *token != Token::Minus {
            return Ok(value);
        }
    }
}

/// `ALTER TABLE <name> SET <key> = <value> [[,] ...]`, after `ALTER`; `None`
/// for any other statement, and for one that names a parameter that is none of
/// a table's.
pub(crate) fn alter_table(c: &Cursor<'_>) -> Option<SfResult<Compiled>> {
    let mut c = c.clone();
    if !c.eat(&["TABLE"]) {
        return None;
    }
    let if_exists = c.eat(&["IF", "EXISTS"]);
    let table = name(&mut c, 3).ok()?;
    // `START` and `INCREMENT` are a sequence's words and stay a syntax error.
    if !(c.eat(&["SET"]) && is_property(&c))
        || matches!(c.word_at(0).as_deref(), Some("START" | "INCREMENT"))
    {
        return None;
    }
    let pairs = match pairs(&mut c) {
        Ok(pairs) => pairs,
        Err(e) => return Some(Err(e)),
    };
    // A property that a table doesn't have is the first error, the first by the
    // alphabet of several.
    let known = |key: &str| PROPERTIES.contains(&key) || key == "FILE_FORMAT" || is_parameter(key);
    if let Some(key) = pairs.iter().map(|(k, _)| k).filter(|k| !known(k)).min() {
        return Some(Err(SfError::new(
            "001420",
            "22023",
            format!("SQL compilation error:\ninvalid property '{key}' for 'TABLE'"),
        )));
    }
    if pairs.iter().any(|(key, _)| key == "FILE_FORMAT") {
        return Some(Err(SfError::new(
            "000002",
            "0A000",
            "Unsupported feature 'FILE_FORMAT'.",
        )));
    }
    if pairs.iter().any(|(k, _)| !PROPERTIES.contains(&k.as_str())) {
        return None;
    }
    let mut changes: Vec<TableChange> = Vec::new();
    for (key, value) in &pairs {
        match change(key, value) {
            Ok(Some(found)) => {
                // Of a property written twice, the last counts.
                changes.retain(|c| std::mem::discriminant(c) != std::mem::discriminant(&found));
                changes.push(found);
            }
            Ok(None) => {}
            Err(e) => return Some(Err(e)),
        }
    }
    // Still an `ALTER TABLE`, which a view or a missing table refuses.
    if changes.is_empty() {
        changes.push(TableChange::Nothing);
    }
    Some(Ok(Compiled::AlterTable {
        name: table,
        if_exists,
        changes,
    }))
}

fn pairs<'a>(c: &mut Cursor<'a>) -> SfResult<Vec<(String, Written<'a>)>> {
    let mut pairs = Vec::new();
    loop {
        let Some(key) = c.word_at(0).filter(|_| is_property(c)) else {
            return Err(c.unexpected_or_end());
        };
        c.pos += 2;
        pairs.push((key, take(c)?));
        let comma = c.peek() == Some(&Token::Comma);
        if comma {
            c.next();
        }
        if !comma && at_end(c) {
            break;
        }
    }
    if c.peek() == Some(&Token::SemiColon) {
        c.next();
    }
    if !c.done() {
        return Err(c.unexpected());
    }
    Ok(pairs)
}

/// `sql` with `edits`, which stand in their order; `None` without any.
fn apply(sql: &str, edits: Vec<Edit>) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(sql.len());
    let mut kept = 0;
    for (start, end, with) in edits {
        out.push_str(&sql[kept..start]);
        if with.is_empty() {
            // Blanks, with the lines as they were: errors name places.
            out.extend(
                sql[start..end]
                    .chars()
                    .map(|c| if c == '\n' { c } else { ' ' }),
            );
        } else {
            out.push_str(&with);
        }
        kept = end;
    }
    out.push_str(&sql[kept..]);
    Some(out)
}

/// The bracket that follows a column list written behind the name, which stands
/// at `at`. Other brackets can come in front of the columns: `CLUSTER BY (a)(…)`.
fn second_column_list<'a>(tokens: &[&'a TokenWithSpan], mut at: usize) -> Option<&'a Token> {
    let is = |at: usize, word: &str| {
        matches!(tokens.get(at).map(|t| &t.token), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
    };
    if is(at, "IF") && is(at + 1, "NOT") && is(at + 2, "EXISTS") {
        at += 3;
    }
    // `IDENTIFIER(…)` is a name, not a name and its columns.
    if is(at, "IDENTIFIER") && tokens.get(at + 1).map(|t| &t.token) == Some(&Token::LParen) {
        at = value_end(tokens, at + 1)?;
    }
    while tokens.get(at + 1).map(|t| &t.token) == Some(&Token::Period) {
        at += 2;
    }
    if tokens.get(at + 1)?.token != Token::LParen {
        return None;
    }
    let end = value_end(tokens, at + 1)?;
    let next = &tokens.get(end + 1)?.token;
    (*next == Token::LParen).then_some(next)
}

/// The properties that a table is given once only (recorded 2027-01-01).
const ONCE: [&str; 3] = [
    "COMMENT",
    "DATA_RETENTION_TIME_IN_DAYS",
    "ENABLE_DATA_COMPACTION",
];

fn written_twice(key: &str) -> SfError {
    SfError::new(
        "001424",
        "22023",
        format!("SQL compilation error:\nduplicate property '{key}';"),
    )
}

fn unexpected(token: Option<&Token>) -> SfError {
    let found = token.map(ToString::to_string).unwrap_or_default();
    syntax(&format!("unexpected '{found}'"))
}

/// A piece of text to replace, as byte offsets; with nothing, blanks.
type Edit = (usize, usize, String);

/// The last token of the value that begins at `from`, `None` without one.
fn value_end(tokens: &[&TokenWithSpan], from: usize) -> Option<usize> {
    if tokens.get(from)?.token != Token::LParen {
        return Some(from);
    }
    let mut open = 0_usize;
    for (at, token) in tokens.iter().enumerate().skip(from) {
        match token.token {
            Token::LParen => open += 1,
            Token::RParen => open -= 1,
            _ => {}
        }
        if open == 0 {
            return Some(at);
        }
    }
    None
}

/// What takes the place of `<key> = <value>` of a `CREATE TABLE`, `None` for
/// one that stays.
fn setting(sql: &str, written: &[&TokenWithSpan]) -> SfResult<Option<Edit>> {
    let [key, _, value @ ..] = written else {
        return Ok(None);
    };
    let Token::Word(word) = &key.token else {
        return Ok(None);
    };
    let (Some(first), Some(last)) = (value.first(), value.last()) else {
        return Ok(None);
    };
    let tokens: Vec<&Token> = value.iter().map(|t| &t.token).collect();
    let (start, end) = (offset(sql, key.span.start), offset(sql, last.span.end));
    let key_end = offset(sql, key.span.end);
    let blank = Ok(Some((start, end, String::new())));
    let unsupported = |what: &str| {
        Err(SfError::not_supported(format!(
            "CREATE TABLE ... {what} with that value"
        )))
    };
    match word.value.to_ascii_uppercase().as_str() {
        "COMMENT" if matches!(first.token, Token::Word(_) | Token::Number(..)) => {
            let Some(text) = comment_of(&tokens)? else {
                return Ok(None);
            };
            // From the `=` on, in the room it had if it fits there.
            let text = format!("='{}'", text.replace('\\', "\\\\").replace('\'', "''"));
            // By hand: a format width has a limit, and panics above it.
            let blanks = " ".repeat((end - key_end).saturating_sub(text.len()));
            Ok(Some((key_end, end, blanks + &text)))
        }
        "ERROR_LOGGING" => match flag(&tokens) {
            Some(false) => blank,
            Some(true) => unsupported("ERROR_LOGGING"),
            None => Ok(None),
        },
        "STAGE_FILE_FORMAT" if is_csv(&tokens) => blank,
        // How Snowflake stores the table: no statement answers differently.
        "ENABLE_DATA_COMPACTION" if flag(&tokens).is_some() => blank,
        what @ ("STAGE_FILE_FORMAT" | "STAGE_COPY_OPTIONS") => unsupported(what),
        _ => Ok(None),
    }
}

/// A `CREATE TABLE` as sqlparser can read it: a comment that is a word is a
/// string, and the clauses that change nothing are blanks. `None` when there
/// is nothing to change.
///
/// # Errors
/// `001008` for a comment that is a number or a boolean, `SNOWMOCK-0001` for a
/// setting that snowmock doesn't model.
pub(crate) fn create_table(sql: &str) -> SfResult<Option<String>> {
    let first = crate::ddl::after_comments(sql).get(..6);
    if !first.is_some_and(|w| w.eq_ignore_ascii_case("create")) {
        return Ok(None);
    }
    // What can't be read is the parser's error.
    let Ok(tokens) = Tokenizer::new(sql).tokenize_with_location() else {
        return Ok(None);
    };
    let tokens: Vec<&TokenWithSpan> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect();
    let is = |at: usize, expected: &str| {
        matches!(tokens.get(at).map(|t| &t.token), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected))
    };
    let token = |at: usize| tokens.get(at).map(|t| &t.token);
    // `CREATE [OR REPLACE] [<modifier> ...] TABLE`: words only.
    let Some(table) = (1..tokens.len())
        .take_while(|&at| matches!(token(at), Some(Token::Word(_))))
        .find(|&at| is(at, "TABLE"))
    else {
        return Ok(None);
    };
    let byte = |at: Location| offset(sql, at);
    let mut edits: Vec<Edit> = Vec::new();
    // Behind `LIKE` or `CLONE`, `COPY TAGS` would copy tags, which isn't modelled.
    let mut source = false;
    let mut depth = 0_usize;
    let mut at = table + 1;
    let mut seen = std::collections::BTreeSet::new();
    if let Some(second) = second_column_list(&tokens, table + 1) {
        return Err(unexpected(Some(second)));
    }
    while at < tokens.len() {
        let closes_empty = depth == 1
            && token(at) == Some(&Token::RParen)
            && token(at - 1) == Some(&Token::LParen);
        if closes_empty {
            return Err(unexpected(token(at)));
        }
        match token(at) {
            Some(Token::LParen) => depth += 1,
            Some(Token::RParen) => depth = depth.saturating_sub(1),
            _ => {}
        }
        // Another statement isn't this one's to read.
        if depth == 0 && (is(at, "AS") || token(at) == Some(&Token::SemiColon)) {
            break;
        }
        source |= depth == 0 && (is(at, "LIKE") || is(at, "CLONE"));
        // Refused as on Snowflake, where the parser takes them (recorded
        // 2027-01-01): a comment without `=`, and a pair of empty brackets.
        if depth == 0
            && is(at, "COMMENT")
            && matches!(token(at + 1), Some(Token::SingleQuotedString(_)))
        {
            return Err(unexpected(token(at + 1)));
        }

        if depth != 0 {
            at += 1;
            continue;
        }
        if is(at, "COPY") && is(at + 1, "TAGS") && !source {
            edits.push((
                byte(tokens[at].span.start),
                byte(tokens[at + 1].span.end),
                String::new(),
            ));
            at += 2;
            continue;
        }
        if token(at + 1) != Some(&Token::Eq) || token(at + 2) == Some(&Token::SemiColon) {
            at += 1;
            continue;
        }
        if let Some(key) = ONCE.iter().find(|key| is(at, key))
            && !seen.insert(*key)
        {
            // As the statement writes it.
            let written = token(at).map(ToString::to_string).unwrap_or_default();
            return Err(written_twice(&written));
        }
        let Some(last) = value_end(&tokens, at + 2) else {
            break;
        };
        if let Some(edit) = setting(sql, &tokens[at..=last])? {
            edits.push(edit);
        }
        at = last + 1;
        // A comma may follow a property, also the last one, and no other clause.
        if token(at) == Some(&Token::Comma) {
            let comma = tokens[at].span;
            edits.push((
                offset(sql, comma.start),
                offset(sql, comma.end),
                String::new(),
            ));
            at += 1;
        }
    }
    Ok(apply(sql, edits))
}
