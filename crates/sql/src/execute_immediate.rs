//! `EXECUTE IMMEDIATE`: a statement that comes as text.
//!
//! ```text
//! EXECUTE IMMEDIATE { '<statement>' | $<variable> | ? | (<query>) }
//! EXECUTE IMMEDIATE FROM { @<stage>/<path> | '@<stage>/<path>' }
//! ```
//!
//! This only finds where the text is. The service puts it in place of the
//! statement, so that everything after it is as if the text had been sent.
//! All of it was recorded on Snowflake on 2026-12-26 (`docs/internals/scripting.md`).

use snowmock_core::{Ident, SfError, SfResult};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::Placeholder;
use crate::block_body::block_body;
use crate::dml_errors::Tokens;

/// Where an `EXECUTE IMMEDIATE` has its statement from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementText {
    /// A string, or a query in brackets.
    Given(String),
    /// `FROM <location>`: the statements of a staged file. The location as it
    /// is written, without quotes.
    File(String),
    /// `$name`
    Variable {
        /// Canonical variable name.
        name: String,
        /// Where it stands.
        at: Placeholder,
    },
    /// `?`, `:1`
    Bind {
        /// 1-based position in the request's bindings.
        position: usize,
        /// Where it stands.
        at: Placeholder,
    },
}

/// What the `EXECUTE IMMEDIATE` in `sql` runs; `None` when `sql` is another
/// statement.
///
/// # Errors
/// - `001003` / `42000` for anything else than one of the forms above.
/// - `002041` / `42601` for `USING`, which only a script can have.
/// - `SNOWMOCK-0001` for `USING` and other options of `EXECUTE IMMEDIATE FROM`.
pub fn execute_immediate(sql: &str) -> SfResult<Option<StatementText>> {
    if crate::stage::first_word(sql).as_deref() != Some("EXECUTE") {
        return Ok(None);
    }
    crate::lexical::check(sql)?;
    let Ok(tokens) = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize_with_location() else {
        return Ok(None);
    };
    let mut tokens: Vec<_> = tokens
        .into_iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
        .collect();
    while tokens.last().is_some_and(|t| t.token == Token::SemiColon) {
        tokens.pop();
    }
    if !tokens.get(1).is_some_and(|t| is_word(t, "IMMEDIATE")) {
        return Ok(None);
    }
    if tokens.get(2).is_some_and(|t| is_word(t, "FROM")) && tokens.len() > 3 {
        return from_file(&sql[offset(sql, &tokens[3])..]).map(Some);
    }
    let unexpected = |at: usize| Tokens::of(sql).unexpected(&[at]);
    let mut brackets = 0;
    while tokens
        .get(2 + brackets)
        .is_some_and(|t| t.token == Token::LParen)
    {
        brackets += 1;
    }
    let at = 2 + brackets;
    let Some(first) = tokens.get(at) else {
        return Err(unexpected(at));
    };
    if brackets > 0 && (is_word(first, "SELECT") || is_word(first, "WITH")) {
        // A path of a stage can look like a comment, or like the end of the brackets.
        let trimmed = sql.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
        if tokens.iter().any(|t| t.token.to_string().starts_with('@'))
            && let Some(inside) = trimmed.strip_suffix(')')
        {
            let start = offset(sql, &tokens[2]) + 1;
            let text = inside.get(start..).unwrap_or_default();
            return Ok(Some(StatementText::Given(text.to_string())));
        }
        return query(sql, &tokens).map_or_else(|end| Err(unexpected(end)), |q| Ok(Some(q)));
    }
    let (text, mut next) = match (&first.token, tokens.get(at + 1).map(|t| &t.token)) {
        (Token::SingleQuotedString(text), _) => (StatementText::Given(text.clone()), at + 1),
        (Token::DollarQuotedString(text), _) if text.tag.is_none() => {
            (StatementText::Given(text.value.clone()), at + 1)
        }
        (Token::Placeholder(text), _) if text == "?" => (
            StatementText::Bind {
                position: 1,
                at: placeholder(first, text),
            },
            at + 1,
        ),
        (Token::Placeholder(text), _) if text.starts_with('$') => (
            StatementText::Variable {
                name: Ident::normalize(&text[1..]).as_str().to_string(),
                at: placeholder(first, text),
            },
            at + 1,
        ),
        // Snowflake names what follows the colon.
        (Token::Colon, Some(Token::Number(number, _))) => (
            StatementText::Bind {
                position: number.parse().unwrap_or(usize::MAX),
                at: placeholder(first, number),
            },
            at + 2,
        ),
        (Token::Colon, Some(Token::Word(word))) => {
            return Err(placeholder(first, &word.value).missing_bind());
        }
        (Token::Comma | Token::RParen | Token::SemiColon, _) => return Err(unexpected(at)),
        (Token::Word(_), _) if is_word(first, "SELECT") => return Err(unexpected(at)),
        _ => return Err(no_text(first)),
    };
    for _ in 0..brackets {
        match tokens.get(next) {
            Some(t) if t.token == Token::RParen => next += 1,
            Some(t) if is_operator(&t.token) => return Err(no_text(t)),
            _ => return Err(unexpected(next)),
        }
    }
    match tokens.get(next) {
        None => Ok(Some(text)),
        Some(t) if is_word(t, "USING") => {
            Err(using(&tokens, next + 1).map_or_else(unexpected, |()| unsupported()))
        }
        Some(t) if is_operator(&t.token) => Err(no_text(t)),
        Some(_) => Err(unexpected(next)),
    }
}

