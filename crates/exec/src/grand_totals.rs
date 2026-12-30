//! Grand totals: the rows that an aggregate returns over no input.
//!
//! Snowflake gives no row over no input for a grand total of `ROLLUP`, `CUBE` or
//! `GROUPING SETS` (recorded 2026-12-30); the engine, as the SQL standard, gives
//! one. [`NoRows`] keeps of such an aggregate only the rows that read an input
//! row, above it and below every condition of the statement (#1503). An aggregate
//! without `GROUP BY` has its row on both.
//!
//! The rest of the module is about conditions above an aggregate that returns a
//! row over no input.
//!
//! An aggregate without `GROUP BY`, or with the empty grouping set `()` that
//! `ROLLUP` and `CUBE` have too, returns a grand total even if its input has no
//! rows. The engine's `push_down_filter` moves a condition below an aggregate
//! when every column in it is a group key. That holds for a condition without
//! any column: a comparison of constants that isn't folded yet, such as
//! `'all' = 'none'` on a constant column or the count of a correlated subquery
//! over no rows, or one of an uncorrelated scalar subquery,
//! `(SELECT MAX(v) FROM t) > 100`. Below the aggregate it empties the input, not
//! the result, so the statement returned a total over no rows, such as a count of
//! 0 (#330).
//!
//! [`KeepAboveTotals`] leaves the conditions above such an aggregate where they
//! are. That loses no pushdown: a grand total has no key of its own, and the
//! engine moves no condition on a column below grouping sets. The engine has the
//! same fix after version 56
//! (<https://github.com/apache/datafusion/pull/27117>).
//!
//! With a `GROUP BY` it leaves the volatile conditions above. `HAVING RANDOM() > 0`
//! is for whole groups, and below the aggregate it took rows out of them, so that
//! counts and sums were too small (#336). This too is fixed after version 56
//! (<https://github.com/apache/datafusion/pull/27076>). The module can go when both
//! are released.

use std::sync::Arc;

use datafusion::common::Column;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::Transformed;
use datafusion::error::Result;
use datafusion::functions_aggregate::expr_fn::count;
use datafusion::logical_expr::utils::{conjunction, split_conjunction};
use datafusion::logical_expr::{
    Aggregate, Expr, Filter, GroupingSet, LogicalPlan, Projection, lit,
};
use datafusion::optimizer::optimizer::ApplyOrder;
use datafusion::optimizer::{AnalyzerRule, OptimizerConfig, OptimizerRule};

/// A name that no statement can give a column.
const INPUT_ROWS: &str = "\u{1f}snowmock_input_rows";

/// `rules` with [`KeepAboveTotals`] around `push_down_filter`.
pub(crate) fn optimizer_rules(
    mut rules: Vec<Arc<dyn OptimizerRule + Send + Sync>>,
) -> Vec<Arc<dyn OptimizerRule + Send + Sync>> {
    for rule in &mut rules {
        if rule.name() == "push_down_filter" {
            *rule = Arc::new(KeepAboveTotals(Arc::clone(rule)));
        }
    }
    rules
}

/// A `push_down_filter` that moves nothing below a grand total, and no volatile
/// condition below any aggregate.
#[derive(Debug)]
struct KeepAboveTotals(Arc<dyn OptimizerRule + Send + Sync>);

impl OptimizerRule for KeepAboveTotals {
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
        // The rule joins a filter with the filters below it and moves them all at
        // once, so look below those too.
        let mut below = &plan;
        while let LogicalPlan::Filter(filter) = below {
            below = &filter.input;
        }
        if let LogicalPlan::Aggregate(aggregate) = below
            && matches!(plan, LogicalPlan::Filter(_))
            && has_grand_total(&aggregate.group_expr)
        {
            return Ok(Transformed::no(plan));
        }
        if let LogicalPlan::Aggregate(aggregate) = below
            && let Some((volatile, rest)) = volatile_conditions(&plan)
        {
            let Some(rest) = rest else {
                return Ok(Transformed::no(plan));
            };
            let aggregate = LogicalPlan::Aggregate(aggregate.clone());
            let rest = LogicalPlan::Filter(Filter::try_new(rest, Arc::new(aggregate))?);
            let moved = self.0.rewrite(rest, config)?;
            if !moved.transformed {
                return Ok(Transformed::no(plan));
            }
            return moved.map_data(|below| {
                Filter::try_new(volatile, Arc::new(below)).map(LogicalPlan::Filter)
            });
        }
        self.0.rewrite(plan, config)
    }
}

/// The volatile conditions of the filters at the top of `plan`, and the others.
/// `None` if no condition is volatile.
fn volatile_conditions(mut plan: &LogicalPlan) -> Option<(Expr, Option<Expr>)> {
    let (mut volatile, mut rest) = (Vec::new(), Vec::new());
    while let LogicalPlan::Filter(filter) = plan {
        for condition in split_conjunction(&filter.predicate) {
            if condition.is_volatile() {
                volatile.push(condition.clone());
            } else {
                rest.push(condition.clone());
            }
        }
        plan = &filter.input;
    }
    Some((conjunction(volatile)?, conjunction(rest)))
}

