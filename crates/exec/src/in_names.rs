//! The names of what a correlated `IN` subquery selects.
//!
//! The engine turns `m IN (SELECT id FROM u WHERE u.id < t.m)` into a join with
//! `m = id` and `u.id < m` as its conditions, and adds the columns that the second
//! one reads to what the subquery returns. With other number types on the two
//! sides, the subquery selects `CAST(u.id AS …)`, and a cast has the name of its
//! column, `u.id`. The engine takes it for the column that the range reads and
//! doesn't add that one, and the join has a condition on a column that isn't there
//! (#334). With `SELECT id + 0 AS id` it adds one, and fails on two columns `id`.
//!
//! [`NameInOutputs`] gives such an expression a name of its own. Nothing else
//! reads the name: an `IN` compares its columns by position.

use std::sync::Arc;

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::error::Result;
use datafusion::logical_expr::expr::Alias;
use datafusion::logical_expr::{Expr, LogicalPlan, Projection};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

/// See the module's documentation.
#[derive(Debug)]
pub(crate) struct NameInOutputs;

impl OptimizerRule for NameInOutputs {
    fn name(&self) -> &'static str {
        "snowmock_name_in_outputs"
    }

    // The engine calls the rule on the nodes of nested subqueries too.
    fn apply_order(&self) -> Option<ApplyOrder> {
        Some(ApplyOrder::TopDown)
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        plan.map_expressions(|expr| {
            expr.transform_up(|expr| match expr {
                Expr::InSubquery(mut e) if !e.subquery.outer_ref_columns.is_empty() => {
                    let named = named(&e.subquery.subquery, config)?;
                    let changed = named.is_some();
                    if let Some(named) = named {
                        e.subquery = e.subquery.with_plan(Arc::new(named));
                    }
                    Ok(Transformed::new_transformed(Expr::InSubquery(e), changed))
                }
                expr => Ok(Transformed::no(expr)),
            })
        })
    }
}

/// `subquery` with a new name for each expression it computes under the name of a
/// column it reads. `None` if there is none.
fn named(subquery: &LogicalPlan, config: &dyn OptimizerConfig) -> Result<Option<LogicalPlan>> {
    let LogicalPlan::Projection(projection) = subquery else {
        return Ok(None);
    };
    let read = projection.input.schema().columns();
    let is_read = |name: &str| read.iter().any(|c| c.name == name || c.flat_name() == name);
    let mut changed = false;
    let outputs = projection.expr.iter().zip(projection.schema.fields());
    let outputs = outputs.map(|(expr, output)| {
        if matches!(expr, Expr::Column(_)) || !is_read(output.name()) {
            return expr.clone();
        }
        changed = true;
        let name = config.alias_generator().next("__snowmock_in");
        match expr.clone() {
            Expr::Alias(alias) => Expr::Alias(Alias {
                relation: None,
                name,
                ..alias
            }),
            expr => expr.alias(name),
        }
    });
    let outputs = outputs.collect();
    if !changed {
        return Ok(None);
    }
    Projection::try_new(outputs, Arc::clone(&projection.input))
        .map(|p| Some(LogicalPlan::Projection(p)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::Engine;

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    const T: &str = "with t as (select id, m::decimal(6,2) m, f::double f, n from (values \
         (1, 1, 1, 1), (2, 2.5, 2.5, 2), (3, 9, 9, 3), (4, null, null, null)) t(id, m, f, n)), \
         u as (select * from (values (1, 1), (2, 2), (3, 3)) u(id, w))";

    fn ids(query: &str) -> Vec<i128> {
        let engine = Engine::new(PartitionStore::in_memory());
        let result = engine.query(&format!("{T} {query}"), vec![], T0);
        let result = result.unwrap_or_else(|e| panic!("{query}: {e:?}"));
        let id = |row: &Vec<Value>| match row.as_slice() {
            [Value::Number { unscaled, scale: 0 }] => *unscaled,
            other => panic!("{query}: {other:?}"),
        };
        let mut ids: Vec<i128> = result.rows.iter().map(id).collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn an_in_can_compare_its_column_by_a_range_too() {
        for x in ["m", "f", "n"] {
            let whole: &[i128] = if x == "n" { &[1, 2, 3] } else { &[1] };
            let rest: &[i128] = if x == "n" { &[4] } else { &[2, 3, 4] };
            for (condition, expected) in [
                // The statement of #334.
                (
                    format!("t.{x} in (select id from u where u.id < t.{x})"),
                    &[][..],
                ),
                (
                    format!("t.{x} in (select id from u where u.id <= t.{x})"),
                    whole,
                ),
                (
                    format!("t.{x} in (select id from u where u.id <> t.{x})"),
                    &[],
                ),
                (
                    format!("t.{x} in (select w id from u where u.id <= t.{x})"),
                    whole,
                ),
                (
                    format!("t.{x} in (select distinct id from u where u.id <= t.{x})"),
                    whole,
                ),
                (
                    format!("t.{x} in (select id from u where u.id = t.{x})"),
                    whole,
                ),
                (
                    format!("(t.{x} in (select id from u where u.id <= t.{x})) or t.id = 4"),
                    if x == "n" { &[1, 2, 3, 4] } else { &[1, 4] },
                ),
                // With NULL the condition keeps no row, so NOT IN is true.
                (
                    format!("t.{x} not in (select id from u where u.id <= t.{x})"),
                    rest,
                ),
                (
                    format!("t.{x} not in (select id from u where u.id < t.{x})"),
                    &[1, 2, 3, 4],
                ),
            ] {
                let query = format!("select t.id from t where {condition}");
                assert_eq!(ids(&query), expected, "{query}");
            }
        }
        // A computed column with the name of the one compared.
        for x in ["m", "n"] {
            let whole: &[i128] = if x == "n" { &[1, 2, 3] } else { &[1] };
            for column in ["id", "w"] {
                let query = format!(
                    "select t.id from t where t.{x} in \
                     (select id + 0 {column} from u where u.{column} <= t.{x})"
                );
                assert_eq!(ids(&query), whole, "{query}");
            }
        }
    }
}
