//! `ALTER SESSION SET` and `ALTER SESSION UNSET` (recorded on Snowflake,
//! #255).
//!
//! A value is one literal, word or session variable, not an expression. The
//! list of `SET` may or may not have commas; `UNSET`'s must.

use snowmock_catalog::parameters::{Literal, LiteralKind};
use snowmock_core::{Ident, SfError, SfResult};
use sqlparser::tokenizer::{Location, Span, Token};

use crate::{Compiled, select};

/// What one `ALTER SESSION` changes. Names are as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionChange {
    /// `SET name = value [[,] name = value ...]`
    Set(Vec<(String, SessionValue)>),
    /// `UNSET name [, name ...]`
    Unset(Vec<String>),
}

/// The value `SET` gives a parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionValue {
    /// A literal or a word.
    Literal(Literal),
    /// `NULL` or `DEFAULT`: the parameter is unset.
    Default,
    /// `$name`, by the variable's canonical name.
    Variable(String),
}

/// The statement's tokens after `ALTER SESSION`, without whitespace.
struct Tokens<'a> {
    sql: &'a str,
    rest: Vec<(&'a Token, Span)>,
    pos: usize,
    /// Where the statement ends.
    end: Location,
}

/// Compiles what follows `ALTER SESSION`, given every remaining token,
/// whitespace included, and where the statement ends.
pub(crate) fn compile(
    sql: &str,
    tokens: &[Token],
    spans: &[Span],
    end: Location,
) -> SfResult<Compiled> {
    let mut t = Tokens {
        sql,
        rest: tokens
            .iter()
            .zip(spans)
            .filter(|(t, _)| !matches!(t, Token::Whitespace(_)))
            .map(|(t, s)| (t, *s))
            .collect(),
        pos: 0,
        end,
    };
    let change = if t.keyword("SET") {
        set(&mut t)?
    } else if t.keyword("UNSET") {
        unset(&mut t)?
    } else {
        return Err(t.unexpected());
    };
    Ok(Compiled::AlterSession(change))
}

fn set(t: &mut Tokens<'_>) -> SfResult<SessionChange> {
    let mut out = Vec::new();
    loop {
        let name = t.name()?;
        if !matches!(t.peek(), Some(Token::Eq | Token::DoubleEq)) {
            return Err(t.unexpected());
        }
        t.pos += 1;
        out.push((name, value(t)?));
        let comma = t.peek() == Some(&Token::Comma);
        if comma {
            t.pos += 1;
        } else if t.peek().is_none() {
            return Ok(SessionChange::Set(out));
        }
    }
}

fn unset(t: &mut Tokens<'_>) -> SfResult<SessionChange> {
    let mut out = vec![t.name()?];
    loop {
        match t.peek() {
            None => return Ok(SessionChange::Unset(out)),
            Some(Token::Comma) => {
                t.pos += 1;
                out.push(t.name()?);
            }
            // Snowflake reads a second name without a comma and then fails
            // at what follows it.
            Some(Token::Word(_)) => {
                t.pos += 1;
                return Err(t.unexpected());
            }
            Some(_) => return Err(t.unexpected()),
        }
    }
}

fn value(t: &mut Tokens<'_>) -> SfResult<SessionValue> {
    let literal = |kind, value: String, written: String| {
        SessionValue::Literal(Literal {
            kind,
            value,
            written,
        })
    };
    let Some(token) = t.peek() else {
        return Err(t.unexpected());
    };
    let written = token.to_string();
    let out = match token {
        Token::SingleQuotedString(s) => literal(LiteralKind::Text, s.clone(), written),
        Token::DollarQuotedString(s) => literal(LiteralKind::Text, s.value.clone(), written),
        Token::Number(..) => literal(LiteralKind::Number, written.clone(), written),
        Token::Minus => {
            t.pos += 1;
            let Some(Token::Number(n, _)) = t.peek() else {
                return Err(t.unexpected());
            };
            let n = format!("-{n}");
            literal(LiteralKind::Number, n.clone(), n)
        }
        // A bind placeholder is not bound here: it is the text `?`.
        Token::Placeholder(p) if p == "?" => literal(LiteralKind::Text, p.clone(), written),
        Token::Placeholder(p) => match select::variable_name(p) {
            Some(name) => SessionValue::Variable(name),
            None => return Err(t.unexpected()),
        },
        Token::Word(w) => return word(t, w.quote_style, &w.value),
        _ => return Err(t.unexpected()),
    };
    t.pos += 1;
    Ok(out)
}

