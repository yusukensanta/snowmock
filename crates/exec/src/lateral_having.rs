//! `LATERAL` over an aggregate with a condition above it.
//!
//! An aggregate without `GROUP BY` has one row for each outer row, so the engine makes a
//! left join of such a `LATERAL`. A `HAVING` then has to take rows away, but the engine
//! tests it below the join, and an outer row that it excludes came back with NULLs
//! (#475). In
//!
//! ```sql
//! SELECT t.id, x.c FROM t, LATERAL (SELECT COUNT(*) c FROM u WHERE u.id = t.id HAVING COUNT(*) > 1) x
//! ```
//!
//! Snowflake returns only the rows of `t` with more than one match (recorded 2026-12-25).
//!
//! [`LiftConditions`] leaves only the aggregate in the `LATERAL` and moves the conditions
//! and the SELECT list above the join. There an outer row without a match has the
//! aggregate's value over no rows, and the SELECT list is computed only for the rows that
//! are left.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DFSchemaRef, TableReference};
use datafusion::error::Result;
use datafusion::logical_expr::expr_rewriter::strip_outer_reference;
use datafusion::logical_expr::utils::conjunction;
use datafusion::logical_expr::{
    Distinct, Expr, Filter, Join, JoinType, LogicalPlan, Projection, Subquery, SubqueryAlias,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

/// See the module's documentation. Runs before the engine makes joins of `LATERAL`s.
#[derive(Debug)]
pub(crate) struct LiftConditions;

impl OptimizerRule for LiftConditions {
    fn name(&self) -> &'static str {
        "snowmock_lift_lateral_conditions"
    }

    // A condition further down comes up when the rule reaches the new join.
    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let LogicalPlan::Join(join) = &plan else {
            return Ok(Transformed::no(plan));
        };
        if join.join_type != JoinType::Inner || !join.on.is_empty() {
            return Ok(Transformed::no(plan));
        }
        let Some((lateral, alias)) = lateral(&join.right) else {
            return Ok(Transformed::no(plan));
        };
        let Some(parts) = parts(&lateral.subquery) else {
            return Ok(Transformed::no(plan));
        };
        let name = config.alias_generator().next("__lateral");
        lifted(join, lateral, alias, &parts, &name.into()).map(Transformed::yes)
    }
}

/// The `LATERAL` on the right of a join, and its alias.
fn lateral(right: &LogicalPlan) -> Option<(&Subquery, Option<&TableReference>)> {
    match right {
        LogicalPlan::Subquery(subquery) => Some((subquery, None)),
        LogicalPlan::SubqueryAlias(SubqueryAlias { input, alias, .. }) => match input.as_ref() {
            LogicalPlan::Subquery(subquery) => Some((subquery, Some(alias))),
            _ => None,
        },
        _ => None,
    }
}

/// A SELECT with conditions above an aggregate.
struct Parts<'a> {
    list: &'a [Expr],
    /// The lowest first.
    conditions: Vec<&'a Expr>,
    /// What they read: a plan with one row, made by an aggregate.
    source: &'a Arc<LogicalPlan>,
}

fn parts(mut plan: &Arc<LogicalPlan>) -> Option<Parts<'_>> {
    // The columns are found by name, whatever the table is called.
    while let LogicalPlan::SubqueryAlias(alias) = plan.as_ref() {
        plan = &alias.input;
    }
    let LogicalPlan::Projection(projection) = plan.as_ref() else {
        return None;
    };
    let mut source = &projection.input;
    let mut conditions = Vec::new();
    while let LogicalPlan::Filter(filter) = source.as_ref() {
        conditions.insert(0, &filter.predicate);
        source = &filter.input;
    }
    (!conditions.is_empty() && has_one_row(source)).then_some(Parts {
        list: &projection.expr,
        conditions,
        source,
    })
}

/// Whether `plan` is an aggregate without `GROUP BY`, below SELECTs that keep its row
/// unless a condition takes it away.
fn has_one_row(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Aggregate(aggregate) => aggregate.group_expr.is_empty(),
        LogicalPlan::Projection(p) => has_one_row(&p.input),
        LogicalPlan::Filter(f) => has_one_row(&f.input),
        LogicalPlan::SubqueryAlias(a) => has_one_row(&a.input),
        LogicalPlan::Distinct(Distinct::All(input)) => has_one_row(input),
        _ => false,
    }
}

fn lifted(
    join: &Join,
    lateral: &Subquery,
    alias: Option<&TableReference>,
    parts: &Parts<'_>,
    name: &TableReference,
) -> Result<LogicalPlan> {
    // An alias in between would hide the columns that the correlated conditions need.
    let mut source = parts.source;
    while let LogicalPlan::SubqueryAlias(inner) = source.as_ref() {
        source = &inner.input;
    }
    let source = Arc::clone(source);
    let reads_outer = source.exists(|plan| Ok(plan.contains_outer_reference()))?;
    let source = if reads_outer {
        Arc::new(LogicalPlan::Subquery(Subquery {
            subquery: source,
            outer_ref_columns: lateral.outer_ref_columns.clone(),
            spans: lateral.spans.clone(),
        }))
    } else {
        source
    };
    let source = SubqueryAlias::try_new(source, name.clone())?;
    let joined = Join::try_new(
        Arc::clone(&join.left),
        Arc::new(LogicalPlan::SubqueryAlias(source)),
        vec![],
        None,
        JoinType::Inner,
        join.join_constraint,
        join.null_equality,
        join.null_aware,
    )?;

    let above = |expr: &Expr| above(expr.clone(), parts.source.schema(), name);
    let conditions = parts.conditions.iter().map(|condition| above(condition));
    let conditions = conjunction(conditions.collect::<Result<Vec<_>>>()?);
    let mut plan = Arc::new(LogicalPlan::Join(joined));
    if let Some(conditions) = conditions {
        plan = Arc::new(LogicalPlan::Filter(Filter::try_new(conditions, plan)?));
    }

    // The columns of the join as it was.
    let mut columns: Vec<Expr> = join
        .left
        .schema()
        .columns()
        .into_iter()
        .map(Expr::Column)
        .collect();
    for (expr, (qualifier, field)) in parts.list.iter().zip(join.right.schema().iter()) {
        let qualifier = alias.or(qualifier).cloned();
        columns.push(above(expr)?.unalias().alias_qualified_with_metadata(
            qualifier,
            field.name(),
            Some(field.metadata().clone().into()),
        ));
    }
    let list = LogicalPlan::Projection(Projection::try_new(columns, plan)?);
    Ok(match &join.filter {
        Some(on) => LogicalPlan::Filter(Filter::try_new(on.clone(), Arc::new(list))?),
        None => list,
    })
}

/// `expr`, from above a plan with the columns `below`, as one above the join: the outer
/// row's columns are at hand there, and those of the plan have the table `name`.
fn above(expr: Expr, below: &DFSchemaRef, name: &TableReference) -> Result<Expr> {
    let renamed = expr.transform_up(|expr| {
        Ok(match &expr {
            Expr::Column(column) if below.has_column(column) => {
                let column = Column::new(Some(name.clone()), column.name.clone());
                Transformed::yes(Expr::Column(column))
            }
            _ => Transformed::no(expr),
        })
    })?;
    Ok(strip_outer_reference(renamed.data))
}
