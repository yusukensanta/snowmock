//! `SET` and `UNSET` of session variables.
//!
//! The value of each assignment is compiled as the item of a constant
//! `SELECT` when it can be (literals, context functions, binds, earlier
//! variables). Anything else (arithmetic, functions, a subquery) becomes a
//! query the service runs and takes its one row from.

use snowmock_core::{Ident, SfError, SfResult};
use sqlparser::ast::Statement;
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

use crate::{Compiled, ConstExpr, SqlQuery, select};

/// Compiles `SET` or `UNSET` (`verb`), given every token of the statement
/// after the verb, whitespace included.
pub(crate) fn compile(verb: &str, tokens: &[Token]) -> SfResult<Compiled> {
    let tokens: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    if verb == "SET" {
        set(&tokens)
    } else {
        unset(&tokens)
    }
}

fn syntax(detail: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error: {detail}"),
    )
}

/// A variable name: unquoted names are upper-cased, quoted ones kept.
fn name(token: &Token) -> SfResult<String> {
    match token {
        Token::Word(w) if w.quote_style == Some('"') => Ok(w.value.clone()),
        Token::Word(w) if w.quote_style.is_none() => {
            Ok(Ident::normalize(&w.value).as_str().to_string())
        }
        other => Err(syntax(&format!("unexpected '{other}'"))),
    }
}

/// The names of `a` or `(a, b)`, and the tokens after them.
fn names<'a, 'b>(tokens: &'a [&'b Token]) -> SfResult<(Vec<String>, &'a [&'b Token])> {
    match tokens {
        [] => Err(syntax("unexpected '<EOF>'")),
        [Token::LParen, rest @ ..] => {
            let mut out = Vec::new();
            let mut rest = rest;
            loop {
                let [first, tail @ ..] = rest else {
                    return Err(syntax("unexpected '<EOF>'"));
                };
                out.push(name(first)?);
                match tail {
                    [Token::Comma, tail @ ..] => rest = tail,
                    [Token::RParen, tail @ ..] => return Ok((out, tail)),
                    [other, ..] => return Err(syntax(&format!("unexpected '{other}'"))),
                    [] => return Err(syntax("unexpected '<EOF>'")),
                }
            }
        }
        [first, rest @ ..] => Ok((vec![name(first)?], rest)),
    }
}

fn unset(tokens: &[&Token]) -> SfResult<Compiled> {
    let (names, rest) = names(tokens)?;
    match rest {
        [] => Ok(Compiled::UnsetVariables(names)),
        [other, ..] => Err(syntax(&format!("unexpected '{other}'"))),
    }
}

fn set(tokens: &[&Token]) -> SfResult<Compiled> {
    let (names, rest) = names(tokens)?;
    let [Token::Eq, value @ ..] = rest else {
        return Err(match rest {
            [] => syntax("unexpected '<EOF>'"),
            [other, ..] => syntax(&format!("unexpected '{other}'")),
        });
    };
    if value.is_empty() {
        return Err(syntax("unexpected '<EOF>'"));
    }
    // `SET (a, b) = (1, 2)`: the values sit inside one pair of parentheses.
    let multiple = tokens.first() == Some(&&Token::LParen);
    let value = match value {
        [Token::LParen, inner @ .., Token::RParen] if multiple && wraps(value) => inner,
        _ => value,
    };
    if !multiple && has_top_level_comma(value) {
        return Err(syntax("unexpected ','"));
    }
    if let Some(error) = (0..value.len()).find_map(|i| unsupported_literal(&value[i..])) {
        return Err(error);
    }
    let text = value
        .iter()
        .map(|t| token_text(t))
        .collect::<Vec<_>>()
        .join(" ");
    // `SET (a, b) = (SELECT 1, 2)` is the query itself; any other value is
    // an item list (`SELECT <value>`, so `SET a = (SELECT 1)` is a scalar
    // subquery).
    let is_query = multiple
        && matches!(value, [Token::Word(w), ..]
            if w.quote_style.is_none()
                && matches!(w.value.to_ascii_uppercase().as_str(), "SELECT" | "WITH"));
    match values(&text, is_query)? {
        Values::Constants(exprs) => {
            if exprs.len() != names.len() {
                return Err(count_mismatch(names.len(), exprs.len()));
            }
            Ok(Compiled::SetVariables(
                names.into_iter().zip(exprs).collect(),
            ))
        }
        Values::Query(query) => Ok(Compiled::SetVariablesFromQuery { names, query }),
    }
}

