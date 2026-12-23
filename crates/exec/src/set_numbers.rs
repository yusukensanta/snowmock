//! The number columns of set operations, typed as Snowflake does.
//!
//! The engine gives a `UNION` column the type that holds every branch's
//! type, working from the engine's types: an integer is a 64-bit integer, so
//! `select 1 union all select 1.5` is `DECIMAL(21,1)`. Snowflake works from
//! the branches' `NUMBER(p,s)`, where an integer literal has as many digits as
//! it is written with, and gives the column the most digits before the point
//! and the largest scale of them (`NUMBER(2,1)`), at most 38 digits with the
//! scale kept (recorded in #165, the same rule as for `IFF`, #150).
//! `INTERSECT` and `EXCEPT`, which the engine plans as semi and anti joins that
//! keep the left side's types, are typed the same way.
//!
//! [`union`] and [`join`] find each branch's own type, before the engine casts
//! the branches to a common one, and cast every branch of a number column to
//! the result type. A column with a branch that isn't a number or an untyped
//! `NULL` keeps the engine's type.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::{Column, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    Distinct, Expr, Join, Limit, LogicalPlan, Projection, Sort, Union, cast,
};

use crate::arith::{Fixed, Operand, operand};
use crate::coerce;
use crate::iff;

/// `union` with each number column cast to the type Snowflake gives it.
pub(crate) fn union(union: Union) -> Result<Union> {
    let inputs: Vec<&LogicalPlan> = union.inputs.iter().map(AsRef::as_ref).collect();
    let targets = targets(&inputs);
    if targets.iter().all(Option::is_none) {
        return Ok(union);
    }
    let inputs = union
        .inputs
        .into_iter()
        .map(|input| cast_columns(input, &targets))
        .collect::<Result<Vec<_>>>()?;
    Union::try_new_with_loose_types(inputs)
}

/// `join`, an `INTERSECT` or `EXCEPT`, with each number column of both sides
/// cast to the type Snowflake gives it.
pub(crate) fn join(join: Join) -> Result<Join> {
    let targets = targets(&[&join.left, &join.right]);
    if targets.iter().all(Option::is_none) {
        return Ok(join);
    }
    let left = cast_columns(join.left, &targets)?;
    let right = cast_columns(join.right, &targets)?;
    let schema = LogicalPlan::Join(Join {
        left,
        right,
        ..join
    })
    .recompute_schema()?;
    match schema {
        LogicalPlan::Join(join) => Ok(join),
        other => internal_err!("a join stays a join, got {}", other.display()),
    }
}

/// The number type of each column of the branches, `None` for a column that is
/// not a number in every branch (or only `NULL`).
fn targets(branches: &[&LogicalPlan]) -> Vec<Option<DataType>> {
    let columns = branches.first().map_or(0, |p| p.schema().fields().len());
    (0..columns)
        .map(|i| {
            let types: Vec<DataType> = branches
                .iter()
                .map(|b| b.schema().field(i).data_type().clone())
                .collect();
            if coerce::float_meets_number(&types) {
                return Some(DataType::Float64);
            }
            let mut target: Option<Fixed> = None;
            for branch in branches {
                match original(branch, i)? {
                    Operand::Null => {}
                    Operand::Number(f) => target = Some(target.map_or(f, |t| iff::common(t, f))),
                }
            }
            target.map(|(p, s)| DataType::Decimal128(p, i8::try_from(s).unwrap_or(0)))
        })
        .collect()
}

/// The type column `i` of `plan` has as its own query wrote it, which an
/// integer literal's digits and a cast still show, before the engine casts it.
fn original(plan: &LogicalPlan, i: usize) -> Option<Operand> {
    // The nodes a set operation's branch may have above its `SELECT` list
    // (`DISTINCT`, `ORDER BY`, `LIMIT`) keep the columns as they are.
    match plan {
        LogicalPlan::Distinct(Distinct::All(input)) => return original(input, i),
        LogicalPlan::Sort(Sort { input, .. }) | LogicalPlan::Limit(Limit { input, .. }) => {
            return original(input, i);
        }
        _ => {}
    }
    if let LogicalPlan::Projection(p) = plan {
        let expr = match p.expr.get(i)? {
            Expr::Alias(alias) => alias.expr.as_ref(),
            other => other,
        };
        return operand(expr, p.input.schema());
    }
    let (qualifier, field) = plan.schema().qualified_field(i);
    let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
    operand(&column, plan.schema())
}

/// `plan` with each column that has a target cast to it.
fn cast_columns(plan: Arc<LogicalPlan>, targets: &[Option<DataType>]) -> Result<Arc<LogicalPlan>> {
    let exprs = plan
        .schema()
        .iter()
        .zip(targets)
        .map(|((qualifier, field), target)| {
            let column = Expr::Column(Column::new(qualifier.cloned(), field.name()));
            let expr = match target {
                Some(ty) => {
                    if field.data_type() == ty {
                        column
                    } else {
                        cast(column, ty.clone())
                    }
                }
                None => column,
            };
            expr.alias_qualified(qualifier.cloned(), field.name())
        })
        .collect();
    Ok(Arc::new(LogicalPlan::Projection(Projection::try_new(
        exprs, plan,
    )?)))
}
