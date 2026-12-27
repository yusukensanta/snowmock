//! Plans without the engine's functional dependencies.
//!
//! The engine records in a plan's schema which columns determine others, and
//! drops work it takes to be done: keys of a `GROUP BY` or `ORDER BY` that another
//! key determines, a `DISTINCT` or an outer join over a key. The only such keys here
//! are those of a `GROUP BY` or `DISTINCT` in a subquery, as no table declares one.
//! A join keeps its inputs' keys, and an aggregate over the join then takes each
//! of them to determine all its columns, when it determines only those of its own
//! input. In
//!
//! ```sql
//! SELECT DISTINCT i3 FROM (SELECT DISTINCT a.x, t.id i3 FROM a, (SELECT DISTINCT id FROM b) t) q
//! ```
//!
//! it took `i3` for a key of `q`, and left the outer `DISTINCT` out (#388). A second
//! key after `ORDER BY i3` was ignored, a window ordered by `i3` had no ties, and a
//! left join on it lost its repeated rows.
//!
//! [`Planner`] takes the dependencies off each relation in `FROM`, since the engine's
//! planner reads them for a window's frame and adds what they determine to a `GROUP BY`,
//! and [`WithoutKeys`] off the plans that the optimizer rules reading them get. At worst
//! such a rule leaves work in a plan that wasn't needed. The engine also reads them to
//! accept a correlated scalar subquery without an aggregate, which
//! [`crate::scalar_subqueries`] refuses before that.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DFSchemaRef, FunctionalDependencies};
use datafusion::error::Result;
use datafusion::logical_expr::planner::{
    PlannedRelation, RelationPlanner, RelationPlannerContext, RelationPlanning,
};
use datafusion::logical_expr::{Distinct, LogicalPlan};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use datafusion::sql::sqlparser::ast::TableFactor;

/// The engine's rules that read functional dependencies.
const READERS: [&str; 4] = [
    "replace_distinct_aggregate",
    "eliminate_join",
    "eliminate_duplicated_expr",
    "optimize_projections",
];

/// `rules` with [`WithoutKeys`] around each one that reads functional dependencies.
pub(crate) fn optimizer_rules(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    for rule in &mut rules {
        if READERS.contains(&rule.name()) {
            *rule = Arc::new(WithoutKeys(Arc::clone(rule)));
        }
    }
    rules
}

