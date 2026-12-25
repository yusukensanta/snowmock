//! `AND` and `OR` inside other expressions, such as the condition of a `CASE`.
//!
//! In `IFF(x > 0 AND LN(x) > 0, 1, 0)` Snowflake reads the logarithm only where `x > 0`
//! is true (recorded, #384). The engine evaluates both sides on every row unless few rows
//! are left, so [`guarded`] puts [`InOrder`] in place of its `AND`s and `OR`s where a
//! side after the first can fail. The conditions of filters and joins are
//! [`crate::guard`]'s: Snowflake moves those about, but evaluates these as written.
//!
//! In `SELECT x > 0 AND LN(x) > 0`, outside a condition, Snowflake doesn't protect the
//! logarithm. Its `NOT (x <= 0 OR LN(x) <= 0)` does run. Here both run.

use std::sync::Arc;

use arrow::datatypes::Schema;
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{BinaryExpr, CaseExpr, Literal};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};

use crate::guard::{Class, classify, joined, own_class, sides_of};
use crate::iff;
use crate::in_order::InOrder;
use crate::lazy::Lazy;

/// `expr` with each side of an `AND` or `OR` that can fail evaluated only on the rows
/// that the sides before it leave undecided. `None` if there is none.
pub(crate) fn guarded(
    expr: &Arc<dyn PhysicalExpr>,
    schema: &Schema,
) -> Result<Option<Arc<dyn PhysicalExpr>>> {
    let part = guard(expr, schema, false)?;
    Ok(part.changed.then_some(part.expr))
}

/// An expression after [`guard`].
struct Part {
    expr: Arc<dyn PhysicalExpr>,
    class: Class,
    changed: bool,
}

/// [`guarded`]. If `only_true`, it counts only whether `expr` is true, so NULL is as good
/// as false.
fn guard(expr: &Arc<dyn PhysicalExpr>, schema: &Schema, only_true: bool) -> Result<Part> {
    if let Some(binary) = expr.downcast_ref::<BinaryExpr>()
        && matches!(binary.op(), Operator::And | Operator::Or)
    {
        return guard_chain(expr, *binary.op(), schema, only_true);
    }
    // `a IS NOT DISTINCT FROM true` is true where `a` is.
    if only_true && let Some(condition) = is_true(expr) {
        let mut part = guard(condition, schema, true)?;
        part.changed = true;
        return Ok(part);
    }
    let call = expr.downcast_ref::<ScalarFunctionExpr>();
    // Its arguments are only the columns that it reads, and it is guarded inside.
    if call.is_some_and(|call| Lazy::of(call).is_some()) {
        return Ok(Part {
            expr: Arc::clone(expr),
            class: classify(expr, schema).0,
            changed: false,
        });
    }
    let mut class = own_class(expr, schema).0;
    let mut changed = false;
    let mut children = Vec::new();
    for (at, child) in expr.children().into_iter().enumerate() {
        let child = guard(child, schema, is_condition(expr, at, only_true))?;
        class = class.max(child.class);
        changed |= child.changed;
        children.push(child.expr);
    }
    let expr = Arc::clone(expr);
    Ok(Part {
        expr: if changed {
            expr.with_new_children(children)?
        } else {
            expr
        },
        class,
        changed,
    })
}

/// Whether it counts only if the child `at` this place of `expr` is true.
fn is_condition(expr: &Arc<dyn PhysicalExpr>, at: usize, only_true: bool) -> bool {
    if let Some(case) = expr.downcast_ref::<CaseExpr>() {
        // The children are pairs of a condition and a value, then the `ELSE`.
        return case.expr().is_none()
            && at.is_multiple_of(2)
            && at < 2 * case.when_then_expr().len();
    }
    if let Some(call) = expr.downcast_ref::<ScalarFunctionExpr>() {
        return only_true && call.name() == iff::CONDITION;
    }
    at == 0 && is_true(expr).is_some()
}

/// The condition that `expr` asks whether it is true, as [`crate::lazy`] writes that.
fn is_true(expr: &Arc<dyn PhysicalExpr>) -> Option<&Arc<dyn PhysicalExpr>> {
    let binary = expr.downcast_ref::<BinaryExpr>()?;
    let literal = binary.right().downcast_ref::<Literal>()?;
    (*binary.op() == Operator::IsNotDistinctFrom && *literal.value() == ScalarValue::from(true))
        .then_some(binary.left())
}

/// [`guard`] for the sides that `op` joins in `expr`.
fn guard_chain(
    expr: &Arc<dyn PhysicalExpr>,
    op: Operator,
    schema: &Schema,
    only_true: bool,
) -> Result<Part> {
    let mut class = Class::Plain;
    let mut changed = false;
    // Each step is one side that can fail with those behind it that can't.
    let mut steps: Vec<Vec<Arc<dyn PhysicalExpr>>> = Vec::new();
    for side in sides_of(expr, op) {
        let side = guard(&side, schema, only_true)?;
        class = class.max(side.class);
        changed |= side.changed;
        match steps.last_mut() {
            Some(step) if !side.class.can_fail() => step.push(side.expr),
            _ => steps.push(vec![side.expr]),
        }
    }
    if steps.len() < 2 && !changed {
        return Ok(Part {
            expr: Arc::clone(expr),
            class,
            changed,
        });
    }
    let mut steps: Vec<_> = steps.into_iter().filter_map(|s| joined(s, op)).collect();
    let expr: Arc<dyn PhysicalExpr> = match steps.pop() {
        Some(step) if steps.is_empty() => step,
        last => {
            steps.extend(last);
            Arc::new(if only_true {
                InOrder::new(op, steps)
            } else {
                InOrder::with_nulls(op, steps)
            })
        }
    };
    Ok(Part {
        expr,
        class,
        changed: true,
    })
}
