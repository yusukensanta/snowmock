//! `x op ALL (SELECT MAX(…) …)` that reads the outer row is
//! `x op (SELECT MAX(…) …)`: an aggregate without `GROUP BY` has one row
//! whatever the rows are, a `NULL` over none (#1424).
//!
//! The engine makes an `EXISTS` of `ALL` and joins it by the outer row, which
//! groups the aggregate and loses the row over none. It already gives a scalar
//! subquery that row. Recorded on Snowflake 2026-12-30, which compares the
//! same way; `ANY` is left as it is, since it doesn't tell the two apart.

use datafusion::common::Result;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::logical_expr::expr::{SetComparison, SetQuantifier};
use datafusion::logical_expr::expr_rewriter::NamePreserver;
use datafusion::logical_expr::{BinaryExpr, Expr, LogicalPlan};

/// The plan with those comparisons made with a scalar subquery.
pub(crate) fn rewrite(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up_with_subqueries(|plan| {
        let names = NamePreserver::new(&plan);
        let changed = plan.map_expressions(|expr| {
            let name = names.save(&expr);
            expr.transform_up(|e| Ok(compared(e)))
                .map(|t| t.update_data(|e| name.restore(e)))
        })?;
        changed.map_data(LogicalPlan::recompute_schema)
    })
    .map(|t| t.data)
}

fn compared(expr: Expr) -> Transformed<Expr> {
    match expr {
        Expr::SetComparison(SetComparison {
            expr,
            subquery,
            op,
            quantifier: SetQuantifier::All,
        }) if !subquery.outer_ref_columns.is_empty()
            && subquery.subquery.schema().fields().len() == 1
            && null_over_no_rows(&subquery.subquery) =>
        {
            Transformed::yes(Expr::BinaryExpr(BinaryExpr::new(
                expr,
                op,
                Box::new(Expr::ScalarSubquery(subquery)),
            )))
        }
        other => Transformed::no(other),
    }
}

/// Whether the plan is an aggregate without `GROUP BY` whose value over no rows
/// is `NULL`, under nothing that can take its row away or change that. Snowflake
/// answers `COUNT`, and a `COALESCE` over another, by the operator, so those
/// stay as they are. `ARRAY_AGG` and others would get `NULL` from the engine.
fn null_over_no_rows(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Projection(p) => p.expr.iter().all(keeps_null) && null_over_no_rows(&p.input),
        LogicalPlan::SubqueryAlias(a) => null_over_no_rows(&a.input),
        LogicalPlan::Aggregate(a) => {
            a.group_expr.is_empty() && a.aggr_expr.iter().all(is_null_over_no_rows)
        }
        _ => false,
    }
}

/// Whether `expr` of a column is that column, under a name or a cast. A function,
/// which arithmetic is here too, may give a value for a `NULL`.
fn keeps_null(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) => true,
        Expr::Alias(a) => keeps_null(&a.expr),
        Expr::Cast(c) => keeps_null(&c.expr),
        _ => false,
    }
}

fn is_null_over_no_rows(expr: &Expr) -> bool {
    match expr {
        Expr::Alias(a) => is_null_over_no_rows(&a.expr),
        Expr::AggregateFunction(f) => matches!(f.func.name(), "max" | "min" | "sum" | "avg"),
        _ => false,
    }
}
