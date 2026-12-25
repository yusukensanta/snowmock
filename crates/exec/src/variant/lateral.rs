//! Lets a `FLATTEN` read the row beside it.
//!
//! `snowmock_sql` writes `FROM t, LATERAL FLATTEN(INPUT => t.v)` as a lateral
//! subquery that unnests lists made from `t.v` ([`super::flatten`]). The
//! engine plans such a subquery, as a join whose right side refers to the
//! left one's row, but can't run it. That right side is always the same
//! chain here: projections and an unnest over a relation of one row. So
//! [`decorrelate`] puts the join's left side in the place of that one row and
//! lets every left column pass through the chain: each left row is then
//! unnested into its own rows, which is what the join meant.
//!
//! A row whose value gives no rows disappears, as from an inner join; `OUTER
//! => TRUE` makes `snowmock_flatten` give it one row of NULLs instead. Only a
//! comma, `CROSS JOIN` or `INNER JOIN … ON` is written this way; another kind
//! of join with a `FLATTEN` is refused.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, TableReference};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{Expr, Join, JoinType, LogicalPlan, LogicalPlanBuilder};
use snowmock_core::SfError;

use super::flatten::FLATTEN;

fn refused(what: &str) -> DataFusionError {
    DataFusionError::External(Box::new(SfError::not_supported(what)))
}

/// Whether an expression of `plan` or of a plan under it calls
/// `snowmock_flatten`.
fn flattens(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                found |= matches!(e, Expr::ScalarFunction(f) if f.func.name() == FLATTEN);
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}

/// The subquery of a `FLATTEN` that is the right side of a join, and the name
/// it has there.
fn flatten_side(right: &LogicalPlan) -> Result<Option<(Option<TableReference>, &LogicalPlan)>> {
    let (alias, inner) = match right {
        LogicalPlan::SubqueryAlias(alias) => (Some(alias.alias.clone()), alias.input.as_ref()),
        other => (None, other),
    };
    let LogicalPlan::Subquery(subquery) = inner else {
        return Ok(None);
    };
    if subquery.outer_ref_columns.is_empty() || !flattens(&subquery.subquery)? {
        return Ok(None);
    }
    Ok(Some((alias, subquery.subquery.as_ref())))
}

/// `expr` reading the columns of the row beside it as its own input's.
fn inner_columns(expr: Expr) -> Result<Expr> {
    expr.transform(|e| {
        Ok(match e {
            Expr::OuterReferenceColumn(_, column) => Transformed::yes(Expr::Column(column)),
            other => Transformed::no(other),
        })
    })
    .map(|t| t.data)
}

/// `chain` over `left` instead of its one row, with `left`'s columns passed
/// through. `name` is given to the columns of the chain's last projection.
fn over(
    chain: &LogicalPlan,
    left: &Arc<LogicalPlan>,
    passed: &[Column],
    name: Option<&TableReference>,
) -> Result<LogicalPlan> {
    match chain {
        LogicalPlan::EmptyRelation(empty) if empty.produce_one_row => Ok(left.as_ref().clone()),
        LogicalPlan::Projection(projection) => {
            let input = over(&projection.input, left, passed, None)?;
            let mut exprs: Vec<Expr> = passed.iter().cloned().map(Expr::Column).collect();
            for expr in &projection.expr {
                let expr = inner_columns(expr.clone())?;
                exprs.push(match name {
                    Some(name) => {
                        let column = expr.schema_name().to_string();
                        expr.unalias().alias_qualified(Some(name.clone()), column)
                    }
                    None => expr,
                });
            }
            LogicalPlanBuilder::from(input).project(exprs)?.build()
        }
        LogicalPlan::Unnest(unnest) => {
            let input = over(&unnest.input, left, passed, None)?;
            LogicalPlanBuilder::from(input)
                .unnest_columns_with_options(unnest.exec_columns.clone(), unnest.options.clone())?
                .build()
        }
        _ => Err(refused("a FLATTEN in this place")),
    }
}

fn rewrite(join: Join) -> Result<Transformed<LogicalPlan>> {
    let Some((name, chain)) = flatten_side(&join.right)? else {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    };
    if join.join_type != JoinType::Inner || !join.on.is_empty() {
        return Err(refused(
            "a FLATTEN that reads another table in a join that is not a comma, CROSS JOIN or INNER JOIN",
        ));
    }
    if !matches!(chain, LogicalPlan::Projection(_)) {
        return Err(refused("a FLATTEN in this place"));
    }
    let passed = join.left.schema().columns();
    let rows = over(chain, &join.left, &passed, name.as_ref())?;
    let plan = match join.filter {
        Some(filter) => LogicalPlanBuilder::from(rows).filter(filter)?.build()?,
        None => rows,
    };
    Ok(Transformed::yes(plan))
}

/// `plan` with each `FLATTEN` that reads the row beside it planned as an
/// unnest of that row.
pub(super) fn decorrelate(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !flattens_anywhere(&plan)? {
        return Ok(plan);
    }
    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::Join(join) => rewrite(join),
        // One that reads no other row needs no join: the engine runs it.
        LogicalPlan::Subquery(subquery)
            if subquery.outer_ref_columns.is_empty() && flattens(&subquery.subquery)? =>
        {
            Ok(Transformed::yes(Arc::unwrap_or_clone(subquery.subquery)))
        }
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

fn flattens_anywhere(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        found |= match node {
            LogicalPlan::Subquery(subquery) => flattens(&subquery.subquery)?,
            other => flattens(other)?,
        };
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}
