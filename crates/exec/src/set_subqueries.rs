//! `EXISTS` and `IN` over a query with an `ORDER BY` or a `UNION` that reads the outer
//! row (#1021). The engine turns neither into a join.
//!
//! The order of the rows changes nothing for them, so it is dropped. A `UNION`, with
//! `ALL` or without, has a row when one of its queries has, so [`SplitUnions`] asks each
//! of them: `EXISTS (a UNION b)` is `EXISTS a OR EXISTS b`, and likewise `IN`.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Exists, InSubquery};
use datafusion::logical_expr::utils::{conjunction, disjunction};
use datafusion::logical_expr::{Distinct, Expr, LogicalPlan, Projection, Subquery};
use datafusion::optimizer::OptimizerConfig;
use datafusion::optimizer::optimizer::{ApplyOrder, OptimizerRule};

/// Rewrites what the module says.
#[derive(Debug, Default)]
pub(crate) struct SplitUnions;

impl OptimizerRule for SplitUnions {
    fn name(&self) -> &'static str {
        "snowmock_split_unions"
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        plan.map_expressions(|expr| {
            expr.transform_up(|expr| {
                Ok(match rewritten(&expr)? {
                    Some(new) => Transformed::yes(new),
                    None => Transformed::no(expr),
                })
            })
        })
    }
}

/// `expr` without the order and the `UNION` of its query, if it has one of them.
pub(crate) fn rewritten(expr: &Expr) -> Result<Option<Expr>> {
    let (query, exists) = match expr {
        Expr::Exists(e) => (&e.subquery, true),
        Expr::InSubquery(e) => (&e.subquery, false),
        _ => return Ok(None),
    };
    if query.outer_ref_columns.is_empty() {
        return Ok(None);
    }
    let ordered = without_order(&query.subquery)?;
    let plan = ordered.as_ref().unwrap_or(&query.subquery);
    let mut branches = Vec::new();
    if !union_branches(plan, exists, &mut branches) {
        if ordered.is_none() {
            return Ok(None);
        }
        branches = vec![Arc::new(plan.clone())];
    }
    let negated = match expr {
        Expr::Exists(e) => e.negated,
        Expr::InSubquery(e) => e.negated,
        _ => false,
    };
    let mut unordered = Vec::with_capacity(branches.len());
    for branch in branches {
        // A query in parentheses can have an order of its own.
        unordered.push(without_order(&branch)?.map_or(branch, Arc::new));
    }
    let each = unordered.into_iter().map(|branch| {
        let subquery = Subquery {
            outer_ref_columns: branch.all_out_ref_exprs(),
            subquery: branch,
            spans: query.spans.clone(),
        };
        match expr {
            Expr::InSubquery(e) => {
                Expr::InSubquery(InSubquery::new(e.expr.clone(), subquery, negated))
            }
            _ => Expr::Exists(Exists::new(subquery, negated)),
        }
    });
    // `NOT EXISTS` and `NOT IN` have to hold for each of them.
    Ok(if negated {
        conjunction(each)
    } else {
        disjunction(each)
    })
}

/// `plan` without the `ORDER BY` above its rows, if it has one.
fn without_order(plan: &LogicalPlan) -> Result<Option<LogicalPlan>> {
    Ok(match plan {
        LogicalPlan::Sort(sort) if sort.fetch.is_none() => {
            let inner = without_order(&sort.input)?;
            Some(inner.unwrap_or_else(|| sort.input.as_ref().clone()))
        }
        LogicalPlan::Projection(p) => match without_order(&p.input)? {
            Some(input) => Some(LogicalPlan::Projection(Projection::try_new(
                p.expr.clone(),
                Arc::new(input),
            )?)),
            None => None,
        },
        _ => None,
    })
}

/// Whether `projection` gives the columns of its input as they are.
fn keeps_columns(projection: &Projection) -> bool {
    let input = projection.input.schema();
    projection.expr.len() == input.fields().len()
        && projection.expr.iter().enumerate().all(|(at, expr)| {
            let mut expr = expr;
            while let Expr::Alias(alias) = expr {
                expr = &alias.expr;
            }
            matches!(expr, Expr::Column(c) if input.maybe_index_of_column(c) == Some(at))
        })
}

/// Adds the queries of the `UNION` that `plan` is to `branches`, and says whether it
/// is one. For an `EXISTS` the columns of the rows don't matter.
pub(crate) fn union_branches(
    plan: &LogicalPlan,
    exists: bool,
    branches: &mut Vec<Arc<LogicalPlan>>,
) -> bool {
    match plan {
        LogicalPlan::Union(union) => {
            for input in &union.inputs {
                if !union_branches(input, exists, branches) {
                    branches.push(Arc::clone(input));
                }
            }
            true
        }
        LogicalPlan::Distinct(Distinct::All(input)) => union_branches(input, exists, branches),
        LogicalPlan::Sort(s) if s.fetch.is_none() => union_branches(&s.input, exists, branches),
        // What the engine makes of a `DISTINCT` before this.
        LogicalPlan::Aggregate(a) if a.aggr_expr.is_empty() && !a.group_expr.is_empty() => {
            union_branches(&a.input, exists, branches)
        }
        LogicalPlan::SubqueryAlias(a) if exists => union_branches(&a.input, exists, branches),
        // For an `IN` only one that keeps the columns, as around a `UNION` in a `UNION`.
        LogicalPlan::Projection(p) if exists || keeps_columns(p) => {
            union_branches(&p.input, exists, branches)
        }
        _ => false,
    }
}
