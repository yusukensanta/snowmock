//! `EXPLAIN [ USING { TABULAR | JSON | TEXT } ] <statement>`.

use snowmock_core::{SfError, SfResult};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::{Compiled, ExplainFormat};

/// `None` for any other statement.
pub(crate) fn compile(sql: &str) -> Option<SfResult<Compiled>> {
    let tokens = Tokenizer::new(&SnowflakeDialect {}, sql)
        .tokenize_with_location()
        .ok()?;
    let mut words = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)));
    let word = |t: Option<&sqlparser::tokenizer::TokenWithSpan>| match t.map(|t| &t.token) {
        Some(Token::Word(w)) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    };
    if word(words.next()).as_deref() != Some("EXPLAIN") {
        return None;
    }
    let mut format = ExplainFormat::Tabular;
    let mut next = words.next();
    if word(next).as_deref() == Some("USING") {
        let named = words.next();
        format = match word(named).as_deref() {
            Some("TABULAR") => ExplainFormat::Tabular,
            Some("JSON") => ExplainFormat::Json,
            Some("TEXT") => ExplainFormat::Text,
            other => {
                return Some(Err(SfError::new(
                    "001003",
                    "42000",
                    format!(
                        "SQL compilation error:\nInvalid explain plan format '{}'",
                        other.unwrap_or_default()
                    ),
                )));
            }
        };
        next = words.next();
    }
    let at = next?.span.start;
    let rest = sql.get(crate::generic::offset(sql, at)..)?;
    if word(next).as_deref() == Some("EXPLAIN") {
        return Some(Err(SfError::new(
            "001003",
            "42000",
            "SQL compilation error:\nsyntax error unexpected 'EXPLAIN'.",
        )));
    }
    Some(crate::compile(rest).map(|statement| Compiled::Explain {
        format,
        statement: Box::new(statement),
    }))
}
