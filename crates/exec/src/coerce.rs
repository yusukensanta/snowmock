//! Conversions the engine lacks or makes differently, added to a planned
//! statement.
//!
//! - A `NUMBER` cast to `BOOLEAN` is false for zero and true otherwise
//!   (recorded on Snowflake 2026-12-23); the engine has no such cast, so it
//!   goes through `FLOAT`.
//! - A `NUMBER` compared with a `FLOAT` is compared as a `FLOAT` (recorded on
//!   Snowflake 2026-12-23). The engine would take both to `DECIMAL(30,15)`,
//!   which fails for a large `FLOAT`.
//! - A whole `NUMBER` cast to a timestamp counts seconds (recorded on
//!   Snowflake 2026-12-23). The engine gives the epoch for a `DECIMAL`, so it
//!   goes through a 64-bit integer of seconds. Snowflake rejects `TRY_CAST` of
//!   a number (recorded 2026-12-23), which is left to the engine.

use std::sync::Arc;

use arrow::datatypes::{DataType, TimeUnit};
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchema};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::{Expr, ExprSchemable, LogicalPlan, Operator, Projection, Subquery};

use crate::ltz::{input_schema, map_named};

/// Whether values of these types are numbers, some of them fixed-point and
/// some floating-point.
pub(crate) fn float_meets_number(types: &[DataType]) -> bool {
    types.iter().any(DataType::is_floating)
        && types.iter().any(|t| matches!(t, DataType::Decimal128(..)))
        && types.iter().all(|t| t.is_numeric() || *t == DataType::Null)
}

/// `values` cast to `FLOAT` where [`float_meets_number`] says so.
pub(crate) fn to_floats(values: &mut [&mut Expr], schema: &DFSchema) -> Result<bool> {
    let types = values
        .iter()
        .map(|v| v.get_type(schema))
        .collect::<Result<Vec<_>>>()?;
    if !float_meets_number(&types) {
        return Ok(false);
    }
    for (value, ty) in values.iter_mut().zip(types) {
        if ty != DataType::Float64 {
            float(value);
        }
    }
    Ok(true)
}

fn wrap(expr: &mut Expr, to: DataType) {
    *expr = Expr::Cast(Cast::new(Box::new(std::mem::take(expr)), to));
}

fn float(expr: &mut Expr) {
    wrap(expr, DataType::Float64);
}

/// `plan` with the conversions added.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|node| {
        let schema = input_schema(&node)?;
        let mut node = map_named(node, |e| e.transform_up(|e| coerce(e, &schema)))?;
        // A join's keys are pairs of expressions, compared with each other.
        if let LogicalPlan::Join(join) = &mut node.data {
            for (left, right) in &mut join.on {
                node.transformed |= to_floats(&mut [left, right], &schema)?;
            }
        }
        Ok(node)
    })
    .map(|t| t.data)
}

/// [`to_floats`] for the value of an `IN`, `ANY` or `ALL` and the column its
/// subquery gives.
fn subquery_to_floats(
    value: &mut Expr,
    subquery: &mut Subquery,
    schema: &DFSchema,
) -> Result<bool> {
    let plan = Arc::clone(&subquery.subquery);
    let mut columns = plan.schema().iter();
    let (Some((qualifier, field)), None) = (columns.next(), columns.next()) else {
        return Ok(false);
    };
    let ty = value.get_type(schema)?;
    if !float_meets_number(&[ty.clone(), field.data_type().clone()]) {
        return Ok(false);
    }
    if ty != DataType::Float64 {
        float(value);
    }
    if field.data_type() != &DataType::Float64 {
        let mut column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
        float(&mut column);
        let column = column.alias_qualified(qualifier.cloned(), field.name());
        subquery.subquery = Arc::new(LogicalPlan::Projection(Projection::try_new(
            vec![column],
            Arc::clone(&plan),
        )?));
    }
    Ok(true)
}

fn coerce(mut expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let through_another = |to: &DataType, from: &mut Expr, try_: bool| -> Result<bool> {
        let through = match (from.get_type(schema)?, to) {
            (DataType::Decimal128(..), DataType::Boolean) => DataType::Float64,
            // The engine gives the epoch for a decimal, and reads a 64-bit
            // integer as seconds only while it plans.
            (DataType::Decimal128(_, 0), DataType::Timestamp(_, zone)) if !try_ => {
                wrap(from, DataType::Int64);
                DataType::Timestamp(TimeUnit::Second, zone.clone())
            }
            _ => return Ok(false),
        };
        wrap(from, through);
        Ok(true)
    };
    let changed = match &mut expr {
        Expr::Cast(c) => through_another(c.field.data_type(), &mut c.expr, false)?,
        Expr::TryCast(c) => through_another(c.field.data_type(), &mut c.expr, true)?,
        Expr::BinaryExpr(b)
            if b.op.supports_propagation() && !matches!(b.op, Operator::And | Operator::Or) =>
        {
            to_floats(&mut [b.left.as_mut(), b.right.as_mut()], schema)?
        }
        Expr::Between(b) => to_floats(
            &mut [b.expr.as_mut(), b.low.as_mut(), b.high.as_mut()],
            schema,
        )?,
        Expr::InList(list) => {
            let mut values: Vec<&mut Expr> = std::iter::once(list.expr.as_mut())
                .chain(&mut list.list)
                .collect();
            to_floats(&mut values, schema)?
        }
        Expr::InSubquery(s) => subquery_to_floats(&mut s.expr, &mut s.subquery, schema)?,
        Expr::SetComparison(s) => subquery_to_floats(&mut s.expr, &mut s.subquery, schema)?,
        Expr::Case(case) => match &mut case.expr {
            Some(operand) => {
                let mut values: Vec<&mut Expr> = std::iter::once(operand.as_mut())
                    .chain(case.when_then_expr.iter_mut().map(|(w, _)| w.as_mut()))
                    .collect();
                to_floats(&mut values, schema)?
            }
            None => false,
        },
        _ => false,
    };
    Ok(if changed {
        Transformed::yes(expr)
    } else {
        Transformed::no(expr)
    })
}