/// Leaves out the grand total over no rows of a grouping set.
#[derive(Debug)]
pub(crate) struct NoRows;

impl AnalyzerRule for NoRows {
    fn name(&self) -> &'static str {
        "snowmock_no_total_over_no_rows"
    }

    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        plan.transform_up_with_subqueries(|node| match node {
            // An aggregate without `GROUP BY` has no grouping set.
            LogicalPlan::Aggregate(aggregate)
                if !aggregate.group_expr.is_empty() && has_grand_total(&aggregate.group_expr) =>
            {
                over_rows(aggregate).map(Transformed::yes)
            }
            node => Ok(Transformed::no(node)),
        })
        .map(|t| t.data)
    }
}

/// `aggregate` without the rows that read no input row, under its own columns.
fn over_rows(aggregate: Aggregate) -> Result<LogicalPlan> {
    let columns = aggregate.schema.columns();
    let mut calls = aggregate.aggr_expr;
    calls.push(count(lit(1_i64)).alias(INPUT_ROWS));
    let counted = Aggregate::try_new(aggregate.input, aggregate.group_expr, calls)?;
    let some = Expr::Column(Column::from_name(INPUT_ROWS)).gt(lit(0_i64));
    let kept = Filter::try_new(some, Arc::new(LogicalPlan::Aggregate(counted)))?;
    let columns = columns.into_iter().map(Expr::Column).collect();
    Projection::try_new(columns, Arc::new(LogicalPlan::Filter(kept))).map(LogicalPlan::Projection)
}

