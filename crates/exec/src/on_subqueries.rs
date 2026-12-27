//! `EXISTS` and correlated scalar subqueries in the `ON` of a join (#332, #751).
//!
//! The engine runs them only in a filter. For an inner join a filter keeps the
//! same rows as a condition of the `ON`, so such a condition is moved into one:
//! on the input whose columns it reads, or above the join when it reads both
//! sides.
//!
//! In a left or right join, Snowflake applies such a condition on one input to
//! that input, also to the one whose rows the join keeps, which then loses rows
//! (recorded 2026-12-26 and 27). `NOT IN` is the exception. A full join, and a
//! condition on both inputs, are `002031` there.

use datafusion::common::Column;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::utils::{conjunction, split_conjunction_owned};
use datafusion::logical_expr::{Expr, Filter, Join, JoinType, LogicalPlan, Subquery};
use datafusion::optimizer::AnalyzerRule;
use std::sync::Arc;

use crate::correlated;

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
    if join.join_type.is_outer() {
        return outer(join);
    }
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

/// A left, right or full join with its conditions on one input moved onto it.
fn outer(mut join: Join) -> Result<Transformed<LogicalPlan>> {
    let Some(condition) = join.filter.clone() else {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    };
    let (mut kept_within, mut on_left, mut on_right) = (Vec::new(), Vec::new(), Vec::new());
    for part in split_conjunction_owned(condition) {
        let Some(form) = form_of(&part) else {
            kept_within.push(part);
            continue;
        };
        let read = columns(&part)?;
        let has = |side: &LogicalPlan| {
            !is_lateral(side) && read.iter().all(|c| side.schema().has_column(c))
        };
        // One that reads no column of the join is a constant to it.
        if read.is_empty() {
            kept_within.push(part);
            continue;
        }
        let (left, right) = (has(&join.left), has(&join.right));
        let refused = match join.join_type {
            JoinType::Left | JoinType::Right => !left && !right && form == Form::Exists,
            JoinType::Full => matches!(form, Form::Exists | Form::In),
            _ => false,
        };
        if refused {
            return Err(DataFusionError::External(Box::new(
                correlated::unsupported(),
            )));
        }
        // A column that a join further in can leave NULL: `002031` for an `IN`
        // (recorded 2026-12-27), and nothing else of it is.
        let side = if left { &join.left } else { &join.right };
        if (left || right) && read.iter().any(|c| is_null_supplied(side, c)) {
            if form == Form::In && join.join_type != JoinType::Full {
                return Err(DataFusionError::External(Box::new(
                    correlated::unsupported(),
                )));
            }
            kept_within.push(part);
            continue;
        }
        // `NOT IN` on the input whose rows are kept keeps them.
        let is_kept = match join.join_type {
            JoinType::Left => left,
            JoinType::Right => right,
            _ => true,
        };
        match join.join_type {
            JoinType::Left | JoinType::Right if !(is_kept && form == Form::NotIn) && left => {
                on_left.push(part);
            }
            JoinType::Left | JoinType::Right if !(is_kept && form == Form::NotIn) && right => {
                on_right.push(part);
            }
            _ => kept_within.push(part),
        }
    }
    if on_left.is_empty() && on_right.is_empty() {
        return Ok(Transformed::no(LogicalPlan::Join(join)));
    }
    join.filter = conjunction(kept_within);
    for (side, conditions) in [(&mut join.left, on_left), (&mut join.right, on_right)] {
        if let Some(condition) = conjunction(conditions) {
            *side = Arc::new(LogicalPlan::Filter(Filter::try_new(
                condition,
                Arc::clone(side),
            )?));
        }
    }
    Ok(Transformed::yes(LogicalPlan::Join(join)))
}

/// Whether an outer join of `plan` can leave `column` NULL.
fn is_null_supplied(plan: &LogicalPlan, column: &Column) -> bool {
    match plan {
        LogicalPlan::Join(join) => {
            let (side, is_supplied) = if join.left.schema().has_column(column) {
                let types = [JoinType::Right, JoinType::Full];
                (&join.left, types.contains(&join.join_type))
            } else {
                let types = [JoinType::Left, JoinType::Full];
                (&join.right, types.contains(&join.join_type))
            };
            is_supplied || is_null_supplied(side, column)
        }
        LogicalPlan::Filter(filter) => is_null_supplied(&filter.input, column),
        _ => false,
    }
}

/// The kinds of condition with a subquery whose place in an outer join is recorded.
#[derive(Clone, Copy, PartialEq)]
enum Form {
    /// `EXISTS` and `NOT EXISTS` of a correlated query.
    Exists,
    In,
    NotIn,
    /// A comparison with a correlated scalar subquery.
    Compared,
}

fn form_of(condition: &Expr) -> Option<Form> {
    let is_correlated = |s: &Subquery| !s.outer_ref_columns.is_empty();
    match condition {
        Expr::Exists(e) if is_correlated(&e.subquery) => Some(Form::Exists),
        Expr::InSubquery(e) if e.negated => Some(Form::NotIn),
        Expr::InSubquery(_) => Some(Form::In),
        Expr::BinaryExpr(b) if b.op.supports_propagation() => {
            let scalar = [&b.left, &b.right]
                .into_iter()
                .any(|side| matches!(side.as_ref(), Expr::ScalarSubquery(s) if is_correlated(s)));
            scalar.then_some(Form::Compared)
        }
        _ => None,
    }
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