/// Whether `token` is the unquoted word `word`.
/// What follows `FROM`: a location, in quotes or not.
fn from_file(rest: &str) -> SfResult<StatementText> {
    let (location, after) = if let Some(quoted) = rest.strip_prefix('\'') {
        quoted
            .split_once('\'')
            .ok_or_else(|| SfError::not_supported("EXECUTE IMMEDIATE FROM with this location"))?
    } else {
        let end = rest.find([' ', '\t', '\r', '\n', '(', ';']);
        rest.split_at(end.unwrap_or(rest.len()))
    };
    // Comments, such as a tool's query tag, may follow.
    let bare = Tokenizer::new(&SnowflakeDialect {}, after)
        .tokenize()
        .is_ok_and(|tokens| {
            tokens
                .iter()
                .all(|t| matches!(t, Token::Whitespace(_) | Token::SemiColon | Token::EOF))
        });
    if !bare {
        return Err(SfError::not_supported(
            "EXECUTE IMMEDIATE FROM with USING or other options",
        ));
    }
    Ok(StatementText::File(location.to_string()))
}

/// A statement of a script file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatement {
    /// The line it starts on, counted from 1.
    pub line: u64,
    /// Where it starts in that line, counted from 0.
    pub position: u64,
    /// Its text, without the `;`.
    pub text: String,
}

/// The statements of a script file: what stands between its semicolons, but for
/// comments.
///
/// # Errors
/// As a statement for text that can't be read, `000900` for a file without a
/// statement, and `SNOWMOCK-0001` for a block of Snowflake Scripting.
pub fn file_statements(script: &str) -> SfResult<Vec<FileStatement>> {
    crate::lexical::check(script)?;
    let tokens = Tokenizer::new(&SnowflakeDialect {}, script)
        .tokenize_with_location()
        .map_err(|_| SfError::not_supported("a script file that snowmock can't split"))?;
    // Where each line starts, so that a long file is read once.
    let lines: Vec<usize> = std::iter::once(0)
        .chain(script.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let offset = |token: &TokenWithSpan| {
        let line = usize::try_from(token.span.start.line).unwrap_or(usize::MAX);
        let column = usize::try_from(token.span.start.column).unwrap_or(usize::MAX);
        let start = line.checked_sub(1).and_then(|at| lines.get(at));
        let start = start.copied().unwrap_or(script.len());
        let mut chars = script[start..].char_indices();
        chars
            .nth(column.saturating_sub(1))
            .map_or(script.len(), |(at, _)| start + at)
    };
    let mut statements = Vec::new();
    let tokens: Vec<&TokenWithSpan> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
        .collect();
    let mut first: Option<&TokenWithSpan> = None;
    // Up to here a `;` is one of a body that is a block.
    let mut body_end = 0;
    let mut end = |first: &TokenWithSpan, to: usize| {
        let text = script[offset(first)..to].trim_end().to_string();
        statements.push(FileStatement {
            line: first.span.start.line,
            position: first.span.start.column.saturating_sub(1),
            text,
        });
    };
    for (at, token) in tokens.iter().copied().enumerate() {
        match &token.token {
            Token::SemiColon if at >= body_end => {
                if let Some(first) = first.take() {
                    end(first, offset(token));
                }
            }
            _ if first.is_none() => {
                first = Some(token);
                body_end = block_body(&tokens[at..]).map_or(0, |(_, last)| at + last);
            }
            _ => {}
        }
    }
    if let Some(first) = first {
        end(first, script.len());
    }
    if statements.is_empty() {
        return Err(SfError::new(
            "000900",
            "42601",
            "SQL compilation error:\nEmpty SQL statement.",
        ));
    }
    if statements.iter().any(|s| crate::script::is_block(&s.text)) {
        return Err(SfError::not_supported(
            "a block of Snowflake Scripting in a script file",
        ));
    }
    Ok(statements)
}

fn is_word(token: &TokenWithSpan, word: &str) -> bool {
    matches!(&token.token, Token::Word(w)
        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
}

fn is_operator(token: &Token) -> bool {
    !matches!(
        token,
        Token::Word(_)
            | Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::Placeholder(_)
            | Token::Comma
            | Token::Period
            | Token::Colon
            | Token::SemiColon
            | Token::LParen
            | Token::RParen
    )
}

fn placeholder(token: &TokenWithSpan, text: &str) -> Placeholder {
    Placeholder::new(text, token.span.start)
}

/// Snowflake's error for an expression where the text should be. It has no place.
fn no_text(token: &TokenWithSpan) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!(
            "SQL compilation error:\nsyntax error line 1 at position 0 unexpected '{}'.",
            token.token
        ),
    )
}

