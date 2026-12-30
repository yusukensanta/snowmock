//! `(a, b) NOT IN (query)` in a condition, as Snowflake reads it (#1448, recorded
//! 2026-12-30): it keeps a row only if the query gives no row, or if no part of
//! the row or of any row of the query is `NULL` and none matches. Standard SQL
//! compares part by part, which keeps `(NULL, 2) NOT IN ((1, 1))`.
//!
//! In a SELECT list it is left to the engine, which gives the standard's answer,
//! as Snowflake does where it runs it.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchema};
use datafusion::error::Result;
use datafusion::logical_expr::expr::InSubquery;
use datafusion::logical_expr::{
    BinaryExpr, Expr, ExprSchemable, JoinType, LogicalPlan, LogicalPlanBuilder, Operator, lit,
};

use crate::set_subqueries;

/// The parts of a tuple, or the value itself.
fn parts(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::ScalarFunction(f) if f.func.name() == "struct" => f.args.iter().collect(),
        _ => vec![expr],
    }
}

/// The columns that a query gives.
fn outputs(plan: &LogicalPlan) -> Vec<Expr> {
    plan.schema()
        .iter()
        .map(|column| Expr::Column(Column::from(column)))
        .collect()
}

fn any_nullable(values: &[&Expr], schema: &DFSchema) -> Result<bool> {
    for value in values {
        if value.nullable(schema)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_null(values: &[&Expr]) -> Option<Expr> {
    values
        .iter()
        .map(|v| (*v).clone().is_null())
        .reduce(Expr::or)
}

/// Whether `expr` holds a subquery.
fn has_query(expr: &Expr) -> bool {
    expr.exists(|e| {
        Ok(matches!(
            e,
            Expr::ScalarSubquery(_) | Expr::InSubquery(_) | Expr::Exists(_)
        ))
    })
    .unwrap_or(true)
}

/// `value NOT IN` over one column, `column` of each row of `query`.
fn absent(value: Expr, column: Expr, of: &InSubquery) -> Result<Expr> {
    let plan = LogicalPlanBuilder::from(of.subquery.subquery.as_ref().clone())
        .project([column.alias("$has_null")])?
        .build()?;
    Ok(Expr::InSubquery(InSubquery::new(
        Box::new(value),
        of.subquery.with_plan(Arc::new(plan)),
        true,
    )))
}

/// The `NOT IN`s that `e` stands for: one for each query of a correlated `UNION`
/// (#1021), since the engine takes a projection over the union no more than the
/// union itself. The conditions hold for all of them together if they hold for
/// each.
fn each_query(e: &InSubquery) -> Result<Vec<InSubquery>> {
    let mut queries = Vec::new();
    match set_subqueries::rewritten(&Expr::InSubquery(e.clone()))? {
        Some(split) => {
            split.apply(|expr| {
                if let Expr::InSubquery(one) = expr {
                    queries.push(one.clone());
                }
                Ok(TreeNodeRecursion::Continue)
            })?;
        }
        None => queries.push(e.clone()),
    }
    Ok(queries)
}

/// `(a, b) NOT IN (query)`: the engine's comparison, which is right where no
/// part is `NULL`, and a condition for each side that can hold one. Both are
/// true if the query gives no row. The comparison stays as written, so that what
/// refuses it still does.
fn tuple_not_in(e: &InSubquery, schema: &DFSchema) -> Result<Option<Expr>> {
    let values = parts(&e.expr);
    if values.len() < 2 {
        return Ok(None);
    }
    // The engine plans no subquery on the left of a second `NOT IN`.
    let check_values = !values.iter().any(|v| has_query(v)) && any_nullable(&values, schema)?;
    let mut conditions = Vec::new();
    for one in each_query(e)? {
        let query = one.subquery.subquery.as_ref();
        let results = outputs(query);
        let results: Vec<&Expr> = results.iter().collect();
        if values.len() != results.len() {
            return Ok(None);
        }
        if check_values && let Some(value_is_null) = has_null(&values) {
            // No row of the query, for a value with a `NULL` part.
            conditions.push(absent(value_is_null, lit(true), &one)?);
        }
        if any_nullable(&results, query.schema())?
            && let Some(result_is_null) = has_null(&results)
        {
            // No row of the query with a `NULL` part.
            conditions.push(absent(lit(true), result_is_null, &one)?);
        }
    }
    Ok(conditions
        .into_iter()
        .reduce(Expr::and)
        .map(|all| Expr::InSubquery(e.clone()).and(all)))
}

/// `condition` with what the module says, if anything in it needs that. Under a
/// `NOT` it stays as it is.
fn rewritten(condition: &Expr, schema: &DFSchema) -> Result<Option<Expr>> {
    Ok(match condition {
        Expr::BinaryExpr(b) if matches!(b.op, Operator::And | Operator::Or) => {
            let left = rewritten(&b.left, schema)?;
            let right = rewritten(&b.right, schema)?;
            if left.is_none() && right.is_none() {
                return Ok(None);
            }
            Some(Expr::BinaryExpr(BinaryExpr::new(
                Box::new(left.unwrap_or_else(|| b.left.as_ref().clone())),
                b.op,
                Box::new(right.unwrap_or_else(|| b.right.as_ref().clone())),
            )))
        }
        Expr::InSubquery(e) if e.negated => tuple_not_in(e, schema)?,
        _ => None,
    })
}

/// `plan` with the conditions of its filters and inner joins rewritten.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|mut node| {
        let changed = match &mut node {
            LogicalPlan::Filter(filter) => {
                match rewritten(&filter.predicate, filter.input.schema())? {
                    Some(new) => {
                        filter.predicate = new;
                        true
                    }
                    None => false,
                }
            }
            LogicalPlan::Join(join) if join.join_type == JoinType::Inner => {
                let mut both = join.left.schema().as_ref().clone();
                both.merge(join.right.schema());
                match &join.filter {
                    Some(filter) => match rewritten(filter, &both)? {
                        Some(new) => {
                            join.filter = Some(new);
                            true
                        }
                        None => false,
                    },
                    None => false,
                }
            }
            _ => false,
        };
        Ok(Transformed::new_transformed(node, changed))
    })
    .map(|t| t.data)
}
