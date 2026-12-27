//! Correlated subqueries with an inner subquery in `FROM`.
//!
//! `snowmock-sql` gives such a subquery a hidden alias, which keeps the names
//! inside it from the query around it (#362). The engine can't always move a
//! correlated condition out through an alias: of
//! `LATERAL (SELECT k FROM (SELECT MAX(y) k FROM b WHERE b.id = a.id))` it
//! made a join on `b.id`, which the alias hides, and failed.
//!
//! The names are resolved when the plan is made, so by then a projection that
//! gives the columns the alias's name does the same. The engine adds the
//! columns it needs to a projection.
//!
//! In a `LATERAL` this goes for an alias that someone wrote too, and for the
//! name of a `WITH` query (#616). Elsewhere those stay: the engine runs some
//! queries with them that it refuses without.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, Result};
use datafusion::logical_expr::{Expr, LogicalPlan, Projection, SubqueryAlias};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

/// Makes a projection of each hidden alias above a correlated condition, and
/// in a `LATERAL` of each alias above one. It
/// has to run before the engine's rules that decorrelate.
#[derive(Debug)]
pub(crate) struct ProjectHiddenAliases;

impl OptimizerRule for ProjectHiddenAliases {
    fn name(&self) -> &'static str {
        "snowmock_project_hidden_aliases"
    }

    // The engine calls the rule on the nodes of nested subqueries too.
    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        if let LogicalPlan::SubqueryAlias(alias) = &plan
            && snowmock_sql::is_hidden_alias(alias.alias.table())
        {
            return projected(alias, plan.clone());
        }
        // A `LATERAL` is a child of its join. A query in an expression is no
        // child of a node, though the rule is called on it as one too.
        plan.map_children(|child| {
            let LogicalPlan::Subquery(lateral) = &child else {
                return Ok(Transformed::no(child));
            };
            let inner = Arc::unwrap_or_clone(Arc::clone(&lateral.subquery));
            let inner = inner.transform_down(|node| match &node {
                LogicalPlan::SubqueryAlias(alias) => projected(alias, node.clone()),
                _ => Ok(Transformed::no(node)),
            })?;
            Ok(if inner.transformed {
                let inner = lateral.with_plan(Arc::new(inner.data));
                Transformed::yes(LogicalPlan::Subquery(inner))
            } else {
                Transformed::no(child)
            })
        })
    }
}

/// `plan`, which is `aliased`, as a projection with the same names, if a
/// condition below reads the outer row.
fn projected(aliased: &SubqueryAlias, plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    let SubqueryAlias { input, alias, .. } = aliased;
    if !is_correlated(input)? {
        return Ok(Transformed::no(plan));
    }
    let columns = input
        .schema()
        .iter()
        .map(|(qualifier, field)| {
            Expr::Column(Column::new(qualifier.cloned(), field.name()))
                .alias_qualified(Some(alias.clone()), field.name())
        })
        .collect();
    let projection = Projection::try_new(columns, Arc::clone(input))?;
    Ok(Transformed::yes(LogicalPlan::Projection(projection)))
}

/// Whether a node of `plan` reads a column from outside it. A `LATERAL` inside
/// is one of its own.
fn is_correlated(plan: &LogicalPlan) -> Result<bool> {
    let mut found = false;
    plan.apply(|node| {
        if matches!(node, LogicalPlan::Subquery(_)) {
            return Ok(TreeNodeRecursion::Jump);
        }
        found = node.contains_outer_reference();
        Ok(if found {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })?;
    Ok(found)
}
