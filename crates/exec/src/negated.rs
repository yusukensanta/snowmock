//! A `NOT` in a filter over `= ANY` or `IN` of a subquery keeps every row for
//! which the comparison isn't `TRUE`, as Snowflake does (#1438). That is the
//! `NOT EXISTS` of the rows that match, not `NOT IN`.
//!
//! And `NULL op ALL (…)` over literal `VALUES` without a `NULL` is `FALSE` on
//! Snowflake, not unknown, so a `NOT` over it keeps the row (#1449).

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Result, ScalarValue};
use datafusion::logical_expr::expr::{InSubquery, SetComparison, SetQuantifier};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{BinaryExpr, Case, Expr, Filter, LogicalPlan, Operator, lit};

/// The plan with those comparisons of every `WHERE`, `HAVING` and `QUALIFY`
/// read as `FALSE` where they are unknown.
///
/// Only under `NOT`, and `AND` and `OR` below it: `ALL`, `NOT IN`, a select
/// list and `(x = ANY …) IS NULL` keep the unknown answer (recorded
/// 2026-12-30).
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|plan| match of_literals(plan)? {
        LogicalPlan::Filter(filter) => {
            let predicate = two_valued(filter.predicate.clone(), false);
            if predicate == filter.predicate {
                return Ok(Transformed::no(LogicalPlan::Filter(filter)));
            }
            Filter::try_new(predicate, filter.input)
                .map(|f| Transformed::yes(LogicalPlan::Filter(f)))
        }
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

/// `plan` with each `ALL` over a set of literals, in a filter or a SELECT list,
/// `FALSE` where its left side is `NULL`.
fn of_literals(plan: LogicalPlan) -> Result<LogicalPlan> {
    if !matches!(plan, LogicalPlan::Filter(_) | LogicalPlan::Projection(_)) {
        return Ok(plan);
    }
    let names = NamePreserver::new(&plan);
    plan.map_expressions(|expr| {
        let name = names.save(&expr);
        let changed = expr.transform_up(|e| {
            let Expr::SetComparison(s) = &e else {
                return Ok(Transformed::no(e));
            };
            // A constant `NULL` stays unknown, as under `= ANY`.
            if s.quantifier != SetQuantifier::All
                || s.expr.column_refs().is_empty()
                || s.expr.is_volatile()
                || !s.subquery.outer_ref_columns.is_empty()
                || !literals_without_null(&s.subquery.subquery, 0)
            {
                return Ok(Transformed::no(e));
            }
            let left = s.expr.as_ref().clone();
            Ok(Transformed::yes(Expr::Case(Case::new(
                None,
                vec![(Box::new(left.is_null()), Box::new(lit(false)))],
                Some(Box::new(e)),
            ))))
        })?;
        Ok(changed.update_data(|e| name.restore(e)))
    })?
    .data
    .recompute_schema()
}

/// Whether column `at` of `plan` is that of a `VALUES` of two rows or more, all
/// of them literals and none `NULL`.
fn literals_without_null(plan: &LogicalPlan, at: usize) -> bool {
    match plan {
        LogicalPlan::Values(v) => {
            v.values.len() > 1
                && v.values.iter().all(|row| {
                    let mut cell = row.get(at);
                    while let Some(Expr::Cast(c)) = cell {
                        cell = Some(&c.expr);
                    }
                    matches!(cell, Some(Expr::Literal(value, _)) if !value.is_null())
                })
        }
        LogicalPlan::SubqueryAlias(a) => literals_without_null(&a.input, at),
        LogicalPlan::Projection(p) => {
            let mut expr = p.expr.get(at);
            while let Some(Expr::Alias(a)) = expr {
                expr = Some(&a.expr);
            }
            let Some(Expr::Column(c)) = expr else {
                return false;
            };
            p.input
                .schema()
                .index_of_column(c)
                .is_ok_and(|at| literals_without_null(&p.input, at))
        }
        _ => false,
    }
}

fn two_valued(expr: Expr, negated: bool) -> Expr {
    match expr {
        Expr::Not(inner) => Expr::Not(Box::new(two_valued(*inner, true))),
        Expr::BinaryExpr(BinaryExpr {
            left,
            op: op @ (Operator::And | Operator::Or),
            right,
        }) => Expr::BinaryExpr(BinaryExpr::new(
            Box::new(two_valued(*left, negated)),
            op,
            Box::new(two_valued(*right, negated)),
        )),
        e if negated && of_many_rows(&e) => whether_true(e),
        other => other,
    }
}

/// `e IS TRUE`, but unknown where its left side is a constant `NULL`, which
/// Snowflake keeps as unknown (recorded 2026-12-30).
fn whether_true(e: Expr) -> Expr {
    let left = match &e {
        Expr::InSubquery(s) => &s.expr,
        Expr::SetComparison(s) => &s.expr,
        _ => return e,
    };
    if !left.column_refs().is_empty() || left.contains_outer() || left.is_volatile() {
        return Expr::IsTrue(Box::new(e));
    }
    let unknown = lit(ScalarValue::Boolean(None));
    Expr::Case(Case::new(
        None,
        vec![(Box::new(left.as_ref().clone().is_null()), Box::new(unknown))],
        Some(Box::new(Expr::IsTrue(Box::new(e)))),
    ))
}

/// Whether this is `= ANY` or `IN` of a subquery that reads as a set.
fn of_many_rows(expr: &Expr) -> bool {
    let (Expr::InSubquery(InSubquery {
        subquery,
        negated: false,
        ..
    })
    | Expr::SetComparison(SetComparison {
        subquery,
        quantifier: SetQuantifier::Any,
        ..
    })) = expr
    else {
        return false;
    };
    // Snowflake compares with a subquery that can only give one row as with
    // a value (recorded 2026-12-30).
    !(subquery.outer_ref_columns.is_empty() && one_row(&subquery.subquery))
}

/// Whether the plan gives at most one row whatever the tables hold.
fn one_row(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Aggregate(a) => a.group_expr.is_empty(),
        LogicalPlan::EmptyRelation(_) => true,
        LogicalPlan::Values(v) => v.values.len() <= 1,
        LogicalPlan::Projection(_)
        | LogicalPlan::Filter(_)
        | LogicalPlan::Sort(_)
        | LogicalPlan::Limit(_)
        | LogicalPlan::Distinct(_)
        | LogicalPlan::SubqueryAlias(_) => match plan.inputs().as_slice() {
            [input] => one_row(input),
            _ => false,
        },
        _ => false,
    }
}
