//! The result types of `SUM` and `AVG` over fixed-point numbers.
//!
//! The engine's `SUM` of a `DECIMAL(p,s)` is `DECIMAL(p+10,s)` and its `AVG`
//! is `DECIMAL(p+4,s+4)`, and `AVG` of an integer is a `DOUBLE`. Snowflake
//! (recorded in #160, 2026-12-15) gives them other types, with `p` and `s`
//! the operand's precision and scale, an integer being `NUMBER(38,0)`:
//!
//! - `SUM` is `NUMBER(min(38, p+12), s)`: `NUMBER(10,2)` gives `NUMBER(22,2)`.
//! - `AVG(DISTINCT x)` has the type of a window `AVG` over a whole partition,
//!   `NUMBER(min(38, p+15), s+3)`, cut ([`crate::average`]).
//! - `AVG` has scale `max(s, min(s+6, 12))`, the rule of a division, and
//!   precision `min(38, p+18)`: `NUMBER(10,2)` gives `NUMBER(28,8)` and
//!   `NUMBER(38,0)` gives `NUMBER(38,6)`. Only those two shapes were
//!   recorded; the rest is the rule that fits them.
//!
//! An average has this type from planning on ([`crate::average`]).
//! [`retype`] rewrites each such aggregate after planning. `SUM` takes its
//! argument cast two digits wider, so the engine's own rule gives the
//! Snowflake precision. `AVG` becomes a sum (cast to 38 digits at the
//! argument's scale) and a count, and a projection above the aggregate
//! divides them exactly, rounding half away from zero to the result scale
//! ([`crate::arith::divide`]), gives NULL for no rows, and restores the
//! column's name. The average therefore has all its result places. Both sums are
//! those of [`crate::sum`], which fail rather than wrap.

use std::cmp::{max, min};
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::Column;
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::functions_aggregate::count::count_udaf;
use datafusion::logical_expr::expr::AggregateFunction;
use datafusion::logical_expr::type_coercion::functions::fields_with_udf;
use datafusion::logical_expr::{
    Aggregate, AggregateUDF, Expr, ExprSchemable, LogicalPlan, Projection, cast, lit, when,
};

use crate::arith::{MAX_PRECISION, divide};
use crate::average::window_type;
use crate::outer_refs;
use crate::sum::{self, Use};

