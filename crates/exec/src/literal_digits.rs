//! An integer literal in `GREATEST` and `LEAST` counts by its digits.
//!
//! Snowflake types `GREATEST(1, 2)` as `NUMBER(1,0)` (recorded 2026-12-30,
//! #291), where the engine's 64-bit integer counts as 38 digits. [`counted`]
//! makes such a literal a `NUMBER` of its digits. Only a literal: the type of
//! anything else can still grow after this, and a cast would cut its values.
//!
//! What takes only the engine's integers gets them back ([`uncounted`]): the
//! offset of `LAG` and `LEAD`, the position of `NTH_VALUE`, `LIMIT`, `OFFSET`
//! ([`plain`]) and what folds a constant while it plans. So what ran there
//! still runs (Snowflake refuses a `GREATEST` in some of them, #1487).

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Cast, WindowFunction};
use datafusion::logical_expr::{Expr, ExprSchemable as _, Limit, LogicalPlan, Window, cast};

use crate::arith::{MAX_PRECISION, Operand, operand};

/// The integer literal that `expr` is, maybe negated, and its digits.
fn digits(expr: &Expr) -> Option<u8> {
    let literal = match expr {
        Expr::Negative(inner) => inner.as_ref(),
        other => other,
    };
    let integer = matches!(literal, Expr::Literal(v, _) if v.data_type().is_integer());
    match operand(expr, &DFSchema::empty()) {
        Some(Operand::Number((precision, 0))) if integer => Some(precision),
        _ => None,
    }
}

/// The integer literals in `args` as the `NUMBER` of their digits.
///
/// Not beside an integer of the engine's own (`1::INT`, a length) alone: it says
/// nothing of its digits, and a literal of one digit beside it would make the
/// engine take `NUMBER(20,0)` for the two, which is neither Snowflake's type nor
/// the one they had. With a decimal among them, that integer has 38 digits.
pub(crate) fn counted(args: &mut [Expr], schema: &DFSchema) -> Result<()> {
    let mut integers = Vec::new();
    let mut decimals = false;
    for (at, arg) in args.iter().enumerate() {
        let ty = arg.get_type(schema)?;
        decimals |= matches!(ty, DataType::Decimal128(..));
        if digits(arg).is_none() && ty.is_integer() {
            integers.push(at);
        }
    }
    if !decimals && !integers.is_empty() {
        return Ok(());
    }
    // Beside a decimal the engine would count them as 20 digits or fewer, where
    // `5::INT` has 38 (recorded 2026-12-31, #1550).
    for at in integers {
        args[at] = cast(
            std::mem::take(&mut args[at]),
            DataType::Decimal128(MAX_PRECISION, 0),
        );
    }
    for arg in args {
        if let Some(precision) = digits(arg) {
            *arg = cast(std::mem::take(arg), DataType::Decimal128(precision, 0));
        }
    }
    Ok(())
}

/// Whether `args`, numbers and `NULL`s, aren't all the engine's integers with one
/// among them whose digits aren't known: a cast to 38 digits would say no more than the integer does, and an
/// `UNPIVOT` takes no such column beside an integer.
pub(crate) fn has_known_digits(args: &[Expr], schema: &DFSchema) -> Result<bool> {
    let mut unknown = false;
    for arg in args {
        if digits(arg).is_none() {
            match arg.get_type(schema)? {
                DataType::Null => {}
                ty if ty.is_integer() => unknown = true,
                _ => return Ok(true),
            }
        }
    }
    Ok(!unknown)
}

/// The integer literal under `arg`, if it is a cast that [`counted`] makes, or
/// `NULLIF`, which casts to the digits of the longer of two.
fn literal(arg: &Expr) -> Option<&Expr> {
    let Expr::Cast(Cast { expr, field }) = arg else {
        return None;
    };
    match (field.data_type(), digits(expr)) {
        (DataType::Decimal128(p, 0), Some(of_literal)) if *p >= of_literal => Some(expr),
        _ => None,
    }
}

/// `expr` with the literals of its `GREATEST`s, `LEAST`s and `NULLIF`s as they were.
pub(crate) fn uncounted(expr: &mut Expr) -> Result<()> {
    let taken = std::mem::take(expr);
    *expr = taken
        .transform_up(|mut e| {
            let mut changed = false;
            if let Expr::ScalarFunction(f) = &mut e
                && matches!(f.func.name(), "greatest" | "least" | "nullif")
            {
                for arg in &mut f.args {
                    if let Some(plain) = literal(arg).cloned() {
                        *arg = plain;
                        changed = true;
                    }
                }
            }
            Ok(if changed {
                Transformed::yes(e)
            } else {
                Transformed::no(e)
            })
        })?
        .data;
    Ok(())
}

/// The argument of the window function `expr` that has to be an integer.
fn integer_argument(expr: &mut Expr) -> Option<&mut Expr> {
    match expr {
        Expr::Alias(alias) => integer_argument(&mut alias.expr),
        Expr::WindowFunction(call) => {
            let WindowFunction { fun, params } = call.as_mut();
            matches!(fun.name(), "lag" | "lead" | "nth_value")
                .then(|| params.args.get_mut(1))
                .flatten()
        }
        _ => None,
    }
}

/// `plan` with the integers of [`counted`] back where only one is taken.
pub(crate) fn plain(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        Ok(match node {
            LogicalPlan::Window(mut window) => {
                for expr in &mut window.window_expr {
                    if let Some(argument) = integer_argument(expr) {
                        uncounted(argument)?;
                    }
                }
                let window = Window::try_new(window.window_expr, window.input)?;
                Transformed::yes(LogicalPlan::Window(window))
            }
            LogicalPlan::Limit(Limit { skip, fetch, input }) => {
                let as_written = |limit: Option<Box<Expr>>| -> Result<_> {
                    let mut limit = limit;
                    if let Some(expr) = &mut limit {
                        uncounted(expr)?;
                    }
                    Ok(limit)
                };
                Transformed::yes(LogicalPlan::Limit(Limit {
                    skip: as_written(skip)?,
                    fetch: as_written(fetch)?,
                    input,
                }))
            }
            other => Transformed::no(other),
        })
    })
    .map(|t| t.data)
}