/// A rule that sees no functional dependencies.
///
/// The engine computes a schema again when a rule changes a node below it, so they
/// come back while a rule works its way up. This takes them off just before the rule
/// reads them.
#[derive(Debug)]
struct WithoutKeys(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for WithoutKeys {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn apply_order(&self) -> Option<ApplyOrder> {
        self.0.apply_order()
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let plan = if self.0.apply_order().is_none() {
            // The rule goes through the whole plan itself.
            plan.transform_down_with_subqueries(|plan| Ok(forget(plan)))?
                .data
        } else {
            plan.map_children(forget_output)?.data
        };
        self.0.rewrite(plan, config)
    }
}

/// `plan` without functional dependencies between its columns.
pub(crate) fn forget_output(plan: LogicalPlan) -> Result<Transformed<LogicalPlan>> {
    plan.transform_down(|mut plan| {
        let last = own_schema(&mut plan).is_some();
        let plan = forget(plan);
        Ok(if last {
            Transformed::new(plan.data, plan.transformed, TreeNodeRecursion::Jump)
        } else {
            plan
        })
    })
}

/// `plan` without functional dependencies in the schema it holds, if it holds one.
fn forget(mut plan: LogicalPlan) -> Transformed<LogicalPlan> {
    let mut changed = false;
    if let Some(schema) = own_schema(&mut plan)
        && !schema.functional_dependencies().is_empty()
        && let Ok(bare) = schema
            .as_ref()
            .clone()
            .with_functional_dependencies(FunctionalDependencies::empty())
    {
        *schema = Arc::new(bare);
        changed = true;
    }
    Transformed::new_transformed(plan, changed)
}

/// The schema that `plan` holds itself. The other nodes give their input's.
fn own_schema(plan: &mut LogicalPlan) -> Option<&mut DFSchemaRef> {
    match plan {
        LogicalPlan::Projection(p) => Some(&mut p.schema),
        LogicalPlan::Window(w) => Some(&mut w.schema),
        LogicalPlan::Aggregate(a) => Some(&mut a.schema),
        LogicalPlan::SubqueryAlias(a) => Some(&mut a.schema),
        LogicalPlan::Join(j) => Some(&mut j.schema),
        LogicalPlan::Union(u) => Some(&mut u.schema),
        LogicalPlan::Unnest(u) => Some(&mut u.schema),
        LogicalPlan::RecursiveQuery(q) => Some(&mut q.schema),
        LogicalPlan::EmptyRelation(e) => Some(&mut e.schema),
        LogicalPlan::TableScan(t) => Some(&mut t.projected_schema),
        LogicalPlan::Distinct(Distinct::On(d)) => Some(&mut d.schema),
        _ => None,
    }
}

/// Plans subqueries and CTEs in `FROM` without functional dependencies.
#[derive(Debug)]
pub(crate) struct Planner;

impl RelationPlanner for Planner {
    fn plan_relation(
        &self,
        relation: TableFactor,
        context: &mut dyn RelationPlannerContext,
    ) -> Result<RelationPlanning> {
        // Without the alias the relation comes back here, and is left to the engine.
        // The engine gives the plan its alias afterwards.
        let (plan, alias) = match relation {
            TableFactor::Derived {
                lateral,
                subquery,
                alias: Some(alias),
                sample,
            } => {
                let bare = TableFactor::Derived {
                    lateral,
                    subquery,
                    alias: None,
                    sample,
                };
                (context.plan(bare)?, Some(alias))
            }
            TableFactor::Table {
                name,
                alias,
                args: None,
                with_hints,
                version,
                with_ordinality,
                partitions,
                json_path,
                sample,
                index_hints,
            } => {
                let table = context.object_name_to_table_reference(name.clone())?;
                let Some(cte) = context.get_cte(&table) else {
                    return Ok(RelationPlanning::Original(Box::new(TableFactor::Table {
                        name,
                        alias,
                        args: None,
                        with_hints,
                        version,
                        with_ordinality,
                        partitions,
                        json_path,
                        sample,
                        index_hints,
                    })));
                };
                (cte.clone(), alias)
            }
            other => return Ok(RelationPlanning::Original(Box::new(other))),
        };
        let plan = forget_output(plan)?.data;
        Ok(RelationPlanning::Planned(Box::new(PlannedRelation::new(
            plan, alias,
        ))))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::READERS;
    use crate::tests::empty_context;

    /// A renamed rule of the engine would read the keys again.
    #[test]
    fn the_engine_has_the_rules_by_these_names() {
        let rules = datafusion::optimizer::Optimizer::new().rules;
        for name in READERS {
            assert!(rules.iter().any(|rule| rule.name() == name), "{name}");
        }
    }

    /// The operators a plan needs stay in it, whatever keys its subqueries have.
    #[tokio::test]
    async fn no_operator_is_left_out_over_a_joined_key() {
        let ctx = empty_context();
        let q = "(select a.x, t.id i3 from (values (1), (2)) a(x), \
                 (select distinct id from (values (1), (3)) b(id)) t group by 1, 2) q";
        for (sql, node) in [
            (
                format!("select distinct i3 from {q}"),
                "Aggregate: groupBy=[[q.i3]]",
            ),
            (
                format!("select * from {q} order by i3, x"),
                "Sort: q.i3 ASC NULLS LAST, q.x ASC NULLS LAST",
            ),
            (
                format!("select c.y from (values (1)) c(y) left join {q} on q.i3 = c.y"),
                "Left Join: ",
            ),
            (
                format!("select count(*) over (order by i3) from {q}"),
                "RANGE BETWEEN",
            ),
            (
                format!("with r as (select * from {q}) select count(*) over (order by i3) from r"),
                "RANGE BETWEEN",
            ),
        ] {
            let plan = ctx.sql(&sql).await.unwrap().into_optimized_plan().unwrap();
            let plan = plan.display_indent().to_string();
            assert!(plan.contains(node), "{sql}\n{plan}");
        }
    }
}
