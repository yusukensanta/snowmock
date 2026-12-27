//! A string that the engine would read as a date or time by itself, written as a
//! cast to the type it stands beside. The session's input formats
//! ([`crate::as_text`]) and time zone ([`crate::ltz`]) then count for it as
//! they do for any cast (recorded, #579):
//!
//! - a string of a tuple in `(a, b) IN ((…), …)`;
//! - the default of `LAG` and `LEAD`.
//!
//! Any other mix of the value and the default of `LAG` and `LEAD` is converted
//! as in a conditional ([`crate::mixed_texts`]).

use crate::typing::TypeOf as _;
use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{Expr, LogicalPlan};
use std::sync::Arc;

use crate::ltz::{input_schema, map_named};
use crate::{mixed_texts, widths};

/// Casts `text` to the type of `beside`, if it is a string and that a date or
/// time. Whether it did.
fn typed(text: &mut Expr, beside: &Expr, schema: &DFSchema) -> Result<bool> {
    let to = beside.type_of(schema)?;
    let temporal = matches!(
        to,
        DataType::Date32 | DataType::Time64(_) | DataType::Timestamp(..)
    );
    if !temporal || !text.type_of(schema)?.is_string() {
        return Ok(false);
    }
    *text = Expr::Cast(Cast::new(Box::new(std::mem::take(text)), to));
    Ok(true)
}

/// Reads the value of `LAG` or `LEAD` and its default as one type, as a
/// conditional of the two is (recorded 2026-12-27, #942). Whether that changed
/// either.
fn shifted(value: &mut Expr, default: &mut Expr, schema: &DFSchema) -> Result<bool> {
    let before = (value.clone(), default.clone());
    let text = [
        value.type_of(schema)?.is_string(),
        default.type_of(schema)?.is_string(),
    ];
    let tag = Arc::new(widths::tag_function());
    mixed_texts::convert(&mut [&mut *value, &mut *default], schema, &tag)?;
    if (&*value, &*default) == (&before.0, &before.1) {
        return Ok(false);
    }
    // A string beside a number has the type of the result, which the number
    // takes too: the window's column has the type of the value.
    let (from, number) = match text {
        [true, false] => (&*value, default),
        [false, true] => (&*default, value),
        _ => return Ok(true),
    };
    let to = from.type_of(schema)?;
    let of_number = number.type_of(schema)?;
    if to.is_numeric() && of_number.is_numeric() && to != of_number {
        *number = Expr::Cast(Cast::new(Box::new(std::mem::take(number)), to));
    }
    Ok(true)
}

/// The values of a tuple.
fn tuple(expr: &mut Expr) -> Option<&mut Vec<Expr>> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == "struct" => Some(&mut f.args),
        _ => None,
    }
}

fn expr(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let mut changed = false;
    match &mut expr {
        Expr::InList(list) => {
            if let Some(values) = tuple(&mut list.expr) {
                for (place, value) in values.iter().enumerate() {
                    // Another row's value of another type decides the type that
                    // the engine compares in, which the string keeps.
                    let kind = value.type_of(schema)?;
                    let mut mixed = false;
                    for item in &mut list.list {
                        if let Some(other) = tuple(item).and_then(|t| t.get(place)) {
                            let other = other.type_of(schema)?;
                            mixed |= !other.is_string() && !other.is_null() && other != kind;
                        }
                    }
                    if mixed {
                        continue;
                    }
                    for item in &mut list.list {
                        if let Some(text) = tuple(item).and_then(|t| t.get_mut(place)) {
                            changed |= typed(text, value, schema)?;
                        }
                    }
                }
            }
        }
        Expr::WindowFunction(w) if matches!(w.fun.name(), "lag" | "lead") => {
            if let [value, _, default, ..] = w.params.args.as_mut_slice() {
                changed = typed(default, value, schema)? || shifted(value, default, schema)?;
            }
        }
        _ => {}
    }
    Ok(Transformed::new_transformed(expr, changed))
}

/// `plan` with those strings cast. It comes before [`crate::shift`], which
/// plans a default that is no literal.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    // A value of `LAG` read as another type changes the schemas above it.
    let mut changed = false;
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let node = map_named(node, |e| e.transform_up(|e| expr(e, &schema)))?;
        changed |= node.transformed;
        if changed {
            node.map_data(LogicalPlan::recompute_schema)
        } else {
            Ok(node)
        }
    })
    .map(|t| t.data)
}