/// A value that starts with a word: `TRUE`, `NULL`, a name such as `UTC`, or
/// a dotted name. An unquoted name is upper-cased; a quoted or dotted one is
/// kept as written.
fn word(t: &mut Tokens<'_>, quote: Option<char>, value: &str) -> SfResult<SessionValue> {
    let upper = value.to_ascii_uppercase();
    if quote.is_none() && matches!(upper.as_str(), "ON" | "SELECT") {
        return Err(t.unexpected());
    }
    let first = t.pos;
    t.pos += 1;
    while t.peek() == Some(&Token::Period) {
        t.pos += 1;
        if !matches!(t.peek(), Some(Token::Word(_))) {
            return Err(t.unexpected());
        }
        t.pos += 1;
    }
    let written = t.text(first);
    let literal = |kind, value: String| {
        SessionValue::Literal(Literal {
            kind,
            value,
            written: written.clone(),
        })
    };
    if t.pos - first > 1 {
        return Ok(literal(LiteralKind::Text, written.clone()));
    }
    if quote.is_some() {
        return Ok(literal(LiteralKind::Text, value.to_string()));
    }
    Ok(match upper.as_str() {
        "NULL" | "DEFAULT" => SessionValue::Default,
        "TRUE" | "FALSE" => literal(LiteralKind::Boolean, upper.to_ascii_lowercase()),
        _ => literal(
            LiteralKind::Text,
            Ident::normalize(value).as_str().to_string(),
        ),
    })
}

impl<'a> Tokens<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.rest.get(self.pos).map(|(t, _)| *t)
    }

    fn keyword(&mut self, keyword: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(keyword));
        if found {
            self.pos += 1;
        }
        found
    }

    /// A parameter name, as written.
    fn name(&mut self) -> SfResult<String> {
        match self.peek() {
            Some(token @ Token::Word(_)) => {
                self.pos += 1;
                Ok(token.to_string())
            }
            _ => Err(self.unexpected()),
        }
    }

    /// The statement text from token `first` to the one before `pos`.
    fn text(&self, first: usize) -> String {
        let (Some((_, start)), Some((_, end))) =
            (self.rest.get(first), self.rest.get(self.pos - 1))
        else {
            return String::new();
        };
        let mut at = (1u64, 1u64);
        let mut out = String::new();
        for c in self.sql.chars() {
            if at >= (end.end.line, end.end.column) {
                break;
            }
            if at >= (start.start.line, start.start.column) {
                out.push(c);
            }
            at = if c == '\n' {
                (at.0 + 1, 1)
            } else {
                (at.0, at.1 + 1)
            };
        }
        out
    }

    /// Snowflake's syntax error at the next token.
    fn unexpected(&self) -> SfError {
        let (at, found) = match self.rest.get(self.pos) {
            Some((token, span)) => (span.start, token.to_string()),
            None => (self.end, "<EOF>".to_string()),
        };
        SfError::new(
            "001003",
            "42000",
            format!(
                "SQL compilation error:\nsyntax error line {} at position {} unexpected '{found}'.",
                at.line,
                at.column.saturating_sub(1)
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(sql: &str) -> SessionChange {
        match crate::compile(sql) {
            Ok(Compiled::AlterSession(change)) => change,
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn set_reads_names_and_values_as_written() {
        let text = |value: &str, written: &str| {
            SessionValue::Literal(Literal {
                kind: LiteralKind::Text,
                value: value.into(),
                written: written.into(),
            })
        };
        assert_eq!(
            change("alter session set A = utc \"b\" = $v, c = null -- end"),
            SessionChange::Set(vec![
                ("A".into(), text("UTC", "utc")),
                ("\"b\"".into(), SessionValue::Variable("V".into())),
                ("c".into(), SessionValue::Default),
            ])
        );
        assert_eq!(
            change("alter /* c */ session\nunset a, B;"),
            SessionChange::Unset(vec!["a".into(), "B".into()])
        );
    }

    #[test]
    fn session_policy_is_still_an_object_type() {
        assert!(matches!(
            crate::compile("alter session policy p set comment = 'x'"),
            Ok(Compiled::AlterObject { .. })
        ));
    }

    #[test]
    fn an_error_on_a_later_line_names_it() {
        let Err(e) = crate::compile("alter session set\n  a = +1") else {
            panic!("accepted");
        };
        assert!(
            e.message.ends_with("line 2 at position 6 unexpected '+'."),
            "{}",
            e.message
        );
    }
}
