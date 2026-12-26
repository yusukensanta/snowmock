//! What Snowflake's lexer refuses and sqlparser does not: a `/*` with no end,
//! which the statements about stages took for a comment to the end of the
//! text, and `#`, which sqlparser reads as the start of a comment.
//!
//! This runs before every other reader of a statement, so that none of them
//! acts on a statement Snowflake would not run (issue #563).

use snowmock_core::{SfError, SfResult};

/// # Errors
/// `001003` / `42000` for the first `/*` without `*/`, or `#` outside a
/// string, a quoted name, a comment and a stage location.
pub(crate) fn check(sql: &str) -> SfResult<()> {
    let mut at = 0;
    while let Some(c) = sql[at..].chars().next() {
        let rest = &sql[at..];
        at += match c {
            '\'' => quoted(rest, '\'', true),
            '"' => quoted(rest, '"', false),
            '$' if rest.starts_with("$$") => rest[2..].find("$$").map_or(rest.len(), |end| end + 4),
            '-' if rest.starts_with("--") => line(rest),
            '/' if rest.starts_with("//") => line(rest),
            '/' if rest.starts_with("/*") => match rest[2..].find("*/") {
                Some(end) => end + 4,
                None => return Err(refusal(sql, sql.len(), "parse", "near '<EOF>'")),
            },
            '#' => {
                // Snowflake names the `#` and the character after it.
                let found: String = rest.chars().take(2).collect();
                let found = format!("unexpected '{found}'");
                return Err(refusal(sql, at, "syntax", &found));
            }
            '@' => location(rest),
            // A word, so that `$$` inside a name opens no string.
            c if c.is_alphabetic() || c == '_' => {
                if rest
                    .get(..7)
                    .is_some_and(|start| start.eq_ignore_ascii_case("file://"))
                {
                    // A local path, as `PUT` and `GET` take it without quotes.
                    rest.find(char::is_whitespace).unwrap_or(rest.len())
                } else {
                    rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                        .unwrap_or(rest.len())
                }
            }
            c => c.len_utf8(),
        };
    }
    Ok(())
}

/// The length of the string or quoted name at the start of `text`. A doubled
/// quote reads as two of them, one after the other. One without an end takes
/// the rest, for the parser to refuse.
fn quoted(text: &str, quote: char, escapes: bool) -> usize {
    let mut chars = text.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return i + 1;
        }
        if escapes && c == '\\' {
            chars.next();
        }
    }
    text.len()
}

/// The length of a `--` or `//` comment, without its line break.
fn line(text: &str) -> usize {
    text.find('\n').unwrap_or(text.len())
}

/// The length of a stage location, `@stage/path`, which can hold `#` and `/*`.
fn location(text: &str) -> usize {
    let mut at = 1;
    while let Some(c) = text[at..].chars().next() {
        at += match c {
            '"' => quoted(&text[at..], '"', false),
            '\'' | ';' | '(' | ')' | ',' => break,
            c if c.is_whitespace() => break,
            c => c.len_utf8(),
        };
    }
    at
}

/// Snowflake's error at the byte `offset`: lines from 1, characters from 0.
fn refusal(sql: &str, offset: usize, kind: &str, what: &str) -> SfError {
    let before = &sql[..offset];
    let line = before.matches('\n').count() + 1;
    let position = before.rsplit('\n').next().unwrap_or(before).chars().count();
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\n{kind} error line {line} at position {position} {what}."),
    )
}
