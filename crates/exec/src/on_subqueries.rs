//! `EXISTS` and correlated scalar subqueries in the `ON` of an inner join (#332).
//!
//! The engine runs them only in a filter. For an inner join a filter keeps the
//! same rows as a condition of the `ON`, so such a condition is moved into one:
//! on the input whose columns it reads, or above the join when it reads both
//! sides. An outer join keeps rows that its `ON` doesn't, so it is left as it
//! is.

use datafusion::common::Column;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::logical_expr::utils::{conjunction, split_conjunction_owned};
use datafusion::logical_expr::{Expr, Filter, JoinType, LogicalPlan, Subquery};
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

/// An inner join without the conditions that need a filter.
fn lifted(plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let LogicalPlan::Join(mut join) = plan else {
        return Ok(Transformed::no(plan));
    };
    let condition = join
        .filter
        .as_ref()
        .filter(|_| join.join_type == JoinType::Inner);
    let Some(condition) = condition else {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    };
    let mut moved = Vec::new();
    let mut within = Vec::new();
    for part in split_conjunction_owned(condition.clone()) {
        if needs_filter(&part)? {
            moved.push(part);
        } else {
            within.push(part);
        }
    }
    if moved.is_empty() {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    }
    join.filter = conjunction(within);
    let mut plan = LogicalPlan::Join(join);
    for condition in moved {
        let read = columns(&condition)?;
        plan = placed(plan, condition, &read)?;
    }
    Ok(Transformed::yes(plan))
}

/// `plan` with a filter for `condition` as far down its inner joins as the
/// columns it reads allow. A condition on one input then drops rows before the
/// join, as it did where the engine ran it, and the inputs of the joins above
/// can still be reordered.
fn placed(plan: LogicalPlan, condition: Expr, read: &[Column]) -> Result<LogicalPlan> {
    let plan = match plan {
        LogicalPlan::Join(mut join) if join.join_type == JoinType::Inner => {
            let has = |side: &LogicalPlan| {
                !is_lateral(side) && read.iter().all(|c| side.schema().has_column(c))
            };
            // A `LATERAL` reads the left side, and stays right above its join.
            let lateral = is_lateral(&join.right);
            if !lateral && has(&join.left) {
                join.left = Arc::new(placed(take(&join.left), condition, read)?);
                return Ok(LogicalPlan::Join(join));
            }
            if !lateral && has(&join.right) {
                join.right = Arc::new(placed(take(&join.right), condition, read)?);
                return Ok(LogicalPlan::Join(join));
            }
            LogicalPlan::Join(join)
        }
        plan => plan,
    };
    Ok(LogicalPlan::Filter(Filter::try_new(
        condition,
        Arc::new(plan),
    )?))
}

fn take(plan: &Arc<LogicalPlan>) -> LogicalPlan {
    plan.as_ref().clone()
}

fn is_lateral(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Subquery(_) => true,
        LogicalPlan::SubqueryAlias(alias) => is_lateral(&alias.input),
        _ => false,
    }
}

/// The columns of its join that `condition` reads, also from inside its
/// subqueries. Those of a query further out are among them, and are in no input.
fn columns(condition: &Expr) -> Result<Vec<Column>> {
    let mut columns: Vec<Column> = condition.column_refs().into_iter().cloned().collect();
    condition.apply(|expr| {
        if let Some(subquery) = subquery(expr) {
            for outer in &subquery.outer_ref_columns {
                if let Expr::OuterReferenceColumn(_, column) = outer {
                    columns.push(column.clone());
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(columns)
}

fn subquery(expr: &Expr) -> Option<&Subquery> {
    match expr {
        Expr::Exists(exists) => Some(&exists.subquery),
        Expr::InSubquery(within) => Some(&within.subquery),
        Expr::ScalarSubquery(subquery) => Some(subquery),
        _ => None,
    }
}

/// Whether `condition` has an `EXISTS`, or a correlated `IN` or scalar subquery.
fn needs_filter(condition: &Expr) -> Result<bool> {
    let mut found = false;
    condition.apply(|expr| {
        found |= matches!(expr, Expr::Exists(_))
            || subquery(expr).is_some_and(|s| !s.outer_ref_columns.is_empty());
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}
