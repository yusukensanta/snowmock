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
use datafusion::logical_expr::{Expr, Join, JoinType, LogicalPlan, LogicalPlanBuilder, Subquery};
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

/// The lateral subquery that is one side of a join, and the name it has
/// there.
fn subquery_of(side: &LogicalPlan) -> Option<(Option<TableReference>, &Subquery)> {
    let (alias, inner) = match side {
        LogicalPlan::SubqueryAlias(alias) => (Some(alias.alias.clone()), alias.input.as_ref()),
        other => (None, other),
    };
    match inner {
        LogicalPlan::Subquery(subquery) => Some((alias, subquery)),
        _ => None,
    }
}

/// The subquery of a `FLATTEN` that is the right side of a join, and the name
/// it has there.
fn flatten_side(right: &LogicalPlan) -> Result<Option<(Option<TableReference>, &LogicalPlan)>> {
    let Some((alias, subquery)) = subquery_of(right) else {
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

/// `t, LATERAL FLATTEN(…) f JOIN u ON …` joins `f` with `u` first, and that
/// with `t`. Inner joins can be taken in any order, so `join` becomes
/// `(t, f) JOIN u`, where `f` is beside the row it reads.
fn rotated(join: &Join) -> Result<Option<LogicalPlan>> {
    let LogicalPlan::Join(inner) = join.right.as_ref() else {
        return Ok(None);
    };
    let plain = join.join_type == JoinType::Inner && join.on.is_empty();
    if !plain || inner.join_type != JoinType::Inner || flatten_side(&inner.left)?.is_none() {
        return Ok(None);
    }
    let beside = LogicalPlanBuilder::from(join.left.as_ref().clone())
        .cross_join(inner.left.as_ref().clone())?
        .build()?;
    let LogicalPlan::Join(beside) = beside else {
        return Ok(None);
    };
    let beside = rewrite(beside)?.data;
    let mut conditions: Vec<Expr> = inner
        .on
        .iter()
        .map(|(l, r)| l.clone().eq(r.clone()))
        .collect();
    conditions.extend(inner.filter.clone());
    conditions.extend(join.filter.clone());
    let builder = LogicalPlanBuilder::from(beside);
    let joined = if conditions.is_empty() {
        builder.cross_join(inner.right.as_ref().clone())?
    } else {
        builder.join_on(inner.right.as_ref().clone(), JoinType::Inner, conditions)?
    };
    joined.build().map(Some)
}

const PLACE: &str =
    "a FLATTEN that reads a table which is not beside it in a comma, CROSS JOIN or INNER JOIN";

fn rewrite(join: Join) -> Result<Transformed<LogicalPlan>> {
    let Some((name, chain)) = flatten_side(&join.right)? else {
        return Ok(match rotated(&join)? {
            Some(plan) => Transformed::yes(plan),
            None => Transformed::no(LogicalPlan::Join(join)),
        });
    };
    if join.join_type != JoinType::Inner || !join.on.is_empty() {
        return Err(refused(PLACE));
    }
    // Every row it reads must be the one beside it.
    if let Some((_, subquery)) = subquery_of(&join.right) {
        let left = join.left.schema();
        let beside = subquery.outer_ref_columns.iter().all(|e| match e {
            Expr::OuterReferenceColumn(_, column) => left.has_column(column),
            _ => false,
        });
        if !beside {
            return Err(refused(PLACE));
        }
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
    let plan = plan
        .transform_up_with_subqueries(|node| match node {
            LogicalPlan::Join(join) => rewrite(join),
            other => Ok(Transformed::no(other)),
        })?
        .data;
    // What is left reads a row that is not beside it in a join.
    plan.apply_with_subqueries(|node| match node {
        LogicalPlan::Subquery(subquery)
            if !subquery.outer_ref_columns.is_empty() && flattens(&subquery.subquery)? =>
        {
            Err(refused(PLACE))
        }
        _ => Ok(TreeNodeRecursion::Continue),
    })?;
    Ok(plan)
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