/// Whether an aggregate grouped by `keys` returns a row over no input.
fn has_grand_total(keys: &[Expr]) -> bool {
    match keys.first() {
        Some(Expr::GroupingSet(GroupingSet::GroupingSets(sets))) => sets.iter().any(Vec::is_empty),
        None | Some(Expr::GroupingSet(GroupingSet::Rollup(_) | GroupingSet::Cube(_))) => true,
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use snowmock_core::{Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use crate::{Engine, tests::empty_context};

    const T0: Timestamp = Timestamp::from_micros(1_715_000_000_000_000);

    const T: &str = "with t as (select * from (values (1, 5), (2, 6), (3, null)) t(id, v)), \
         e as (select id from t where 1 = 0)";

    const NONE: [&str; 0] = [];

    /// The rows of `query`, sorted, as text.
    fn rows(query: &str) -> Vec<String> {
        let engine = Engine::new(PartitionStore::in_memory());
        let result = engine.query(&format!("{T} {query}"), vec![], T0);
        let result = result.unwrap_or_else(|e| panic!("{query}: {e:?}"));
        let text = |value: &Value| match value {
            Value::Number { unscaled, .. } => unscaled.to_string(),
            Value::Null => "null".to_string(),
            other => format!("{other:?}"),
        };
        let row = |row: &Vec<Value>| row.iter().map(text).collect::<Vec<_>>().join(" ");
        let mut rows: Vec<String> = result.rows.iter().map(row).collect();
        rows.sort_unstable();
        rows
    }

    fn check(cases: &[(&str, &[&str])]) {
        for (query, expected) in cases {
            assert_eq!(rows(query), *expected, "{query}");
        }
    }

    /// The statements of #330.
    #[test]
    fn a_correlated_aggregate_over_no_rows_excludes_a_total() {
        let from = "select p.x from (select max(v) x from t) p where";
        for condition in [
            "(select count(*) from e z where z.id = p.x) > 0",
            "(select min(z.id) from e z where z.id = p.x) = p.x",
            "(select sum(z.id) from e z where z.id = p.x) = p.x",
            "(select min(z.id) from e z where z.id = p.x) > 0",
        ] {
            assert_eq!(rows(&format!("{from} {condition}")), NONE, "{condition}");
        }
        let kept = "(select count(*) from e z where z.id = p.x) = 0";
        assert_eq!(rows(&format!("{from} {kept}")), ["6"]);
    }

    /// Every aggregate function, under each kind of condition without a column.
    #[test]
    fn a_condition_without_a_column_tests_the_total() {
        for (aggregate, total) in [
            ("count(*)", "3"),
            ("count(v)", "2"),
            ("count(distinct v)", "2"),
            ("sum(id)", "6"),
            ("min(v)", "5"),
            ("max(v)", "6"),
            ("sum(id) + count(*)", "9"),
            ("median(id)", "2000"),
        ] {
            let from = format!("select x from (select {aggregate} x, 'a' k, null::int n from t)");
            for never in [
                "k = 'b'",
                "n > 1",
                "(select max(v) from t) > 100",
                "(select count(*) from e) > 0",
                "k = 'a' and (select max(id) from e) = 1",
            ] {
                let query = format!("{from} where {never}");
                assert_eq!(rows(&query), NONE, "{query}");
            }
            for always in ["k = 'a'", "(select max(v) from t) < 100"] {
                let query = format!("{from} where {always}");
                assert_eq!(rows(&query), [total], "{query}");
            }
        }
    }

    #[test]
    fn having_without_a_column_tests_the_total() {
        check(&[
            (
                "select count(*) from t having (select max(v) from t) > 100",
                &[],
            ),
            (
                "select count(*) from t having (select max(v) from t) = 6",
                &["3"],
            ),
            (
                "select count(*) from t having count(*) = 3 and (select max(v) from t) > 100",
                &[],
            ),
            (
                "select id from t where exists \
                 (select count(*) from t having (select max(v) from t) > 100)",
                &[],
            ),
        ]);
    }

    #[test]
    fn a_condition_without_a_column_tests_the_total_of_grouping_sets() {
        for by in ["rollup(v)", "cube(v)", "grouping sets ((v), ())"] {
            let from = format!("select v, count(*) c from t group by {by}");
            assert_eq!(
                rows(&format!("{from} having (select max(v) from t) > 100")),
                NONE
            );
            assert_eq!(
                rows(&format!("{from} having (select max(v) from t) = 6")),
                ["5 1", "6 1", "null 1", "null 3"]
            );
            assert_eq!(rows(&format!("{from} having v = 5")), ["5 1"]);
        }
    }

    #[test]
    fn a_total_below_other_operators_is_excluded() {
        check(&[
            // The condition reaches each branch of a set operation.
            (
                "select x from (select count(*) x, 1 k from t union all select v, 2 from t) \
                 where k = 2",
                &["5", "6", "null"],
            ),
            (
                "select x from (select count(*) x, 1 k from t union select max(v), 2 from t) \
                 where k = 1",
                &["3"],
            ),
            // Nested totals, a window, DISTINCT, LIMIT and ORDER BY.
            (
                "select x from (select sum(c) x, 'a' k from (select count(*) c from t)) \
                 where k = 'b'",
                &[],
            ),
            (
                "select x from (select row_number() over (order by c) x, 'a' k \
                 from (select count(*) c from t)) where k = 'b'",
                &[],
            ),
            (
                "select x from (select distinct c x, 'a' k from (select count(*) c from t)) \
                 where k = 'b'",
                &[],
            ),
            (
                "select x from (select count(*) x, 'a' k from t limit 1) where k = 'b'",
                &[],
            ),
            (
                "select x from (select count(*) x, 'a' k from t) where k = 'b' order by x limit 5",
                &[],
            ),
            // Joins, in WHERE and in ON.
            (
                "select p.c, t.v from t cross join (select count(*) c, 'a' k from t) p \
                 where p.k = 'b'",
                &[],
            ),
            (
                "select p.c, t.v from t right join (select count(*) c, 'a' k from t) p \
                 on t.id = p.c where p.k = 'b'",
                &[],
            ),
            (
                "select t.id, p.c from t left join (select count(*) c, 'a' k from t) p \
                 on p.k = 'b' and t.id = 1",
                &["1 null", "2 null", "3 null"],
            ),
            // Inside a subquery.
            (
                "select id from t where 0 in \
                 (select c from (select count(*) c, 'a' k from t) where k = 'b')",
                &[],
            ),
            (
                "select id from t where 0 not in \
                 (select c from (select count(*) c, 'a' k from t) where k = 'b')",
                &["1", "2", "3"],
            ),
        ]);
    }

    /// Conditions on group keys still go below the aggregate, and those above a
    /// total still go nowhere.
    #[tokio::test]
    async fn conditions_on_group_keys_go_below_the_aggregate() {
        let ctx = empty_context();
        for (sql, below) in [
            (
                "select * from (select a, count(*) c from (values (1, 2), (3, 4)) t(a, b) \
                 group by a) where a > 1 and c > 0",
                true,
            ),
            (
                "select * from (select a, count(*) c from (values (1, 2), (3, 4)) t(a, b) \
                 group by a) where (select max(x) from (values (1), (2)) u(x)) > 1",
                true,
            ),
            (
                "select * from (select count(*) c from (values (1, 2), (3, 4)) t(a, b)) \
                 where (select max(x) from (values (1), (2)) u(x)) > 1",
                false,
            ),
        ] {
            let plan = ctx.sql(sql).await.unwrap().into_optimized_plan().unwrap();
            let plan = plan.display_indent().to_string();
            // The scalar subquery is printed below the plan's own nodes.
            let (_, input) = plan.split_once("Aggregate:").unwrap();
            let input = input.split("Subquery:").next().unwrap();
            assert_eq!(input.contains("Filter:"), below, "{plan}");
        }
    }
}
