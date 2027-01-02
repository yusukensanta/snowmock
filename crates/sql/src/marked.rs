//! A statement's text for the engine's second try at planning it.
//!
//! The engine doesn't ask its planners about `NOT`, `TRIM`, `POSITION` and
//! `IS DISTINCT FROM`, so it fails when one of them has a `VARIANT` operand.
//! [`mark_arguments`] writes them in a form that it does ask about.

use std::ops::ControlFlow;

use crate::walk::VisitMut;
use sqlparser::ast::{
    BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, UnaryOperator,
    Value, VisitorMut,
};

use crate::{limits, print};

struct Mark<'a> {
    text: &'a str,
    boolean: &'a str,
    kept: &'a str,
}

/// `value` in a call of `function`.
fn mark(value: &mut Expr, function: &str) {
    let Ok(mut call) = limits::parse_expr(&format!("{function}(NULL)")) else {
        return;
    };
    if let Expr::Function(Function {
        args: FunctionArguments::List(list),
        ..
    }) = &mut call
        && let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))) = list.args.first_mut()
    {
        std::mem::swap(arg, value);
        *value = call;
    }
}

impl VisitorMut for Mark<'_> {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let nested = |e: &mut Box<Expr>| {
            let null = Box::new(Expr::value(Value::Null));
            Box::new(Expr::Nested(std::mem::replace(e, null)))
        };
        match expr {
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: inner,
            } => mark(inner, self.boolean),
            Expr::Trim { expr: inner, .. } => mark(inner, self.text),
            Expr::Position { expr: inner, r#in } => {
                mark(inner, self.text);
                mark(r#in, self.text);
            }
            // `IS DISTINCT FROM` is written with this operator already. What is left
            // is `DECODE`'s, whose search is marked to be compared as it is.
            Expr::IsNotDistinctFrom(left, right) => {
                mark(right, self.kept);
                *expr = Expr::Nested(Box::new(Expr::BinaryOp {
                    left: nested(left),
                    op: BinaryOperator::Spaceship,
                    right: nested(right),
                }));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// `sql`, which this crate wrote for the engine, with the operand of `NOT` in a
/// call of `boolean`, those of `TRIM` and `POSITION` in calls of `text`, and
/// `IS NOT DISTINCT FROM` as the operator `<=>` with its right side in a call of `kept`. `None` if it can't be read.
#[must_use]
pub fn mark_arguments(sql: &str, [text, boolean, kept]: [&str; 3]) -> Option<String> {
    let mut statements = limits::parse(sql).ok()?;
    let mut statement = statements.pop().filter(|_| statements.is_empty())?;
    let _ = VisitMut::visit(
        &mut statement,
        &mut Mark {
            text,
            boolean,
            kept,
        },
    );
    Some(print::sql_text(statement))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn marks_operands_and_keeps_every_constant() {
        let marked = |sql| mark_arguments(sql, ["t", "b", "k"]).unwrap();
        assert_eq!(
            marked(r"SELECT NOT v, 'a\\b''c' FROM x"),
            r"SELECT NOT b(v), 'a\\b''c' FROM x"
        );
        assert_eq!(
            marked("SELECT TRIM(v), v IS NOT DISTINCT FROM 1"),
            "SELECT TRIM(t(v)), ((v) <=> (k(1)))"
        );
        assert_eq!(mark_arguments("SELECT (", ["t", "b", "k"]), None);
    }
}