/// `plan` with each `SUM` and `AVG` over a number typed as Snowflake types it.
pub(crate) fn retype(plan: LogicalPlan) -> Result<LogicalPlan> {
    outer_refs::transform_up(plan, |node| match node.recompute_schema()? {
        LogicalPlan::Aggregate(agg) => rewritten(agg).map(Transformed::yes),
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

/// The types that the engine's `function` reads arguments of `types` as.
pub(crate) fn coerced(function: &AggregateUDF, types: &[DataType]) -> Result<Vec<DataType>> {
    let fields: Vec<FieldRef> = types
        .iter()
        .map(|t| Arc::new(Field::new("x", t.clone(), true)))
        .collect();
    let fields = fields_with_udf(&fields, function)?;
    Ok(fields.iter().map(|f| f.data_type().clone()).collect())
}

/// How a call is retyped.
enum Kind {
    Sum,
    Avg,
}

/// The precision and scale of a fixed-point operand, and the digits the
/// engine needs to hold it (an integer is `NUMBER(38,0)` to Snowflake, but
/// no more than 20 digits in the engine).
pub(crate) fn operand(t: &DataType) -> Option<(u8, i8, u8)> {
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
pub(crate) fn avg_type(p: u8, s: i8) -> (u8, i8) {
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

/// Where a column of the rewritten aggregate comes from.
enum Out {
    /// The aggregate at this index of the new call list, as it is.
    Call(usize),
    /// The sum and the count at these indexes, divided into this type, and
    /// whether the places past it are cut (`DISTINCT`) rather than rounded.
    Average(usize, usize, (u8, i8), bool),
}

fn rewritten(agg: Aggregate) -> Result<LogicalPlan> {
    let input_schema = agg.input.schema().clone();
    let mut changed = false;
    let mut calls: Vec<Expr> = Vec::with_capacity(agg.aggr_expr.len());
    let mut outs = Vec::with_capacity(agg.aggr_expr.len());
    for expr in &agg.aggr_expr {
        let found = aggregate(expr).and_then(|(f, kind)| {
            let t = f.params.args[0].get_type(&input_schema).ok()?;
            operand(&t).map(|o| (f, kind, o))
        });
        let Some((f, kind, (p, s, held))) = found else {
            outs.push(Out::Call(calls.len()));
            calls.push(expr.clone());
            continue;
        };
        let arg = f.params.args[0].clone();
        match kind {
            // An integer sums to 38 digits already.
            Kind::Sum if held != p => {
                outs.push(Out::Call(calls.len()));
                calls.push(expr.clone());
            }
            Kind::Sum => {
                let mut new = f.clone();
                new.params.args = vec![cast(
                    arg,
                    DataType::Decimal128(min(MAX_PRECISION, p + 2), s),
                )];
                outs.push(Out::Call(calls.len()));
                calls.push(Expr::AggregateFunction(new));
                changed = true;
            }
            Kind::Avg => {
                // `AVG(DISTINCT x)` has the type of a window over a whole
                // partition, and is cut as that is (recorded on #484).
                let distinct = f.params.distinct;
                let result = if distinct {
                    window_type(p, s)?
                } else {
                    avg_type(p, s)
                };
                // The engine's own average keeps only 4 more places than its
                // argument, so take the sum (kept at the argument's scale,
                // 38 digits) and the count and divide them exactly.
                let mut sum = f.clone();
                sum.params.args = vec![cast(arg.clone(), DataType::Decimal128(MAX_PRECISION, s))];
                sum.func = Arc::new(sum::function(if result.1 == s {
                    Use::AverageAsWide
                } else {
                    Use::Average
                }));
                let count = AggregateFunction::new_udf(
                    count_udaf(),
                    vec![arg],
                    f.params.distinct,
                    f.params.filter.clone(),
                    vec![],
                    None,
                );
                // Named apart: the engine names a cast argument like its
                // inner column, so a plain `SUM(x)` would clash.
                let n = calls.len();
                calls.push(Expr::AggregateFunction(sum).alias(format!("$avg_sum{n}")));
                calls.push(Expr::AggregateFunction(count).alias(format!("$avg_count{n}")));
                let (sum, count) = (n, n + 1);
                outs.push(Out::Average(sum, count, result, distinct));
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(LogicalPlan::Aggregate(agg));
    }
    restored(agg, calls, &outs)
}

/// `agg` with `calls` for its aggregates, under a projection that gives its
/// columns back as `outs` says.
fn restored(agg: Aggregate, calls: Vec<Expr>, outs: &[Out]) -> Result<LogicalPlan> {
    let old = agg.schema.clone();
    let groups = old.fields().len() - agg.aggr_expr.len();
    let new = Aggregate::try_new(agg.input, agg.group_expr, calls)?;
    let schema = new.schema.clone();
    let column = |i: usize| {
        let (qualifier, field) = schema.qualified_field(i);
        Expr::Column(Column::new(qualifier.cloned(), field.name()))
    };
    let mut exprs = Vec::with_capacity(old.fields().len());
    for i in 0..groups {
        // The engine's own column of a `ROLLUP`: nothing above reads it, and
        // the engine takes it away again where there is a `GROUPING`.
        if schema.field(i).name() != Aggregate::INTERNAL_GROUPING_ID {
            exprs.push(column(i));
        }
    }
    for (k, out) in outs.iter().enumerate() {
        let e = match out {
            Out::Call(j) => column(groups + j),
            Out::Average(sum, count, (rp, rs), cut) => {
                let count = column(groups + count);
                let target = DataType::Decimal128(*rp, *rs);
                // No rows (or only NULLs) average to NULL, not a division by zero.
                when(
                    count.clone().eq(lit(0_i64)),
                    cast(lit(ScalarValue::Null), target),
                )
                .otherwise(divide(
                    column(groups + sum),
                    count,
                    (*rp, u8::try_from(*rs).unwrap_or(0)),
                    *cut,
                ))?
            }
        };
        let (q, f) = old.qualified_field(groups + k);
        exprs.push(e.alias_qualified(q.cloned(), f.name()));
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
