//! A string that the engine would read as a date or time by itself, written as a
//! cast to the type it stands beside. The session's input formats
//! ([`crate::as_text`]) and time zone ([`crate::ltz`]) then count for it as
//! they do for any cast (recorded, #579):
//!
//! - a string of a tuple in `(a, b) IN ((…), …)`;
//! - the default of `LAG` and `LEAD`.
//!
//! Any other mix of the value and the default of `LAG` and `LEAD` is converted
//! as in a conditional ([`crate::mixed_texts`]), to the type that
//! [`crate::shift`] declared while the query was planned. A number with a text
//! default keeps the value's type, which the text has to fit.

use crate::instants::is_ntz_or_ltz;
use crate::typing::{IsBytes as _, TypeOf as _};
use arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, ScalarValue};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{
    BinaryExpr, Expr, ExprSchemable, LogicalPlan, Operator, ScalarUDF, lit,
};
use std::sync::Arc;

use snowmock_core::SfError;

use crate::comparisons::is_comparison;
use crate::format_funcs::scale_of;
use crate::ltz::{input_schema, map_named};
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::{boolean_numbers, mixed_bytes, mixed_texts, widths};

/// Makes the default of a `TIMESTAMP_TZ` in `LAG` or `LEAD` one too, if it is a
/// text, date or timestamp (recorded 2026-12-27, #918). Whether it did. The other
/// way round the column would change its type after the query was planned.
fn zoned(value: &Expr, default: &mut Expr, schema: &DFSchema, cast: &ScalarUDF) -> Result<bool> {
    let (_, value) = value.to_field(schema)?;
    let ty = default.type_of(schema)?;
    let takes = ty.is_string() || ty == DataType::Date32 || is_ntz_or_ltz(&ty);
    if !is_timestamp_tz(value.data_type()) || !takes {
        return Ok(false);
    }
    // The scale of the value, or of a finer default.
    let (_, field) = default.to_field(schema)?;
    let of_default = is_ntz_or_ltz(&ty).then(|| scale_of(&field));
    let scale = scale_of(&value).max(of_default.unwrap_or(0));
    let args = vec![std::mem::take(default), lit(i64::from(scale)), lit(false)];
    *default = cast.call(args);
    Ok(true)
}

/// Reads the value of `LAG` of `beside`, if it is a string and that a date or
/// time. Whether it did.
fn typed(text: &mut Expr, beside: &Expr, schema: &DFSchema) -> Result<bool> {
    let to = beside.type_of(schema)?;
    let temporal = matches!(to, DataType::Date32 | DataType::Time64(_)) || is_ntz_or_ltz(&to);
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

/// Reads the value of `LAG` or `LEAD` and its default as one type, as a
/// conditional of the two is (recorded 2026-12-27, #942). Whether that changed
/// either.
fn shifted(
    value: &mut Expr,
    default: &mut Expr,
    schema: &DFSchema,
    time_zone: &str,
) -> Result<bool> {
    // The type of a text default depends on what it says, which the planner
    // didn't know.
    if value.type_of(schema)?.is_numeric() && default.type_of(schema)?.is_string() {
        return Ok(false);
    }
    let before = (value.clone(), default.clone());
    let tag = Arc::new(widths::tag_function());
    mixed_texts::convert(&mut [&mut *value, &mut *default], schema, &tag, time_zone)?;
    if (&*value, &*default) == (&before.0, &before.1) {
        return Ok(false);
    }
    // A number beside a text that is read as one takes its type.
    let to = value.type_of(schema)?;
    let from = default.type_of(schema)?;
    if matches!(to, DataType::Decimal128(..)) && from.is_numeric() && to != from {
        *default = Expr::Cast(Cast::new(Box::new(std::mem::take(default)), to));
    }
    Ok(true)
}

/// Whether `expr`, a `BOOLEAN`, is what a condition is made of, or one with such a part:
/// Snowflake takes no such default beside a value of another type, where it takes a
/// column, a literal or a cast (recorded 2026-12-31, #1596). What isn't recorded is taken.
fn is_predicate(expr: &Expr) -> bool {
    match expr {
        Expr::BinaryExpr(binary) => match binary.op {
            Operator::And | Operator::Or => {
                is_predicate(&binary.left) || is_predicate(&binary.right)
            }
            op => is_comparison(op) && !is_read_number(binary),
        },
        Expr::Not(inner) => is_predicate(inner),
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::InList(_)
        | Expr::Between(_)
        | Expr::Like(_) => true,
        // `regexp_like` is what `RLIKE` is planned as.
        Expr::ScalarFunction(f) => matches!(
            f.func.name(),
            "contains"
                | "equal_null"
                | "startswith"
                | "starts_with"
                | "endswith"
                | "ends_with"
                | "regexp_like"
        ),
        _ => false,
    }
}

/// Whether `binary` is how a number under `NOT`, `AND` or `OR` is read
/// ([`boolean_numbers::read`]), and no comparison of the statement's: a `NUMBER` is compared
/// with a zero of its own type, where a written `0` is still an integer here.
fn is_read_number(binary: &BinaryExpr) -> bool {
    binary.op == Operator::NotEq
        && matches!(
            binary.right.as_ref(),
            Expr::Literal(ScalarValue::Decimal128(Some(0), ..), _)
        )
}

/// Reads the value of `LAG` or `LEAD` beside a `BOOLEAN` default of another type: a
/// number becomes one, and a predicate is no default of a number or a text (`001038`).
/// Whether it changed the value.
fn beside_a_boolean(value: &mut Expr, default: &Expr, schema: &DFSchema) -> Result<bool> {
    let ty = value.type_of(schema)?;
    if default.type_of(schema)? != DataType::Boolean || !(ty.is_numeric() || ty.is_string()) {
        return Ok(false);
    }
    if is_predicate(default) {
        return Err(mixed_bytes::unlike(value, default, schema)?);
    }
    if !ty.is_numeric() {
        return Ok(false);
    }
    boolean_numbers::read(value, &ty);
    Ok(true)
}

/// The values of a tuple.
fn tuple(expr: &mut Expr) -> Option<&mut Vec<Expr>> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == "struct" => Some(&mut f.args),
        _ => None,
    }
}

fn expr(
    mut expr: Expr,
    schema: &DFSchema,
    cast: &ScalarUDF,
    time_zone: &str,
) -> Result<Transformed<Expr>> {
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
                if is_ntz_or_ltz(&value.type_of(schema)?) {
                    let ty = default.type_of(schema)?;
                    let time = matches!(ty, DataType::Time64(_) | DataType::Boolean);
                    if time || ty.is_numeric() || ty.is_bytes() {
                        return Err(mixed_bytes::unlike(value, default, schema)?);
                    }
                }
                changed = beside_a_boolean(value, default, schema)?
                    || zoned(value, default, schema, cast)?
                    || typed(default, value, schema)?
                    || shifted(value, default, schema, time_zone)?;
            }
        }
        _ => {}
    }
    Ok(Transformed::new_transformed(expr, changed))
}

/// `plan` with those strings cast. It comes before [`crate::shift`], which
/// plans a default that is no literal.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    let cast = timestamp_tz::function(time_zone);
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        map_named(node, |e| {
            e.transform_up(|e| expr(e, &schema, &cast, time_zone))
        })
    })
    .map(|t| t.data)
}
