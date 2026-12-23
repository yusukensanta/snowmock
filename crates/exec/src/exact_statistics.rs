//! Column statistics that only claim to be exact when they are.
//!
//! The engine replaces an aggregate without `GROUP BY` by a literal when its
//! input's statistics give the result exactly. A constant column has exact
//! statistics: its sum is the constant times the row count, and it has one
//! distinct value. The engine then loses the condition they hold under:
//!
//! - an inner or outer join passes on its inputs' sums and distinct counts, still
//!   marked exact, although it repeats and drops rows
//!   (<https://github.com/apache/datafusion/issues/22761>);
//! - over no rows the sum is 0, where `SUM` is NULL, and a cross join with an
//!   empty input keeps the other input's distinct counts.
//!
//! In each case the row count is an estimate or zero, and `MIN`, `MAX` and
//! `COUNT` already check it. [`ExactStatistics`] makes the same check for the
//! other two: without an exact row count above zero they become estimates, so the
//! engine computes the aggregate. Estimates keep their values, which is all the
//! choice of join sides reads.

use std::sync::Arc;

use datafusion::common::stats::Precision;
use datafusion::error::Result;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::operator_statistics::{
    ExtendedStatistics, StatisticsProvider, StatisticsRegistry, StatisticsResult,
};
use datafusion::physical_plan::statistics::{ChildStats, StatisticsArgs};

/// The registry that applies [`ExactStatistics`] to every operator.
pub(crate) fn registry() -> StatisticsRegistry {
    StatisticsRegistry::with_providers(vec![Arc::new(ExactStatistics)])
}

/// See the module's documentation.
#[derive(Debug)]
struct ExactStatistics;

impl StatisticsProvider for ExactStatistics {
    fn compute_statistics_with_args(
        &self,
        plan: &dyn ExecutionPlan,
        child_stats: &[ExtendedStatistics],
        args: &StatisticsArgs,
    ) -> Result<StatisticsResult> {
        let inputs: Vec<_> = child_stats
            .iter()
            .map(|child| Arc::clone(child.base_arc()))
            .collect();
        let mut stats = plan.statistics_from_inputs(&inputs, args)?;
        let counted = matches!(stats.num_rows, Precision::Exact(rows) if rows > 0);
        if !counted {
            for column in &mut Arc::make_mut(&mut stats).column_statistics {
                column.sum_value = std::mem::take(&mut column.sum_value).to_inexact();
                column.distinct_count = column.distinct_count.to_inexact();
            }
        }
        Ok(StatisticsResult::Computed(ExtendedStatistics::new_arc(
            stats,
        )))
    }

