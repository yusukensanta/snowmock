//! The result types of `SUM` and `AVG` over fixed-point numbers.
//!
//! The engine's `SUM` of a `DECIMAL(p,s)` is `DECIMAL(p+10,s)` and its `AVG`
//! is `DECIMAL(p+4,s+4)`, and `AVG` of an integer is a `DOUBLE`. Snowflake
//! (recorded in #160, 2026-12-15) gives them other types, with `p` and `s`
//! the operand's precision and scale, an integer being `NUMBER(38,0)`:
//!
//! - `SUM` is `NUMBER(min(38, p+12), s)`: `NUMBER(10,2)` gives `NUMBER(22,2)`.
//! - `AVG` has scale `max(s, min(s+6, 12))`, the rule of a division, and
//!   precision `min(38, p+18)`: `NUMBER(10,2)` gives `NUMBER(28,8)` and
//!   `NUMBER(38,0)` gives `NUMBER(38,6)`. Only those two shapes were
//!   recorded; the rest is the rule that fits them.
//!
//! [`retype`] rewrites each such aggregate after planning. `SUM` takes its
//! argument cast two digits wider, so the engine's own rule gives the
//! Snowflake precision. `AVG` takes its argument cast to the result's scale
//! (as far as 38 digits allow), and a projection above the aggregate rounds
//! the engine's average to the result type and gives the column back its
//! name.

use std::cmp::{max, min};
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::Column;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::logical_expr::expr::AggregateFunction;
use datafusion::logical_expr::{Aggregate, Expr, ExprSchemable, LogicalPlan, Projection, cast};

/// The most digits a `NUMBER` holds.
const MAX_PRECISION: u8 = 38;

/// `plan` with each `SUM` and `AVG` over a number typed as Snowflake types it.
pub(crate) fn retype(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| match node.recompute_schema()? {
        LogicalPlan::Aggregate(agg) => rewritten(agg).map(Transformed::yes),
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

/// How a call is retyped.
enum Kind {
    Sum,
    Avg,
}

/// The precision and scale of a fixed-point operand, and the digits the
/// engine needs to hold it (an integer is `NUMBER(38,0)` to Snowflake, but
/// no more than 20 digits in the engine).
fn operand(t: &DataType) -> Option<(u8, i8, u8)> {
    match t {
        DataType::Decimal128(p, s) if *s >= 0 => Some((*p, *s, *p)),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
            Some((MAX_PRECISION, 0, 19))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            Some((MAX_PRECISION, 0, 20))
        }
        _ => None,
    }
}

/// Snowflake's `AVG` type for an operand `NUMBER(p,s)`.
fn avg_type(p: u8, s: i8) -> (u8, i8) {
    let scale = max(s, min(s + 6, 12));
    let digits = min(MAX_PRECISION, p.saturating_add(18));
    (max(digits, u8::try_from(scale).unwrap_or(0)), scale)
}

fn aggregate(expr: &Expr) -> Option<(&AggregateFunction, Kind)> {
    let Expr::AggregateFunction(f) = expr else {
        return None;
    };
    let kind = match f.func.name() {
        "sum" => Kind::Sum,
        "avg" => Kind::Avg,
        _ => return None,
    };
    (f.params.args.len() == 1).then_some((f, kind))
}

fn rewritten(agg: Aggregate) -> Result<LogicalPlan> {
    let input_schema = agg.input.schema().clone();
    // Per aggregate: the new call and the type to cast its result to.
    let mut changed = false;
    let mut calls = Vec::with_capacity(agg.aggr_expr.len());
    let mut targets: Vec<Option<DataType>> = Vec::with_capacity(agg.aggr_expr.len());
    for expr in &agg.aggr_expr {
        let mut call = expr.clone();
        let mut target = None;
        if let Some((f, kind)) = aggregate(expr)
            && let Some((p, s, held)) = operand(&f.params.args[0].get_type(&input_schema)?)
        {
            let arg = f.params.args[0].clone();
            let (arg_type, result) = match kind {
                // An integer sums as an integer already.
                Kind::Sum if held != p => (None, None),
                Kind::Sum => (
                    Some(DataType::Decimal128(min(MAX_PRECISION, p + 2), s)),
                    None,
                ),
                Kind::Avg => {
                    let (rp, rs) = avg_type(p, s);
                    // Digits before the point, then as many places as fit.
                    let whole = held.saturating_sub(u8::try_from(s).unwrap_or(0));
                    let places = min(
                        i8::try_from(MAX_PRECISION.saturating_sub(whole)).unwrap_or(0),
                        rs,
                    );
                    (
                        Some(DataType::Decimal128(
                            whole + u8::try_from(places).unwrap_or(0),
                            places,
                        )),
                        Some(DataType::Decimal128(rp, rs)),
                    )
                }
            };
            if let Some(t) = arg_type {
                let mut new = f.clone();
                new.params.args = vec![cast(arg, t)];
                call = Expr::AggregateFunction(new);
                changed = true;
            }
            target = result;
        }
        calls.push(call);
        targets.push(target);
    }
    if !changed {
        return Ok(LogicalPlan::Aggregate(agg));
    }
    let old = agg.schema.clone();
    let groups = old.fields().len() - agg.aggr_expr.len();
    let new = Aggregate::try_new(agg.input, agg.group_expr, calls)?;
    let schema = new.schema.clone();
    let mut exprs = Vec::with_capacity(old.fields().len());
    for i in 0..old.fields().len() {
        let (qualifier, field) = schema.qualified_field(i);
        let mut e = Expr::Column(Column::new(qualifier.cloned(), field.name()));
        if i >= groups {
            if let Some(t) = &targets[i - groups] {
                e = cast(e, t.clone());
            }
            let (q, f) = old.qualified_field(i);
            e = e.alias_qualified(q.cloned(), f.name());
        }
        exprs.push(e);
    }
    Ok(LogicalPlan::Projection(Projection::try_new(
        exprs,
        Arc::new(LogicalPlan::Aggregate(new)),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avg_follows_the_division_scale() {
        // Recorded in #160: NUMBER(10,2) is (28,8), NUMBER(38,0) is (38,6).
        assert_eq!(avg_type(10, 2), (28, 8));
        assert_eq!(avg_type(38, 0), (38, 6));
        assert_eq!(avg_type(5, 0), (23, 6));
        assert_eq!(avg_type(20, 8), (38, 12));
        assert_eq!(avg_type(30, 12), (38, 12));
        assert_eq!(avg_type(38, 20), (38, 20));
    }

    #[test]
    fn operands_are_fixed_point_only() {
        assert_eq!(operand(&DataType::Decimal128(10, 2)), Some((10, 2, 10)));
        assert_eq!(operand(&DataType::Int64), Some((38, 0, 19)));
        assert_eq!(operand(&DataType::Float64), None);
        assert_eq!(operand(&DataType::Utf8), None);
    }
}