/// Snowflake's error when the left-hand side names a different number of
/// variables than the right-hand side gives values (recorded in #114).
#[must_use]
pub fn count_mismatch(names: usize, values: usize) -> SfError {
    SfError::new(
        "002123",
        "42601",
        format!(
            "SQL compilation error: Number of variables on left-hand side of assignment ({names}) is not equal to the number of values on right-hand side ({values})."
        ),
    )
}

/// `N'..'` and `E'..'` are not literals Snowflake accepts here (recorded in
/// #233). The tokenizer reads the prefix as a name, so look for a bare `N`
/// or `E` before a string.
fn unsupported_literal(tokens: &[&Token]) -> Option<SfError> {
    let shown = match tokens {
        [Token::NationalStringLiteral(s), ..] => format!("N '{s}'"),
        [Token::EscapedStringLiteral(s), ..] => format!("E '{s}'"),
        [Token::Word(w), Token::SingleQuotedString(s), ..]
            if w.quote_style.is_none()
                && matches!(w.value.to_ascii_uppercase().as_str(), "N" | "E") =>
        {
            format!("{} '{s}'", w.value.to_ascii_uppercase())
        }
        _ => return None,
    };
    Some(SfError::new(
        "002121",
        "42601",
        format!("SQL compilation error:\nUnsupported data type literal '{shown}'."),
    ))
}

fn has_top_level_comma(tokens: &[&Token]) -> bool {
    let mut depth = 0usize;
    for t in tokens {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// Whether the opening parenthesis of `tokens` closes at its last token.
fn wraps(tokens: &[&Token]) -> bool {
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1 == tokens.len();
                }
            }
            _ => {}
        }
    }
    false
}

/// A token as SQL text. The tokenizer unescapes string literals, so they are
/// quoted again; every other token prints as it was written.
fn token_text(token: &Token) -> String {
    match token {
        Token::SingleQuotedString(s) => {
            format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
        }
        other => other.to_string(),
    }
}

/// What the right-hand side of a `SET` is.
enum Values {
    /// Constant expressions, one per item.
    Constants(Vec<ConstExpr>),
    /// A query to run for its one row.
    Query(SqlQuery),
}

