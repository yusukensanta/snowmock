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

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchemaRef, TableReference, plan_err};
use datafusion::error::Result;
use datafusion::logical_expr::expr::{Exists, InSubquery, SetComparison};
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

    // One SELECT at a time: the rule reaches the next one on the new join.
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
    // Without a condition in it the engine's own rule does.
    let conditional = !conditions.is_empty() || has_condition(source);
    (conditional && has_one_row(source)).then_some(Parts {
        list: &projection.expr,
        conditions,
        source,
    })
}

/// Whether `plan` is an aggregate without `GROUP BY`, below a `SELECT` list that keeps its row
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

/// Whether there is a condition above the aggregate that [`has_one_row`] ends at.
fn has_condition(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Filter(_) => true,
        LogicalPlan::Projection(p) => has_condition(&p.input),
        LogicalPlan::SubqueryAlias(a) => has_condition(&a.input),
        LogicalPlan::Distinct(Distinct::All(input)) => has_condition(input),
        _ => false,
    }
}

/// Snowflake's `002031` for what it can't join (recorded 2026-12-25).
fn refused<T>() -> Result<T> {
    plan_err!("Correlated scalar subquery must be aggregated")
}

/// Fails on a subquery in `expr` that Snowflake refuses there: one that reads the row of
/// the aggregate, whose columns are `below`, and in a condition any that isn't scalar.
fn check(expr: &Expr, below: &DFSchemaRef, condition: bool) -> Result<()> {
    expr.apply(|expr| {
        let (subquery, set) = match expr {
            Expr::ScalarSubquery(subquery) => (subquery, false),
            Expr::Exists(Exists { subquery, .. })
            | Expr::InSubquery(InSubquery { subquery, .. })
            | Expr::SetComparison(SetComparison { subquery, .. }) => (subquery, true),
            _ => return Ok(TreeNodeRecursion::Continue),
        };
        let reads_row = subquery.outer_ref_columns.iter().any(|outer| {
            matches!(outer, Expr::OuterReferenceColumn(_, column) if below.has_column(column))
        });
        if reads_row || (condition && set) {
            return refused();
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(())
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

    let below = parts.source.schema();
    for condition in &parts.conditions {
        check(condition, below, true)?;
    }
    for expr in parts.list {
        check(expr, below, false)?;
    }
    let above = |expr: &Expr| above(expr.clone(), below, join.left.schema(), name);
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
/// row's columns are those of `left` there, and those of the plan have the table `name`.
///
/// # Errors
/// `002031` for a column of a query further out.
fn above(
    expr: Expr,
    below: &DFSchemaRef,
    left: &DFSchemaRef,
    name: &TableReference,
) -> Result<Expr> {
    let moved = expr.transform_up(|expr| {
        Ok(match &expr {
            Expr::Column(column) if below.has_column(column) => {
                let column = Column::new(Some(name.clone()), column.name.clone());
                Transformed::yes(Expr::Column(column))
            }
            Expr::OuterReferenceColumn(_, column) if left.has_column(column) => {
                Transformed::yes(Expr::Column(column.clone()))
            }
            Expr::OuterReferenceColumn(..) => return refused(),
            _ => Transformed::no(expr),
        })
    })?;
    Ok(moved.data)
}
