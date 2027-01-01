//! `x LIKE ANY (p, …)`, `x ILIKE ANY (p, …)` and `x LIKE ALL (p, …)` (#617),
//! written as a `LIKE` for each pattern, joined by `OR` or `AND`.
//!
//! Recorded on Snowflake on 2026-12-26: a `NULL` written among other patterns
//! is left out, so `'abc' LIKE ANY ('x', NULL)` is `FALSE`, while a `NULL` that
//! is computed counts as in any condition. `NOT` before `LIKE ANY`, `ILIKE ALL`
//! and `LIKE SOME` are syntax errors there.

use std::ops::ControlFlow;

use crate::walk::{VisitMut, visit_expressions, visit_expressions_mut};
use snowmock_core::{SfError, SfResult};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, Value,
};

use crate::merge::is_volatile;
use crate::query::has_new_values;

/// Writes each `LIKE ANY` and `LIKE ALL` of `tree` as its conditions.
///
/// # Errors
/// - `001003` for the forms that Snowflake doesn't parse.
/// - `SNOWMOCK-0001` for patterns from a subquery, and for a value that can't
///   be written more than once.
pub(crate) fn expand(tree: &mut impl VisitMut) -> SfResult<()> {
    let mut failure = None;
    let _ = visit_expressions_mut(tree, |expr| match rewrite(expr) {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => {
            failure = Some(e);
            ControlFlow::Break(())
        }
    });
    failure.map_or(Ok(()), Err)
}

fn syntax_error(word: &str) -> SfError {
    SfError::new(
        "001003",
        "42000",
        format!("SQL compilation error:\nsyntax error unexpected '{word}'."),
    )
}

/// Whether `pattern` is a call of `name`, which the parser makes of `LIKE ALL
/// (…)` and `LIKE SOME (…)`.
fn calls(pattern: &Expr, name: &str) -> bool {
    matches!(pattern, Expr::Function(f)
        if matches!(f.name.0.as_slice(), [ObjectNamePart::Identifier(id)]
            if id.quote_style.is_none() && id.value.eq_ignore_ascii_case(name)))
}

/// The patterns of `LIKE ALL`, as text, if `pattern` is what the parser makes of
/// one.
pub(crate) fn of_all(pattern: &Expr) -> Option<String> {
    if !calls(pattern, "all") {
        return None;
    }
    let shown: Vec<String> = patterns(pattern)
        .ok()?
        .iter()
        .map(ToString::to_string)
        .collect();
    // An empty list is a syntax error.
    (!shown.is_empty()).then(|| shown.join(", "))
}

/// The patterns in the parentheses after `ANY` or `ALL`.
fn patterns(pattern: &Expr) -> SfResult<Vec<Expr>> {
    let subquery = || SfError::not_supported("LIKE ANY and LIKE ALL over a subquery");
    Ok(match pattern {
        Expr::Tuple(patterns) => patterns.clone(),
        Expr::Nested(inner) => vec![(**inner).clone()],
        Expr::Function(f) => match &f.args {
            FunctionArguments::List(list)
                if list.duplicate_treatment.is_none() && list.clauses.is_empty() =>
            {
                list.args
                    .iter()
                    .map(|arg| match arg {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(e.clone()),
                        _ => Err(syntax_error("ALL")),
                    })
                    .collect::<SfResult<_>>()?
            }
            FunctionArguments::Subquery(_) => return Err(subquery()),
            _ => return Err(syntax_error("ALL")),
        },
        Expr::Subquery(_) => return Err(subquery()),
        _ => return Err(syntax_error("ANY")),
    })
}

fn is_written_null(mut expr: &Expr) -> bool {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    matches!(expr, Expr::Value(v) if matches!(v.value, Value::Null))
}

/// Joins `conditions`, of which there is one at least, as a balanced tree: the
/// statement is printed and parsed again, and a long chain would nest too deep.
fn join(mut conditions: Vec<Expr>, op: &BinaryOperator) -> Expr {
    if conditions.len() == 1 {
        return conditions.remove(0);
    }
    let right = conditions.split_off(conditions.len() / 2);
    let [left, right] = [conditions, right].map(|half| Box::new(join(half, op)));
    Expr::Nested(Box::new(Expr::BinaryOp {
        left,
        op: op.clone(),
        right,
    }))
}

/// Whether `value` can be written once for each pattern: it has the same value
/// each time, and no `?`, which takes its position from where it is written.
fn repeatable(value: &Expr) -> bool {
    let unnumbered = visit_expressions(value, |e| match e {
        Expr::Value(v) if matches!(&v.value, Value::Placeholder(p) if p == "?") => {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    });
    !unnumbered.is_break() && !is_volatile(value) && !has_new_values(value)
}

/// Whether `value` has a `LIKE`, as an inner `LIKE ANY` is one by now.
fn has_like(value: &Expr) -> bool {
    visit_expressions(value, |e| match e {
        Expr::Like { .. } | Expr::ILike { .. } => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

fn rewrite(expr: &mut Expr) -> SfResult<()> {
    let insensitive = matches!(expr, Expr::ILike { .. });
    let (Expr::Like {
        negated,
        any,
        pattern,
        ..
    }
    | Expr::ILike {
        negated,
        any,
        pattern,
        ..
    }) = expr
    else {
        return Ok(());
    };
    if calls(pattern, "some") {
        return Err(syntax_error("SOME"));
    }
    let all = calls(pattern, "all");
    if !*any && !all {
        return Ok(());
    }
    if *negated {
        return Err(syntax_error(if all { "ALL" } else { "ANY" }));
    }
    if all && insensitive {
        return Err(syntax_error("ALL"));
    }
    let mut list = patterns(pattern)?;
    if list.is_empty() {
        return Err(syntax_error(")"));
    }
    if list.iter().all(is_written_null) {
        // One `LIKE NULL` is left, so the value is still checked.
        list.truncate(1);
    } else {
        list.retain(|p| !is_written_null(p));
    }
    // One condition of each, with the `ESCAPE` of the whole.
    let mut single = expr.clone();
    let (Expr::Like {
        any,
        expr: value,
        pattern,
        escape_char,
        ..
    }
    | Expr::ILike {
        any,
        expr: value,
        pattern,
        escape_char,
        ..
    }) = &mut single
    else {
        return Ok(());
    };
    *any = false;
    **pattern = Expr::value(Value::Null);
    if list.len() > 1 && has_like(value) {
        // Each would be written out once for each pattern of the other.
        return Err(SfError::not_supported(
            "LIKE ANY and LIKE ALL over a value that has a LIKE",
        ));
    }
    let escape = escape_char.as_deref();
    if list.len() > 1 && !(repeatable(value) && escape.is_none_or(repeatable)) {
        return Err(SfError::not_supported(
            "LIKE ANY and LIKE ALL after a `?` or a value that changes each time it is computed",
        ));
    }
    let conditions = list
        .into_iter()
        .map(|next| {
            let mut condition = single.clone();
            if let Expr::Like { pattern, .. } | Expr::ILike { pattern, .. } = &mut condition {
                **pattern = next;
            }
            condition
        })
        .collect();
    let op = if all {
        BinaryOperator::And
    } else {
        BinaryOperator::Or
    };
    *expr = match join(conditions, &op) {
        joined @ Expr::Nested(_) => joined,
        one => Expr::Nested(Box::new(one)),
    };
    Ok(())
}