/// `USING` where no script has variables for it.
fn unsupported() -> SfError {
    SfError::new(
        "002041",
        "42601",
        "SQL compilation error:\nUnsupported statement type 'execute'.",
    )
}

/// The query in the brackets that open at the third token, or the token that
/// doesn't belong there.
fn query(sql: &str, tokens: &[TokenWithSpan]) -> Result<StatementText, usize> {
    let mut depth = 0usize;
    let mut end = None;
    for (at, t) in tokens.iter().enumerate().skip(2) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            end = Some(at);
            break;
        }
    }
    let end = end.ok_or(tokens.len())?;
    if end + 1 < tokens.len() {
        return Err(end + 1);
    }
    let offset = |at: usize| offset(sql, &tokens[at]);
    Ok(StatementText::Given(
        sql[offset(2) + 1..offset(end)].to_string(),
    ))
}

/// The place of `token` in the bytes of `sql`.
fn offset(sql: &str, token: &TokenWithSpan) -> usize {
    let start = token.span.start;
    let (mut line, mut column) = (1, 1);
    for (offset, c) in sql.char_indices() {
        if (line, column) == (start.line, start.column) {
            return offset;
        }
        if c == '\n' {
            (line, column) = (line + 1, 1);
        } else {
            column += 1;
        }
    }
    sql.len()
}

/// Checks the names in brackets after `USING`, or gives the token that is wrong.
fn using(tokens: &[TokenWithSpan], from: usize) -> Result<(), usize> {
    let is = |at: usize, token: &Token| tokens.get(at).is_some_and(|t| t.token == *token);
    if !is(from, &Token::LParen) {
        return Err(from);
    }
    let mut at = from + 1;
    loop {
        if !matches!(tokens.get(at).map(|t| &t.token), Some(Token::Word(_))) {
            return Err(at);
        }
        at += 1;
        if is(at, &Token::RParen) {
            break;
        }
        if !is(at, &Token::Comma) {
            return Err(at);
        }
        at += 1;
    }
    if at + 1 < tokens.len() {
        return Err(at + 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::file_statements;

    #[test]
    fn a_script_file_keeps_an_unquoted_body_whole() {
        let procedure = "create procedure p() returns int language sql as begin\n  return 1;\nend";
        let task = "alter task t modify as declare x int; begin select 1; end";
        let script = format!("{procedure};\n{task};\nbegin transaction;\nselect 1 as end;\n");
        let texts: Vec<String> = file_statements(&script)
            .unwrap()
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert_eq!(
            texts,
            [procedure, task, "begin transaction", "select 1 as end"]
        );
    }
}
