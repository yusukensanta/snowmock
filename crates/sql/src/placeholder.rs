//! Bind placeholder positions: the single place that numbers them.
//!
//! Snowflake numbers binds by position, starting at 1. Each `?` takes the next
//! position in the order the placeholders appear in the statement text, and
//! `:n` names position `n` directly (`:1`, `:2`, ...; `:0` is not a position).
//! Constant SELECT statements, table queries and the bind count a describe
//! request reports must all agree, so they all number through [`Positions`].

use std::ops::ControlFlow;

use crate::walk::visit_expressions;
use snowmock_core::SfError;
use sqlparser::ast::{Expr, Statement, Value as AstValue};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

/// A bind placeholder as written, and where it is in the statement text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    /// As written: `?` or `:n`.
    pub text: String,
    /// 1-based line.
    pub line: u64,
    /// 0-based column, as Snowflake counts it in error messages.
    pub position: u64,
}

impl Placeholder {
    pub(crate) fn new(text: &str, at: Location) -> Self {
        Self {
            text: text.to_string(),
            line: at.line,
            position: at.column.saturating_sub(1),
        }
    }

    /// Snowflake's error when this placeholder has no bind (`002049`). It
    /// points at the first such placeholder (recorded in #118).
    #[must_use]
    pub fn missing_bind(&self) -> SfError {
        SfError::new(
            "002049",
            "42601",
            format!(
                "SQL compilation error: error line {} at position {}\nBind variable {} not set.",
                self.line, self.position, self.text
            ),
        )
    }
}

impl Placeholder {
    /// Snowflake's error when `$name` names no session variable (`002211`,
    /// recorded in #114).
    #[must_use]
    pub fn missing_variable(&self, name: &str) -> SfError {
        SfError::new(
            "002211",
            "02000",
            format!(
                "SQL compilation error: error line {} at position {}\nSession variable '${}' does not exist",
                self.line, self.position, name
            ),
        )
    }
}

/// Whether `sql` can have a placeholder: if not, parsing it to count them,
/// which takes many times the memory of its text, is for nothing (#1227). The
/// tokens tell a mark in a string or a comment from one of the statement.
pub(crate) fn may_hold(sql: &str) -> bool {
    if !sql.contains(['?', ':']) {
        return false;
    }
    let Ok(tokens) = Tokenizer::new(&SnowflakeDialect {}, sql).tokenize() else {
        return true;
    };
    let mut tokens = tokens.iter().filter(|t| !matches!(t, Token::Whitespace(_)));
    let mut colon = false;
    tokens.any(|token| {
        let numbered = colon && matches!(token, Token::Number(..));
        colon = matches!(token, Token::Colon);
        numbered || matches!(token, Token::Placeholder(_))
    })
}

/// Assigns positions to placeholders in the order they are met.
#[derive(Debug)]
pub(crate) struct Positions {
    next: usize,
}

impl Positions {
    pub(crate) fn new() -> Self {
        Self { next: 1 }
    }

    /// The position `placeholder` (`?` or `:n`) stands for; `None` if it is not one.
    pub(crate) fn position(&mut self, placeholder: &str) -> Option<usize> {
        if placeholder == "?" {
            let p = self.next;
            self.next += 1;
            return Some(p);
        }
        placeholder
            .strip_prefix(':')?
            .parse()
            .ok()
            .filter(|n| *n > 0)
    }
}

/// The number of bind positions `statement` uses: its highest position, so
/// `:2` alone counts 2 (a driver must send binds 1 and 2).
pub(crate) fn count(statement: &Statement) -> usize {
    let mut positions = Positions::new();
    let mut highest = 0;
    let _ = visit_expressions(statement, |e| {
        if let Expr::Value(v) = e
            && let AstValue::Placeholder(p) = &v.value
            && let Some(n) = positions.position(p)
        {
            highest = highest.max(n);
        }
        ControlFlow::<()>::Continue(())
    });
    highest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_marks_count_up_and_colons_name_positions() {
        let mut p = Positions::new();
        assert_eq!(p.position("?"), Some(1));
        assert_eq!(p.position(":5"), Some(5));
        assert_eq!(p.position("?"), Some(2), "`:n` does not move `?` on");
        assert_eq!(p.position(":0"), None);
        assert_eq!(p.position(":x"), None);
        assert_eq!(p.position("$1"), None);
    }
}
