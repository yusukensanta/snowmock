//! A `NOT` in a filter over `= ANY` or `IN` of a subquery keeps every row for
//! which the comparison isn't `TRUE`, as Snowflake does (#1438). That is the
//! `NOT EXISTS` of the rows that match, not `NOT IN`.

use datafusion::common::tree_node::Transformed;
use datafusion::common::{Result, ScalarValue};
use datafusion::logical_expr::expr::{InSubquery, SetComparison, SetQuantifier};
use datafusion::logical_expr::{BinaryExpr, Case, Expr, Filter, LogicalPlan, Operator, lit};

/// The plan with those comparisons of every `WHERE`, `HAVING` and `QUALIFY`
/// read as `FALSE` where they are unknown.
///
/// Only under `NOT`, and `AND` and `OR` below it: `ALL`, `NOT IN`, a select
/// list and `(x = ANY …) IS NULL` keep the unknown answer (recorded
/// 2026-12-30).
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|plan| match plan {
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
