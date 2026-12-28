//! `X'…'` holds pairs of hexadecimal digits (#1231). Snowflake checks each one
//! when it compiles a statement, whether or not it is ever computed (recorded
//! 2026-12-28).

use snowmock_core::{SfError, SfResult};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Whitespace};

/// Fails for a binary literal of `sql` that isn't pairs of digits, also one in
/// the body of a procedure or a function in SQL. The text of a task, a pipe or
/// an alert is not read, as it isn't compiled here.
///
/// # Errors
/// `001832`, or `090203` for one in the body of a function.
pub fn check_binary_literals(sql: &str) -> SfResult<()> {
    // Most statements have none, and need not be read.
    if !sql
        .as_bytes()
        .windows(2)
        .any(|w| w.eq_ignore_ascii_case(b"x'"))
    {
        return Ok(());
    }
    // A text that can't be read fails where it is parsed.
    let Some(tokens) = tokens(sql) else {
        return Ok(());
    };
    let words: Vec<String> = tokens
        .iter()
        .filter_map(|t| match &t.token {
            Token::Word(word) if word.quote_style.is_none() => {
                Some(word.value.to_ascii_uppercase())
            }
            _ => None,
        })
        .take(12)
        .collect();
    let made = match words.first().map(String::as_str) {
        Some("CREATE" | "ALTER") => words
            .iter()
            .skip(1)
            .take(5)
            .find(|w| matches!(&***w, "TASK" | "PIPE" | "ALERT" | "PROCEDURE" | "FUNCTION")),
        _ => None,
    };
    match made.map(String::as_str) {
        Some("TASK" | "PIPE" | "ALERT") => Ok(()),
        Some(kind @ ("PROCEDURE" | "FUNCTION")) => {
            check(sql, &tokens)?;
            let Some(body) = sql_body(&tokens) else {
                return Ok(());
            };
            let inside = match self::tokens(body) {
                Some(tokens) => check(body, &tokens),
                None => Ok(()),
            };
            inside.map_err(|error| match kind {
                "FUNCTION" => SfError::new(
                    "090203",
                    "42601",
                    format!("Compilation of SQL UDF failed: {}", error.message),
                ),
                _ => error,
            })
        }
        _ => check(sql, &tokens),
    }
}

fn tokens(sql: &str) -> Option<Vec<TokenWithSpan>> {
    Tokenizer::new(&SnowflakeDialect {}, sql)
        .tokenize_with_location()
        .ok()
}

fn check(sql: &str, tokens: &[TokenWithSpan]) -> SfResult<()> {
    let bad = tokens.iter().find_map(|t| match &t.token {
        Token::HexStringLiteral(digits)
            if digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Some((t.span.start, digits))
        }
        _ => None,
    });
    let Some((at, digits)) = bad else {
        return Ok(());
    };
    // The `x` as it is written.
    let x = char_at(sql, at).unwrap_or('X');
    Err(SfError::new(
        "001832",
        "42601",
        format!(
            "SQL compilation error: Invalid binary literal {x}'{digits}'; should contain pairs of hexadecimal digits."
        ),
    ))
}

/// The character at a line and a column, both counted from 1.
fn char_at(sql: &str, at: Location) -> Option<char> {
    let line = usize::try_from(at.line).ok()?.checked_sub(1)?;
    let column = usize::try_from(at.column).ok()?.checked_sub(1)?;
    sql.split('\n').nth(line)?.chars().nth(column)
}

/// The text of the body of a routine in SQL, which stands after `AS`.
fn sql_body(tokens: &[TokenWithSpan]) -> Option<&str> {
    let mut code = tokens.iter().map(|t| &t.token).filter(|t| {
        !matches!(
            t,
            Token::Whitespace(
                Whitespace::Space
                    | Whitespace::Tab
                    | Whitespace::Newline
                    | Whitespace::SingleLineComment { .. }
                    | Whitespace::MultiLineComment(_)
            )
        )
    });
    let word = |t: &Token, word: &str| matches!(t, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word));
    let mut before: Option<&Token> = None;
    while let Some(token) = code.next() {
        if before.is_some_and(|b| word(b, "LANGUAGE")) && !word(token, "SQL") {
            // `language string` is a parameter.
            if ["JAVASCRIPT", "PYTHON", "JAVA", "SCALA"]
                .iter()
                .any(|l| word(token, l))
            {
                return None;
            }
        }
        if before.is_some_and(|b| word(b, "AS")) {
            match token {
                Token::SingleQuotedString(body) => return Some(body),
                Token::DollarQuotedString(body) => return Some(&body.value),
                _ => {}
            }
        }
        before = Some(token);
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn an_odd_number_of_digits_or_another_character_is_refused() {
        for (sql, literal) in [
            ("select X'ABC'", "X'ABC'"),
            ("select 1,\n  length(x'A') where false", "x'A'"),
            ("select X'XY'", "X'XY'"),
            ("select 'é' || X'AB C'", "X'AB C'"),
            ("insert into t values (X'ABC')", "X'ABC'"),
            ("create view v as select X'ABC' x", "X'ABC'"),
            ("create table t (b binary default X'ABC')", "X'ABC'"),
            ("begin return x'abc'; end", "x'abc'"),
            (
                "create procedure p() returns binary language sql as 'begin return X''ABC''; end'",
                "X'ABC'",
            ),
            (
                "create procedure p() returns binary as $$ begin return X'ABC'; end $$",
                "X'ABC'",
            ),
        ] {
            let error = check_binary_literals(sql).unwrap_err();
            assert_eq!(error.code, "001832", "{sql}");
            assert_eq!(
                error.message,
                format!(
                    "SQL compilation error: Invalid binary literal {literal}; should contain pairs of hexadecimal digits."
                ),
                "{sql}"
            );
        }
        let error =
            check_binary_literals("create function f() returns binary as 'X''ABC'''").unwrap_err();
        assert_eq!(error.code, "090203");
        assert_eq!(
            error.message,
            "Compilation of SQL UDF failed: SQL compilation error: Invalid binary literal X'ABC'; should contain pairs of hexadecimal digits."
        );
    }

    #[test]
    fn others_are_taken() {
        for sql in [
            "select X'', x'0aFF'",
            "select 'x''ABC' -- x'A'",
            "select \"x'A\" from t",
            "create task k as select X'ABC'",
            "create or replace pipe p as copy into t from (select x'a' from @s)",
            "alter task k modify as select X'ABC'",
            "create function f() returns string language javascript as $$ return x'a'; $$",
        ] {
            assert!(check_binary_literals(sql).is_ok(), "{sql}");
        }
    }
}