/// The values of `text`: a comma-separated list of items, or, for
/// `is_query`, a query.
fn values(text: &str, is_query: bool) -> SfResult<Values> {
    let sql = if is_query {
        text.to_string()
    } else {
        format!("SELECT {text}")
    };
    let mut statements = Parser::parse_sql(&SnowflakeDialect {}, &sql).map_err(|e| {
        SfError::new(
            "001003",
            "42000",
            format!("SQL compilation error:\nsyntax error: {e}"),
        )
    })?;
    let (1, Some(Statement::Query(query))) = (statements.len(), statements.pop()) else {
        return Err(syntax("expected a list of values"));
    };
    match select::compile_query(&query, &sql) {
        Ok(Compiled::ConstSelect(items)) => Ok(Values::Constants(
            items.into_iter().map(|i| i.expr).collect(),
        )),
        Ok(_) => Err(SfError::not_supported("SET from a query")),
        Err(e) if e.code == "SNOWMOCK-0001" => Ok(Values::Query(SqlQuery::new(*query, &sql))),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use snowmock_core::Value;

    fn set_of(sql: &str) -> Vec<(String, ConstExpr)> {
        match crate::compile(sql) {
            Ok(Compiled::SetVariables(v)) => v,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn one(n: i128) -> ConstExpr {
        ConstExpr::Literal(Value::Number {
            unscaled: n,
            scale: 0,
        })
    }

    #[test]
    fn set_single_and_multiple() {
        assert_eq!(set_of("set a = 1"), [("A".to_string(), one(1))]);
        assert_eq!(
            set_of("SET (a, \"b c\") = (1, 'x');"),
            [
                ("A".to_string(), one(1)),
                (
                    "b c".to_string(),
                    ConstExpr::Literal(Value::Text("x".into()))
                )
            ]
        );
        assert_eq!(set_of("set (a) = (1)"), [("A".to_string(), one(1))]);
        assert_eq!(set_of("set a = (1)"), [("A".to_string(), one(1))]);
    }

    /// Recorded on Snowflake (#114).
    #[test]
    fn set_count_mismatch_is_002123() {
        let e = crate::compile("set (a, b) = (1)").unwrap_err();
        assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("002123", "42601"));
        assert!(e.message.contains("left-hand side of assignment (2)"));
        assert!(e.message.contains("right-hand side (1)"));
    }

    #[test]
    fn set_comma_assignments_are_a_syntax_error() {
        assert_eq!(
            crate::compile("set a = 1, b = 2").unwrap_err().code,
            "001003"
        );
    }

    #[test]
    fn set_from_an_expression_or_a_query_runs_the_engine() {
        for (sql, count) in [
            ("set a = (select 1)", 1),
            ("set a = 1 + 2", 1),
            ("set a = current_date()", 1),
            ("set a = $b + 1", 1),
            ("set (a, b) = (select 1, 2 + 1)", 2),
            (
                "set (a, b) = (with t as (select 1 as x) select x, x from t)",
                2,
            ),
            ("set (a, b) = (1 + 1, to_binary('abc', 'utf-8'))", 2),
        ] {
            match crate::compile(sql) {
                Ok(Compiled::SetVariablesFromQuery { names, .. }) => {
                    assert_eq!(names.len(), count, "{sql}");
                }
                other => panic!("{sql}: {other:?}"),
            }
        }
    }

    /// Recorded on Snowflake (#233): neither literal is accepted.
    #[test]
    fn set_rejects_national_and_escaped_strings() {
        for sql in [
            "set a = N'abc'",
            "set a = E'a\\nb'",
            "set (a, b) = (1, N'x')",
        ] {
            let e = crate::compile(sql).unwrap_err();
            assert_eq!(
                (e.code.as_str(), e.sqlstate.as_str()),
                ("002121", "42601"),
                "{sql}"
            );
            assert!(e.message.contains("Unsupported data type literal"), "{sql}");
        }
    }

    #[test]
    fn set_may_read_a_variable_and_a_bind() {
        let v = set_of("set b = $a");
        assert!(matches!(v[0].1, ConstExpr::Variable { .. }));
        let v = set_of("set b = ?");
        assert!(matches!(v[0].1, ConstExpr::Bind { position: 1, .. }));
        let v = set_of("set (b, c) = (?, ?)");
        assert!(matches!(v[1].1, ConstExpr::Bind { position: 2, .. }));
    }

    #[test]
    fn show_and_select_forms_of_variables() {
        assert!(matches!(
            crate::compile("show variables like 'a%'"),
            Ok(Compiled::ShowVariables(f)) if f.like.as_deref() == Some("a%")
        ));
        assert_eq!(
            crate::compile("show variables in session")
                .unwrap_err()
                .code,
            "001003"
        );
        assert!(matches!(
            crate::compile("show schema variables"),
            Ok(Compiled::ShowObjects { ty, .. }) if ty.name == "VARIABLE"
        ));
        let Ok(Compiled::ConstSelect(items)) =
            crate::compile("select $a, $b_1 as x, getvariable('a'), getvariable('A')")
        else {
            panic!("not a constant select");
        };
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["$A", "X", "GETVARIABLE('A')", "GETVARIABLE('A')"]);
        assert!(matches!(&items[0].expr, ConstExpr::Variable { name, at }
            if name == "A" && at.position == 7));
        assert!(matches!(&items[1].expr, ConstExpr::Variable { name, .. } if name == "B_1"));
        assert_eq!(items[2].expr, ConstExpr::GetVariable("a".into()));
        assert_eq!(items[3].expr, ConstExpr::GetVariable("A".into()));
        // `$1` is a column of the FROM clause, not a variable.
        assert!(!matches!(
            crate::compile("select $1"),
            Ok(Compiled::ConstSelect(_))
        ));
    }

    fn text(s: &str) -> ConstExpr {
        ConstExpr::Literal(Value::Text(s.into()))
    }

    /// String literals survive the trip through the tokenizer.
    #[test]
    fn string_literals_keep_quotes_commas_comments_and_backslashes() {
        assert_eq!(set_of("set a = 'it''s'")[0].1, text("it's"));
        assert_eq!(set_of("set a = 'a\\\\b'")[0].1, text("a\\b"));
        let v = set_of("set (a, b, c) = ('x'', 2 --', 'p)(,;', 3)");
        assert_eq!(v[0].1, text("x', 2 --"));
        assert_eq!(v[1].1, text("p)(,;"));
        assert_eq!(v[2].1, one(3));
        let e = crate::compile("set (a, b) = ('x'', 2 --')").unwrap_err();
        assert_eq!(e.code, "002123");
    }

    #[test]
    fn unset_one_or_many() {
        let names = |sql: &str| match crate::compile(sql) {
            Ok(Compiled::UnsetVariables(v)) => v,
            other => panic!("{sql}: {other:?}"),
        };
        assert_eq!(names("unset a"), ["A"]);
        assert_eq!(names("UNSET (a, \"b\");"), ["A", "b"]);
        assert_eq!(crate::compile("unset").unwrap_err().code, "001003");
        assert_eq!(crate::compile("unset a b").unwrap_err().code, "001003");
    }
}
