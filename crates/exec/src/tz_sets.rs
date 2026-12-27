//! Set operations that mix a `TIMESTAMP_TZ` with a `TIMESTAMP_LTZ`, a
//! `TIMESTAMP_NTZ`, a `DATE` or a string (recorded on Snowflake 2026-12-27,
//! #918).
//!
//! The result is a `TIMESTAMP_TZ` of the largest scale among the timestamps, and
//! the other values are converted as `::TIMESTAMP_TZ` converts them. Reading the
//! branches from the left, the first timestamp has to be the `TIMESTAMP_TZ`:
//! after a `TIMESTAMP_LTZ` or `TIMESTAMP_NTZ` it fails with `001790`.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::tree_node::Transformed;
use datafusion::common::{Column, DFSchema};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, Join, LogicalPlan, Projection, ScalarUDF, Union, lit};

use crate::format_funcs::scale_of;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::typing::TypeOf as _;
use crate::{mixed_bytes, plan_widths};

/// `plan` with the branches of such set operations converted.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    let cast = Arc::new(timestamp_tz::function(time_zone));
    // A branch of another type changes the schemas above it.
    let mut changed = false;
    plan.transform_up_with_subqueries(|node| {
        let node = match node {
            LogicalPlan::Union(union) => {
                let mut inputs = branches(&union.inputs);
                if converted(&mut inputs, &cast)? {
                    Transformed::yes(LogicalPlan::Union(Union::try_new_with_loose_types(inputs)?))
                } else {
                    Transformed::no(LogicalPlan::Union(union))
                }
            }
            LogicalPlan::Join(join) if plan_widths::set_operation(&join) => {
                let mut inputs = vec![Arc::clone(&join.left), Arc::clone(&join.right)];
                let any = converted(&mut inputs, &cast)?;
                match <[_; 2]>::try_from(inputs) {
                    Ok([left, right]) if any => Transformed::yes(LogicalPlan::Join(Join {
                        left,
                        right,
                        ..join
                    })),
                    _ => Transformed::no(LogicalPlan::Join(join)),
                }
            }
            other => Transformed::no(other),
        };
        changed |= node.transformed;
        if changed {
            node.map_data(LogicalPlan::recompute_schema)
        } else {
            Ok(node)
        }
    })
    .map(|t| t.data)
}

/// The branches of a `UNION ALL` of `inputs`, with those of the unions among them:
/// the planner nests them two by two, and the inner ones don't see the
/// `TIMESTAMP_TZ` yet.
fn branches(inputs: &[Arc<LogicalPlan>]) -> Vec<Arc<LogicalPlan>> {
    let mut all = Vec::with_capacity(inputs.len());
    for input in inputs {
        match input.as_ref() {
            LogicalPlan::Union(union) => all.extend(branches(&union.inputs)),
            _ => all.push(Arc::clone(input)),
        }
    }
    all
}

/// The column `at` of `input`.
fn column(input: &LogicalPlan, at: usize) -> Expr {
    let (qualifier, field) = input.schema().qualified_field(at);
    Expr::Column(Column::new(qualifier.cloned(), field.name()))
}

fn type_of(input: &LogicalPlan, at: usize) -> &DataType {
    input.schema().field(at).data_type()
}

/// Converts the branches of a set operation. Whether any was.
fn converted(inputs: &mut [Arc<LogicalPlan>], cast: &Arc<ScalarUDF>) -> Result<bool> {
    let Some(columns) = inputs.first().map(|i| i.schema().fields().len()) else {
        return Ok(false);
    };
    // The scale of the result, for the columns that become a `TIMESTAMP_TZ`.
    let mut scales = vec![None; columns];
    for (at, scale) in scales.iter_mut().enumerate() {
        let Some(tz) = inputs.iter().find(|i| is_timestamp_tz(type_of(i, at))) else {
            continue;
        };
        let timestamp = |i: &&Arc<LogicalPlan>| {
            let ty = type_of(i, at);
            is_timestamp_tz(ty) || matches!(ty, DataType::Timestamp(..))
        };
        if let Some(first) = inputs.iter().find(timestamp)
            && !is_timestamp_tz(type_of(first, at))
        {
            return Err(mixed_bytes::unlike_columns(
                (&column(first, at), first.schema()),
                (&column(tz, at), tz.schema()),
            )?);
        }
        *scale = inputs
            .iter()
            .filter(timestamp)
            .map(|i| scale_of(i.schema().field(at)))
            .max();
    }
    let mut any = false;
    for input in inputs {
        let schema: &DFSchema = input.schema();
        let mut changed = false;
        let exprs = scales
            .iter()
            .enumerate()
            .map(|(at, scale)| {
                let value = column(input, at);
                let Some(scale) = scale else {
                    return Ok(value);
                };
                let ty = value.type_of(schema)?;
                // Other types are the engine's to refuse.
                if !(ty.is_temporal() || ty.is_string() || ty.is_null())
                    || matches!(ty, DataType::Time64(_))
                {
                    return Ok(value);
                }
                changed = true;
                let (qualifier, field) = schema.qualified_field(at);
                let args = vec![value, lit(i64::from(*scale)), lit(false)];
                Ok(cast
                    .call(args)
                    .alias_qualified(qualifier.cloned(), field.name()))
            })
            .collect::<Result<Vec<_>>>()?;
        if changed {
            let projection = Projection::try_new(exprs, Arc::clone(input))?;
            *input = Arc::new(LogicalPlan::Projection(projection));
            any = true;
        }
    }
    Ok(any)
}
