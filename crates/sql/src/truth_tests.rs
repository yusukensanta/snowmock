//! `IS [NOT] TRUE`, `FALSE` and `UNKNOWN`, which the parser reads and Snowflake
//! doesn't have (recorded 2027-01-01, #1716).
//!
//! Only a statement that is sent is refused. A view that was made with one by an
//! earlier version is still read.

use std::ops::ControlFlow;

use snowmock_core::SfResult;
use sqlparser::ast::Expr;

use crate::dml_errors::Tokens;
use crate::walk::{Visit, visit_expressions};

/// Fails `statement`, which is `sql`, with `001003` if it tests for a truth value.
pub(crate) fn check(statement: &impl Visit, sql: &str) -> SfResult<()> {
    let found = visit_expressions(statement, |expr| match expr {
        Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    });
    if found.is_continue() {
        return Ok(());
    }
    // The error is at the `IS`.
    let tokens = Tokens::of(sql);
    let value = |at| {
        ["TRUE", "FALSE", "UNKNOWN"]
            .iter()
            .any(|word| tokens.is(at, word))
    };
    let at = (0..tokens.end()).find(|&at| {
        tokens.is(at, "IS") && (value(at + 1) || tokens.is(at + 1, "NOT") && value(at + 2))
    });
    Err(tokens.unexpected(&[at.unwrap_or(0)]))
}
