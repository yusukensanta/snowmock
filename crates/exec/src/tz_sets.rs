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
use datafusion::logical_expr::{
    Distinct, Expr, Join, LogicalPlan, Projection, ScalarUDF, Union, lit,
};

use crate::format_funcs::scale_of;
use crate::timestamp_tz::{self, is_timestamp_tz};
use crate::{mixed_bytes, plan_widths};

/// `plan` with the branches of such set operations converted.
pub(crate) fn rewrite(plan: LogicalPlan, time_zone: &str) -> Result<LogicalPlan> {
    let cast = Arc::new(timestamp_tz::function(time_zone));
    // A branch of another type changes the schemas above it.
    let mut changed = false;
    plan.transform_up_with_subqueries(|node| {
        let node = match node {
            node if is_set_operation(&node) => converted(node, &cast)?,
            other => Transformed::no(other),
        };
        changed |= node.transformed;
        if !changed {
            return Ok(node);
        }
        match node.data {
            // The engine keeps the types that a `UNION` had.
            LogicalPlan::Union(union) => Union::try_new_with_loose_types(union.inputs)
                .map(|u| Transformed::yes(LogicalPlan::Union(u))),
            other => other.recompute_schema().map(Transformed::yes),
        }
    })
    .map(|t| t.data)
}

fn is_set_operation(node: &LogicalPlan) -> bool {
    match node {
        LogicalPlan::Union(_) => true,
        LogicalPlan::Join(join) => plan_widths::set_operation(join),
        _ => false,
    }
}

/// The branches of `node`, from the left, through the set operations further in:
/// the planner nests them two by two, and removes duplicates in between.
fn branches<'a>(node: &'a LogicalPlan, all: &mut Vec<&'a LogicalPlan>) {
    match node {
        LogicalPlan::Union(union) => {
            for input in &union.inputs {
                branches(input, all);
            }
        }
        LogicalPlan::Join(join) if plan_widths::set_operation(join) => {
            branches(&join.left, all);
            branches(&join.right, all);
        }
        // Of a `UNION`, or of the left side of an `INTERSECT` or `EXCEPT`.
        LogicalPlan::Distinct(Distinct::All(input)) => branches(input, all),
        leaf => all.push(leaf),
    }
}

/// The column `at` of `input`.
fn column(input: &LogicalPlan, at: usize) -> Expr {
    let (qualifier, field) = input.schema().qualified_field(at);
    Expr::Column(Column::new(qualifier.cloned(), field.name()))
}

fn type_of(input: &LogicalPlan, at: usize) -> &DataType {
    input.schema().field(at).data_type()
}

/// Whether a value of type `ty` becomes a `TIMESTAMP_TZ` beside one. Other types
/// are the engine's to refuse.
fn converts(ty: &DataType) -> bool {
    is_timestamp_tz(ty)
        || ty.is_string()
        || ty.is_null()
        || matches!(ty, DataType::Date32 | DataType::Timestamp(..))
}

/// Converts the branches of the set operation `node`.
fn converted(node: LogicalPlan, cast: &Arc<ScalarUDF>) -> Result<Transformed<LogicalPlan>> {
    let mut all = Vec::new();
    branches(&node, &mut all);
    let Some(columns) = all.first().map(|i| i.schema().fields().len()) else {
        return Ok(Transformed::no(node));
    };
    // The scale of the result, for the columns that become a `TIMESTAMP_TZ`.
    let mut scales = vec![None; columns];
    let mut needed = false;
    for (at, scale) in scales.iter_mut().enumerate() {
        let Some(tz) = all.iter().find(|i| is_timestamp_tz(type_of(i, at))) else {
            continue;
        };
        let timestamp = |i: &&&LogicalPlan| {
            let ty = type_of(i, at);
            is_timestamp_tz(ty) || matches!(ty, DataType::Timestamp(..))
        };
        if let Some(first) = all.iter().find(timestamp)
            && !is_timestamp_tz(type_of(first, at))
        {
            return Err(mixed_bytes::unlike_columns(
                (&column(first, at), first.schema()),
                (&column(tz, at), tz.schema()),
            )?);
        }
        needed |= all.iter().any(|i| {
            let ty = type_of(i, at);
            !is_timestamp_tz(ty) && converts(ty)
        });
        *scale = all
            .iter()
            .filter(timestamp)
            .map(|i| scale_of(i.schema().field(at)))
            .max();
    }
    if !needed {
        return Ok(Transformed::no(node));
    }
    rebuilt(&node, &scales, cast).map(Transformed::yes)
}

/// `node` with the columns of its branches that `scales` names converted.
fn rebuilt(
    node: &LogicalPlan,
    scales: &[Option<u8>],
    cast: &Arc<ScalarUDF>,
) -> Result<LogicalPlan> {
    let further = |input: &Arc<LogicalPlan>| rebuilt(input, scales, cast).map(Arc::new);
    Ok(match node {
        LogicalPlan::Union(union) => {
            let inputs = union.inputs.iter().map(further);
            LogicalPlan::Union(Union::try_new_with_loose_types(
                inputs.collect::<Result<_>>()?,
            )?)
        }
        LogicalPlan::Join(join) if plan_widths::set_operation(join) => {
            let (left, right) = (further(&join.left)?, further(&join.right)?);
            let join = Join {
                left,
                right,
                ..join.clone()
            };
            LogicalPlan::Join(join).recompute_schema()?
        }
        LogicalPlan::Distinct(Distinct::All(input)) => {
            LogicalPlan::Distinct(Distinct::All(further(input)?))
        }
        leaf => converted_branch(leaf, scales, cast)?,
    })
}

fn converted_branch(
    input: &LogicalPlan,
    scales: &[Option<u8>],
    cast: &Arc<ScalarUDF>,
) -> Result<LogicalPlan> {
    let schema: &DFSchema = input.schema();
    let mut changed = false;
    let exprs = scales
        .iter()
        .enumerate()
        .map(|(at, scale)| {
            let value = column(input, at);
            let (qualifier, field) = schema.qualified_field(at);
            let Some(scale) = scale else {
                return value;
            };
            let ty = field.data_type();
            if is_timestamp_tz(ty) || !converts(ty) {
                return value;
            }
            changed = true;
            let args = vec![value, lit(i64::from(*scale)), lit(false)];
            cast.call(args)
                .alias_qualified(qualifier.cloned(), field.name())
        })
        .collect();
    Ok(if changed {
        LogicalPlan::Projection(Projection::try_new(exprs, Arc::new(input.clone()))?)
    } else {
        input.clone()
    })
}