    fn child_stats_requests(
        &self,
        plan: &dyn ExecutionPlan,
        partition: Option<usize>,
    ) -> Vec<ChildStats> {
        plan.child_stats_requests(partition)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use datafusion::execution::SessionStateBuilder;
    use datafusion::physical_plan::displayable;
    use snowmock_core::{SfType, Timestamp, Value};
    use snowmock_storage::PartitionStore;

    use super::*;
    use crate::table::ScanCounter;
    use crate::{ColumnSpec, Engine, StatementTime, TableInput};

    /// Any fixed statement start time; these tests do not read the clock.
    const T0: Timestamp = Timestamp::from_micros(1_709_296_496_789_012);

    /// Three rows, and the inputs built from them: a constant key, a key read
    /// from the rows, and a constant key over no rows.
    const T: &str = "(values (1, 1), (2, 1), (3, 2)) t(id, g)";

    fn one() -> String {
        format!("(select id, 1 x from {T})")
    }

    /// A table without rows.
    fn empty() -> TableInput {
        TableInput {
            name: ["d".into(), "s".into(), "e".into()],
            columns: vec![ColumnSpec {
                id: 1,
                name: "id".into(),
                ty: SfType::INTEGER,
                nullable: true,
                fill: None,
            }],
            partitions: vec![],
        }
    }

    const NONE: &str = "(select id, 1 x from d.s.e)";

    fn rows(sql: &str) -> Vec<Vec<Option<i128>>> {
        let engine = Engine::new(PartitionStore::in_memory());
        let result = engine.query(sql, vec![empty()], T0);
        let result = result.unwrap_or_else(|e| panic!("{sql}: {}", e.message));
        let number = |v: &Value| match v {
            Value::Null => None,
            Value::Number { unscaled, scale: 0 } => Some(*unscaled),
            other => panic!("{sql}: {other:?}"),
        };
        let rows = result.rows.iter();
        rows.map(|r| r.iter().map(number).collect()).collect()
    }

    #[test]
    fn a_sum_over_a_join_counts_the_joined_rows() {
        let one = one();
        let g = format!("(select g x from {T})");
        let join = format!("from {one} p join {one} q on p.x = q.x");
        for (sql, want) in [
            // The two statements of #320.
            (format!("select sum(p.x) {join}"), 9),
            (
                format!("select sum(p.x) from {one} p join {g} q on p.x = q.x"),
                6,
            ),
            (format!("select sum(p.x) + 1 {join}"), 10),
            (format!("select sum(p.x) {join} having sum(p.x) > 5"), 9),
            (
                format!("with p as {one} select sum(p.x) from p join p q on p.x = q.x"),
                9,
            ),
            (
                format!("select sum(p.x) from {one} p join {one} q on p.x = q.x and p.id = q.id"),
                3,
            ),
            (
                format!("select sum(p.x) from {one} p join {one} q on p.id = q.id and q.id > 1"),
                2,
            ),
        ] {
            assert_eq!(rows(&sql), [[Some(want)]], "{sql}");
        }
        let both = format!("select sum(p.x), sum(q.x) {join}");
        assert_eq!(rows(&both), [[Some(9), Some(9)]]);
        for kind in ["left", "right", "full"] {
            let sql =
                format!("select sum(p.x), sum(q.x) from {one} p {kind} join {one} q on p.x = q.x");
            assert_eq!(rows(&sql), [[Some(9), Some(9)]], "{sql}");
        }
    }

    #[test]
    fn a_sum_over_no_rows_is_null() {
        let one = one();
        let two = "(select 2 x)";
        for sql in [
            format!("select sum(x) from {NONE} p"),
            format!("select sum(p.x) from {one} p join {two} q on p.x = q.x"),
            format!("select sum(q.x) from {one} p left join {two} q on p.x = q.x"),
            format!("select sum(p.x) from {two} p right join {one} q on p.x = q.x"),
            format!("select sum(p.x) from {one} p cross join {NONE} q"),
            format!("select sum(q.x) from {one} p cross join {NONE} q"),
        ] {
            assert_eq!(rows(&sql), [[None]], "{sql}");
        }
    }

    #[test]
    fn several_distinct_counts_over_a_join_count_the_joined_rows() {
        let one = one();
        let count = "select count(distinct p.x), count(distinct q.x)";
        for (from, want) in [
            (format!("{one} p join (select 2 x) q on p.x = q.x"), [0, 0]),
            (
                format!("{one} p left join (select 2 x) q on p.x = q.x"),
                [1, 0],
            ),
            (format!("{one} p cross join {NONE} q"), [0, 0]),
        ] {
            assert_eq!(
                rows(&format!("{count} from {from}")),
                [want.map(Some)],
                "{from}"
            );
        }
    }

    /// The other statements keep the engine's plan, literals included.
    #[tokio::test]
    async fn other_statements_keep_the_engine_s_plan() {
        let one = one();
        for (sql, literal) in [
            (format!("select sum(x) from {one} p"), true),
            (
                format!("select sum(p.x) from {one} p cross join {one} q"),
                true,
            ),
            (
                format!("select count(*), min(id), max(x) from {one} p"),
                false,
            ),
            (
                format!("select sum(p.id) from {one} p join {one} q on p.x = q.x"),
                false,
            ),
            (
                format!("select sum(p.x), count(*) from {one} p join {one} q on p.x = q.x"),
                false,
            ),
            (
                format!(
                    "select p.id, sum(q.x) from {one} p left join {one} q on p.id = q.id group by p.id"
                ),
                false,
            ),
            (
                format!("select p.id from {one} p where p.x in (select x from {one} q)"),
                false,
            ),
        ] {
            let ctx = crate::context(
                &PartitionStore::in_memory(),
                &[],
                &Arc::new(ScanCounter::default()),
                &StatementTime::from(T0),
            )
            .unwrap();
            let (state, plan) = crate::plan(&ctx, &sql, "UTC", &[])
                .await
                .unwrap()
                .into_parts();
            let engine = SessionStateBuilder::new_from_existing(state.clone())
                .with_statistics_registry(StatisticsRegistry::new())
                .build();
            let mut plans = Vec::new();
            for state in [state, engine] {
                let plan = state.create_physical_plan(&plan).await.unwrap();
                plans.push(displayable(plan.as_ref()).indent(false).to_string());
            }
            assert_eq!(plans[0], plans[1], "{sql}");
            assert_eq!(
                plans[0].contains("PlaceholderRowExec"),
                literal,
                "{sql}: {}",
                plans[0]
            );
        }
    }
}
