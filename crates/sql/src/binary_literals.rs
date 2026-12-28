//! `X'…'` holds pairs of hexadecimal digits (#1231). Snowflake checks each one
//! when it compiles a statement, whether or not it is ever computed (recorded
//! 2026-12-28).

use snowmock_core::{SfError, SfResult};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Whitespace};

use crate::generic::MODIFIERS;

/// Fails for a binary literal of `sql` that isn't pairs of digits, also one in
/// the body of a procedure or a function in SQL. The text of a task, a pipe or
/// an alert is not read, as it isn't compiled here.
///
/// # Errors
/// `001832`, or `090203` for one in the body of a function.
pub fn check_binary_literals(sql: &str) -> SfResult<()> {
    // Most statements have none, and need not be read. In a body it can be
    // written `x\'…` or `x''…`.
    let bytes = sql.as_bytes();
    let starts = |at: usize| {
        bytes[at].eq_ignore_ascii_case(&b'x')
            && matches!(bytes.get(at + 1), Some(b'\'' | b'\\'))
            && (at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_'))
    };
    if !(0..bytes.len()).any(starts) {
        return Ok(());
    }
    // A text that can't be read fails where it is parsed.
    let Some(tokens) = tokens(sql) else {
        return Ok(());
    };
    let words: Vec<String> = tokens.iter().filter_map(|t| word(&t.token)).collect();
    // `WITH p AS PROCEDURE … CALL p()` has a body too.
    let anonymous = words.first().is_some_and(|w| w == "WITH")
        && words.windows(2).any(|w| w == ["AS", "PROCEDURE"]);
    let kind = if anonymous {
        Some("PROCEDURE")
    } else {
        made(&words)
    };
    match kind {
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

/// The word of a token that has no quotes, in upper case.
fn word(token: &Token) -> Option<String> {
    match token {
        Token::Word(word) if word.quote_style.is_none() => Some(word.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// The kind of the object that the statement of `words` makes or changes: the
/// word behind `CREATE` or `ALTER` and what may stand before the kind.
fn made(words: &[String]) -> Option<&str> {
    let mut words = words.iter().map(String::as_str);
    if !matches!(words.next(), Some("CREATE" | "ALTER")) {
        return None;
    }
    words.find(|w| !(matches!(*w, "OR" | "REPLACE" | "ALTER") || MODIFIERS.contains(w)))
}

fn tokens(sql: &str) -> Option<Vec<TokenWithSpan>> {
    Tokenizer::new(&SnowflakeDialect {}, sql)
        .tokenize_with_location()
        .ok()
}

fn check(sql: &str, tokens: &[TokenWithSpan]) -> SfResult<()> {
    // The words from the last `CREATE` or `ALTER` of a statement on: a body
    // has several statements, and a task, a pipe or an alert that one of them
    // makes is taken as at the top.
    let mut words: Vec<String> = Vec::new();
    let mut kept = false;
    let bad = tokens.iter().find_map(|t| match &t.token {
        Token::SemiColon => {
            words.clear();
            kept = false;
            None
        }
        Token::HexStringLiteral(digits)
            if !kept
                && (digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit())) =>
        {
            Some((t.span.start, digits))
        }
        token => {
            if let Some(now) = word(token) {
                let begins = words.is_empty() && (now == "CREATE" || now == "ALTER");
                if begins || !words.is_empty() && words.len() < 8 {
                    words.push(now);
                    kept |= matches!(made(&words), Some("TASK" | "PIPE" | "ALERT"));
                }
            }
            None
        }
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
    let code = tokens.iter().map(|t| &t.token).filter(|t| {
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
    for token in code {
        if before.is_some_and(|b| word(b, "LANGUAGE")) {
            // Also written as a string. `language string` is a parameter.
            let named = |name: &str| match token {
                Token::SingleQuotedString(written) => written.eq_ignore_ascii_case(name),
                _ => word(token, name),
            };
            if ["JAVASCRIPT", "PYTHON", "JAVA", "SCALA"]
                .into_iter()
                .any(named)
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
            (
                "create table d.public.alert (b binary default x'ABC')",
                "x'ABC'",
            ),
            (
                "create table if not exists task (b binary default x'ABC')",
                "x'ABC'",
            ),
            ("create or replace view pipe as select x'ABC' b", "x'ABC'"),
            (
                "create procedure p() returns binary as 'begin return x\\'ABC\\'; end'",
                "x'ABC'",
            ),
            (
                "with p as procedure () returns binary language sql as $$ begin return x'ABC'; end $$ call p()",
                "x'ABC'",
            ),
            (
                "create procedure p() returns int as 'begin create task k as select 1; return X''ABC''; end'",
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
            "create procedure p() returns int as 'begin create task k as select X''ABC''; return 1; end'",
            "create or replace pipe p as copy into t from (select x'a' from @s)",
            "alter task k modify as select X'ABC'",
            "create function f() returns string language javascript as $$ return x'a'; $$",
            "create function f() returns string language 'javascript' as $$ return x'a'; $$",
        ] {
            assert!(check_binary_literals(sql).is_ok(), "{sql}");
        }
    }
}
