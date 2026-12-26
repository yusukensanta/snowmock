//! An aggregate of a column beside one of its cast (#644).
//!
//! The engine names an expression without the casts in it, so it took
//! `AVG(i)` and `AVG(i::FLOAT)` for two columns of one name and refused the
//! statement. [`Planner`] names an argument that reads a column through a cast with
//! its casts.

use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::Expr;
use datafusion::logical_expr::planner::{
    ExprPlanner, PlannerResult, RawAggregateExpr, RawWindowExpr,
};

#[derive(Debug)]
pub(crate) struct Planner;

fn name(args: &mut [Expr]) -> Result<()> {
    for arg in args {
        let mut casts = false;
        arg.apply(|e| {
            casts |= matches!(e, Expr::Cast(_) | Expr::TryCast(_));
            Ok(if casts {
                TreeNodeRecursion::Stop
            } else {
                TreeNodeRecursion::Continue
            })
        })?;
        // A constant has to stay one, as a percentile or a delimiter does.
        if casts && !arg.column_refs().is_empty() {
            // The engine's name, which tells subqueries apart, and the text, which
            // has the casts but shows every subquery alike.
            let named = format!("{} {arg}", arg.schema_name());
            *arg = std::mem::take(arg).alias(named);
        }
    }
    Ok(())
}

impl ExprPlanner for Planner {
    fn plan_aggregate(
        &self,
        mut expr: RawAggregateExpr,
    ) -> Result<PlannerResult<RawAggregateExpr>> {
        // The argument of `GROUPING` is a key, which it has to be as written.
        if expr.func.name() != "grouping" {
            name(&mut expr.args)?;
        }
        Ok(PlannerResult::Original(expr))
    }

    fn plan_window(&self, mut expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        name(&mut expr.args)?;
        Ok(PlannerResult::Original(expr))
    }
}
