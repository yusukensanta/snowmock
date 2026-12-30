//! Bounds on a column for a condition on its conversion between `TIMESTAMP_LTZ`
//! and a type without a zone (#302). Partition pruning reads no function, so
//! `l::date = D` pruned nothing.
//!
//! Each such comparison is given to the pruner as one of the column itself,
//! which every row that passes also passes: `l::date = D` as `l` from the first
//! to the last instant that can be on that day in the session zone. The bound
//! is widened by the smallest and largest offset that the zone has near the
//! constant, so it holds where the clock skips or repeats a time, a day
//! included. A bound that is too wide only reads a partition more; the
//! condition itself is still evaluated on every row read.

use arrow::datatypes::{DataType, Schema};
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Between, InList};
use datafusion::logical_expr::utils::disjunction;
use datafusion::logical_expr::{Expr, Operator, binary_expr, lit};

use crate::date_trunc::local;
use crate::instants::{self, Stamp};
use crate::{ltz, stamp_cast};

const SECOND: i128 = 1_000_000_000;
const DAY: i128 = 86_400 * SECOND;
/// The offsets are those of each quarter of an hour this far around a time: no
/// offset is a day from UTC, and a change moves the clock by at most a day.
const AROUND: i128 = 3 * DAY;
const STEP: usize = 900 * SECOND as usize;
const LONGEST_LIST: usize = 20;
/// The conversions of one scan that get bounds: each asks the zone some
/// hundreds of offsets, and generated filters can have thousands.
const MOST: usize = 100;

/// `filters` with each comparison of a zone conversion of a column of `schema`
/// replaced by bounds of the column. Only sides of `AND`s and `OR`s are: what
/// is put there is true wherever the filter is, not equal to it.
pub(crate) fn bounded(filters: &[Expr], schema: &Schema) -> Result<Vec<Expr>> {
    let mut left = MOST;
    let bounded = filters.iter().map(|filter| {
        // The engine's walk, which a long chain of conditions doesn't overflow.
        let walked = filter.clone().transform_down(|e| {
            Ok(match e {
                Expr::BinaryExpr(ref b) if matches!(b.op, Operator::And | Operator::Or) => {
                    Transformed::no(e)
                }
                e => Transformed::new(bound(e, schema, &mut left), true, TreeNodeRecursion::Jump),
            })
        });
        walked.map(|t| t.data)
    });
    bounded.collect()
}

/// [`bounded`] for a condition that is no `AND` or `OR`.
fn bound(filter: Expr, schema: &Schema, left: &mut usize) -> Expr {
    let conversions = match &filter {
        Expr::BinaryExpr(b) => [&b.left, &b.right]
            .iter()
            .filter(|side| ltz::zone_cast(side).is_some())
            .count(),
        Expr::Between(b) => usize::from(ltz::zone_cast(&b.expr).is_some()) * 2,
        Expr::InList(i) if ltz::zone_cast(&i.expr).is_some() => i.list.len(),
        _ => 0,
    };
    let Some(rest) = left.checked_sub(conversions) else {
        return filter;
    };
    *left = rest;
    match filter {
        Expr::BinaryExpr(b) => {
            let swapped = b.op.swap();
            compared(&b.left, b.op, &b.right, schema)
                .or_else(|| compared(&b.right, swapped?, &b.left, schema))
                .unwrap_or(Expr::BinaryExpr(b))
        }
        Expr::Between(Between {
            ref expr,
            negated: false,
            ref low,
            ref high,
        }) => {
            let low = compared(expr, Operator::GtEq, low, schema);
            let high = compared(expr, Operator::LtEq, high, schema);
            match (low, high) {
                (Some(low), Some(high)) => low.and(high),
                _ => filter,
            }
        }
        // The engine prunes with no longer a list.
        Expr::InList(InList {
            ref expr,
            ref list,
            negated: false,
        }) if list.len() <= LONGEST_LIST => {
            let each = list.iter().map(|v| compared(expr, Operator::Eq, v, schema));
            let each: Option<Vec<_>> = each.collect();
            each.and_then(disjunction).unwrap_or(filter)
        }
        filter => filter,
    }
}

/// Bounds of the column for `converted op constant`, if `converted` is a zone
/// conversion of a column and `constant` a literal of the type it gives.
fn compared(converted: &Expr, op: Operator, constant: &Expr, schema: &Schema) -> Option<Expr> {
    let (value, to, zone) = ltz::zone_cast(converted)?;
    let (Expr::Column(column), Expr::Literal(constant, _)) = (value, constant) else {
        return None;
    };
    let from = schema.field_with_name(&column.name).ok()?.data_type();
    // Whether the conversion is from an instant to a wall clock, or back.
    let from_instant = match (kind(from)?, kind(&to)?) {
        (Kind::Ltz, Kind::Date | Kind::Ntz) => true,
        (Kind::Date | Kind::Ntz, Kind::Ltz) => false,
        _ => return None,
    };
    if kind(&constant.data_type()) != kind(&to) {
        return None;
    }
    let at = stamp_cast::nanos(&constant.to_array().ok()?, true).ok()?;
    let at = (*at.first()?)?;
    let width = if kind(&to) == Some(Kind::Date) {
        DAY
    } else {
        0
    };
    let tz = ltz::zone(zone).ok()?;
    let offsets = |around: i128| -> Option<(i128, i128)> {
        let mut range: Option<(i128, i128)> = None;
        for t in (around - AROUND..=around + AROUND).step_by(STEP) {
            let offset = local(t, Some(&tz))? - t;
            let (low, high) = range.unwrap_or((offset, offset));
            range = Some((low.min(offset), high.max(offset)));
        }
        range
    };
    // A second more for a type that keeps fewer digits of it.
    let (first, last) = (at - SECOND, at + width + SECOND);
    let (low, high) = if from_instant {
        (first - offsets(first)?.1, last - offsets(last)?.0)
    } else {
        (first + offsets(first)?.0, last + offsets(last)?.1)
    };
    let low = || {
        Some(binary_expr(
            value.clone(),
            Operator::GtEq,
            stored(low, from)?,
        ))
    };
    let high = || {
        Some(binary_expr(
            value.clone(),
            Operator::LtEq,
            stored(high, from)?,
        ))
    };
    match op {
        Operator::Eq | Operator::IsNotDistinctFrom => Some(low()?.and(high()?)),
        Operator::Gt | Operator::GtEq => low(),
        Operator::Lt | Operator::LtEq => high(),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Date,
    Ntz,
    Ltz,
}

fn kind(ty: &DataType) -> Option<Kind> {
    match (ty, Stamp::of(ty)) {
        (DataType::Date32, _) => Some(Kind::Date),
        (_, Some(Stamp::Ntz)) => Some(Kind::Ntz),
        (_, Some(Stamp::Ltz)) => Some(Kind::Ltz),
        _ => None,
    }
}

/// `nanos` as a constant of the column type `ty`; `None` where it has none.
fn stored(nanos: i128, ty: &DataType) -> Option<Expr> {
    let value = match kind(ty)? {
        Kind::Date => ScalarValue::Date32(Some(i32::try_from(nanos.div_euclid(DAY)).ok()?)),
        // The pruner's timestamps count in 64 bits, and a filter with a
        // constant outside them is left out whole.
        kind => {
            i64::try_from(nanos).ok()?;
            let far = || crate::ltz::wide("in a bound");
            let one = std::iter::once(Ok(Some(nanos)));
            let array = instants::column(kind == Kind::Ltz, one, far).ok()?;
            ScalarValue::try_from_array(&array, 0).ok()?
        }
    };
    Some(lit(value))
}
