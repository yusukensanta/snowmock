//! A string that the engine would read as a date or time by itself, written as a
//! cast to the type it stands beside. The session's input formats
//! ([`crate::as_text`]) and time zone ([`crate::ltz`]) then count for it as
//! they do for any cast (recorded, #579):
//!
//! - a string of a tuple in `(a, b) IN ((…), …)`;
//! - the default of `LAG` and `LEAD`.

use crate::typing::TypeOf as _;
use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{Expr, LogicalPlan};

use snowmock_core::SfError;

use crate::ltz::{input_schema, map_named};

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

/// Refuses a string as the default of a number that the value's type would
/// round or cut. Snowflake widens the column for it (recorded, #862), which
/// takes the string's digits while the statement is planned.
fn checked_number(default: &Expr, value: &Expr, schema: &DFSchema) -> Result<()> {
    let (precision, scale) = match value.type_of(schema)? {
        DataType::Decimal128(precision, scale) => (precision, scale),
        ty if ty.is_integer() => (19, 0),
        _ => return Ok(()),
    };
    if !default.type_of(schema)?.is_string() {
        return Ok(());
    }
    let fits = match default {
        Expr::Literal(ScalarValue::Utf8(Some(text)), _) => {
            let digits = text.trim().trim_start_matches(['+', '-']);
            let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
            let plain = whole
                .chars()
                .chain(fraction.chars())
                .all(|c| c.is_ascii_digit());
            // Another text fails where it is read, or has an exponent.
            let whole = whole.trim_start_matches('0').len();
            let room = i64::from(precision) - i64::from(scale);
            !plain && digits.parse::<f64>().is_err()
                || plain
                    && i64::try_from(whole).is_ok_and(|n| n <= room)
                    && i64::try_from(fraction.len()).is_ok_and(|n| n <= i64::from(scale))
        }
        Expr::Literal(value, _) => value.is_null(),
        _ => false,
    };
    if fits {
        return Ok(());
    }
    let error = SfError::not_supported("this string as the default of a number in LAG or LEAD");
    Err(DataFusionError::External(Box::new(error)))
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
                checked_number(default, value, schema)?;
                changed = typed(default, value, schema)?;
            }
        }
        _ => {}
    }
    Ok(Transformed::new_transformed(expr, changed))
}

/// `plan` with those strings cast. It comes before [`crate::shift`], which
/// plans a default that is no literal.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        map_named(node, |e| e.transform_up(|e| expr(e, &schema)))
    })
    .map(|t| t.data)
}
