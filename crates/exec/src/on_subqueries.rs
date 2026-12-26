//! `EXISTS` and correlated scalar subqueries in the `ON` of an inner join (#332).
//!
//! The engine runs them only in a filter. For an inner join a condition of the
//! `ON` and a filter above the join keep the same rows, so such a condition is
//! moved there. An outer join keeps rows that its `ON` doesn't, so it is left
//! as it is.

use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::utils::{conjunction, split_conjunction_owned};
use datafusion::logical_expr::{Expr, Filter, Join, JoinType, LogicalPlan};
use datafusion::optimizer::AnalyzerRule;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct Rule;

impl AnalyzerRule for Rule {
    fn name(&self) -> &'static str {
        "snowmock_on_subqueries"
    }

    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(lifted).map(|t| t.data)
    }
}

/// An inner join without the conditions that need a filter, below a filter
/// with them.
fn lifted(plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    match plan {
        LogicalPlan::Join(join) if join.join_type == JoinType::Inner => split(join),
        plan => Ok(Transformed::no(plan)),
    }
}

fn split(mut join: Join) -> Result<Transformed<LogicalPlan>> {
    let Some(condition) = &join.filter else {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    };
    let mut above = Vec::new();
    let mut within = Vec::new();
    for part in split_conjunction_owned(condition.clone()) {
        if needs_filter(&part)? {
            above.push(part);
        } else {
            within.push(part);
        }
    }
    let Some(above) = conjunction(above) else {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    };
    join.filter = conjunction(within);
    let filter = Filter::try_new(above, Arc::new(LogicalPlan::Join(join)))?;
    Ok(Transformed::yes(LogicalPlan::Filter(filter)))
}

fn needs_filter(condition: &Expr) -> Result<bool> {
    let mut found = false;
    condition.apply(|expr| {
        found |= match expr {
            Expr::Exists(_) => true,
            Expr::ScalarSubquery(subquery) => !subquery.outer_ref_columns.is_empty(),
            _ => false,
        };
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}
