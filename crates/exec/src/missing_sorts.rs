//! Sorts where the engine's own plan doesn't have an order it needs.
//!
//! The engine leaves out a sort, or a column of one, when it knows that the rows are
//! in order without it, and refuses to run a plan in which it can't show that every
//! operator has the order it needs. For a `UNION ALL` the two don't agree. Take
//! branches of which one has `q = 3` and the other `id = q`, sorted by `q, k, id`:
//! each branch is in order, but the union's properties hold only what both give in
//! the same form, `q, k`, and the statement fails. Which statements fail depends on
//! the form of the plan, also on whether a conversion is computed once below a filter
//! or stays in it ([`crate::guard`]).
//!
//! So the last rule, [`AddMissingSorts`], sorts the input of each operator that lacks
//! its order. A plan the engine accepts stays as it is.

use std::sync::Arc;

use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode};
use datafusion::error::Result;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_optimizer::sanity_checker::input_requirements_hold;
use datafusion::physical_plan::execution_plan::replace_children_if_necessary;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::{ExecutionPlan, ExecutionPlanProperties};

/// See the module's documentation.
#[derive(Debug)]
pub(crate) struct AddMissingSorts;

impl PhysicalOptimizerRule for AddMissingSorts {
    fn name(&self) -> &'static str {
        "snowmock_add_missing_sorts"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if input_requirements_hold(&plan) {
            return Ok(plan);
        }
        plan.transform_up(|plan| {
            let mut sorted = false;
            let mut children = Vec::new();
            for (child, order) in plan
                .children()
                .into_iter()
                .zip(plan.required_input_ordering())
            {
                let mut child = Arc::clone(child);
                if let Some(order) = order {
                    let order = order.into_single();
                    let known = child.equivalence_properties();
                    if !known.ordering_satisfy_requirement(order.clone())? {
                        // Each partition by itself, as the order is required of each.
                        let sort = SortExec::new(order.into(), child);
                        child = Arc::new(sort.with_preserve_partitioning(true));
                        sorted = true;
                    }
                }
                children.push(child);
            }
            if !sorted {
                return Ok(Transformed::no(plan));
            }
            replace_children_if_necessary(plan, children).map(Transformed::yes)
        })
        .data()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::Engine;

    #[test]
    fn a_union_of_branches_with_different_equal_columns_is_sorted() {
        let t = "(values (1, 'b', 3, '3'), (3, 'a', 3, '3'), (2, 'a', 2, '2'), (4, 'c', 3, '4')) t(id, k, q, n)";
        let converted = "cast(n as int) > 1 and q > 0 and cast(n as int) = q";
        let mut wrong = Vec::new();
        for (first, second, order, want) in [
            ("id = q", "id = q", "q, k, id", vec![2, 2, 3, 3]),
            ("id = q", "id = q", "q desc, id", vec![3, 3, 2, 2]),
            ("q = 3", "id = q", "k, q, id", vec![2, 3, 3, 1, 4]),
            // The conversion is used more than once.
            ("q = 3", converted, "n, q, id", vec![2, 1, 1, 3, 3, 4]),
            ("q = 3", converted, "q, n, id", vec![2, 1, 1, 3, 3, 4]),
            ("q = 3", converted, "k, n, q, id", vec![2, 3, 3, 1, 1, 4]),
            (converted, "q = 3", "n, q, id", vec![2, 1, 1, 3, 3, 4]),
            (converted, "id = q", "q, n, id", vec![2, 2, 1, 3, 3]),
            (converted, "id = q", "n, q, id", vec![2, 2, 1, 3, 3]),
            (converted, converted, "n, q, id", vec![2, 2, 1, 1, 3, 3]),
        ] {
            let branch =
                |condition| format!("select id, k, q, cast(n as int) n from {t} where {condition}");
            let sql = format!(
                "select id from ({} union all {}) order by {order}",
                branch(first),
                branch(second)
            );
            let engine = Engine::new(PartitionStore::in_memory());
            let ids: Result<Vec<i128>, String> = engine
                .query(&sql, vec![], Timestamp::from_micros(1_715_000_000_000_000))
                .map_err(|e| e.message)
                .map(|result| {
                    let ids = result.rows.iter().map(|row| match row[0] {
                        Value::Number { unscaled, .. } => unscaled,
                        ref other => panic!("{other:?}"),
                    });
                    ids.collect()
                });
            if ids != Ok(want) {
                wrong.push(format!("{sql}\n  {ids:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
