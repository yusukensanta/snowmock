//! `ORDER BY … LIMIT n` above a window function or a grouping.
//!
//! Two rules of the engine let the limit take rows away that something in between needs,
//! which gave wrong rows without an error (#533).
//!
//! `LimitAggregation` tells an aggregate that returns its keys, or one `MIN` or `MAX` of
//! each, to keep only the first `n` groups. It looks for that aggregate below any operator
//! that keeps the number of rows, and follows the sort's column by its name:
//!
//! - a window function counted the kept groups only;
//! - in `SELECT -id AS id FROM (SELECT DISTINCT id FROM t) ORDER BY id LIMIT 1` it kept the
//!   first `id`, not the first `-id`.
//!
//! [`TopGroups`] is in its place. It follows the column by its position, and goes only
//! through operators that pass on the rows as they are.
//!
//! `EnsureRequirements` leaves out a sort whose input is in order already, if the
//! partitions below are merged in order, and gives the sort's limit to that merge, also
//! when a window function, a filter or a grouping is in between. [`KeepLimits`] looks for
//! such a merge in the rule's result. If there is one, it runs the rule again on a plan in
//! which that limit is an operator of its own. The engine's `LimitPushdown` moves it down
//! again as far as it can go. A plan without such a merge isn't touched. In one that has it,
//! any sort with a limit of the same size is treated alike, and one over a join can then
//! hold all its rows.
//!
//! An aggregate that keeps the first groups also takes memory for as many as the limit says,
//! so it is told only of a limit up to [`MOST_FIRST_GROUPS`] (#1302).

use std::collections::BTreeSet;
use std::sync::Arc;

use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode, TreeNodeRecursion};
use datafusion::error::Result;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_optimizer::optimizer::PhysicalOptimizerContext;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::replace_children_if_necessary;
use datafusion::physical_plan::limit::GlobalLimitExec;
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
use datafusion::physical_plan::union::UnionExec;

use arrow::compute::SortOptions;

/// The most groups that an aggregate is told to keep first. Each of its streams, one for a
/// partition, takes memory for all of them, about 200 bytes each, before it reads a row, so
/// a larger limit is left to the sort. A statement can have many such aggregates.
const MOST_FIRST_GROUPS: usize = 10_000;

/// See the module's documentation.
#[derive(Debug)]
pub(crate) struct TopGroups;

impl PhysicalOptimizerRule for TopGroups {
    fn name(&self) -> &'static str {
        "snowmock_top_groups"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if !config.optimizer.enable_topk_aggregation {
            return Ok(plan);
        }
        plan.transform_down(|plan| {
            let Some((sort, top, column)) = top_of(&plan) else {
                return Ok(Transformed::no(plan));
            };
            match top.limited(sort.input(), column)? {
                Some(input) => {
                    replace_children_if_necessary(plan, vec![input]).map(Transformed::yes)
                }
                None => Ok(Transformed::no(plan)),
            }
        })
        .data()
    }
}

/// The engine's rule `EnsureRequirements`; see the module's documentation.
#[derive(Debug)]
pub(crate) struct KeepLimits(pub(crate) Arc<dyn PhysicalOptimizerRule + Send + Sync>);

impl PhysicalOptimizerRule for KeepLimits {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn schema_check(&self) -> bool {
        self.0.schema_check()
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        keep_limits(&plan, |plan| self.0.optimize(plan, config))
    }

    fn optimize_with_context(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        context: &dyn PhysicalOptimizerContext,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        keep_limits(&plan, |plan| self.0.optimize_with_context(plan, context))
    }
}

/// `plan` as `rule` has it. If it gave limits of sorts to merges, it gets the plan again
/// with those limits in operators of their own.
fn keep_limits(
    plan: &Arc<dyn ExecutionPlan>,
    rule: impl Fn(Arc<dyn ExecutionPlan>) -> Result<Arc<dyn ExecutionPlan>>,
) -> Result<Arc<dyn ExecutionPlan>> {
    let mut apart = BTreeSet::new();
    loop {
        let result = rule(limits_apart(Arc::clone(plan), &apart)?)?;
        let before = apart.len();
        result.apply(|plan| {
            apart.extend(moved_limit(plan));
            Ok(TreeNodeRecursion::Continue)
        })?;
        if apart.len() == before {
            return Ok(result);
        }
    }
}

/// `plan` with a limit above each sort that keeps a number of rows in `limits`, in its place.
fn limits_apart(
    plan: Arc<dyn ExecutionPlan>,
    limits: &BTreeSet<usize>,
) -> Result<Arc<dyn ExecutionPlan>> {
    if limits.is_empty() {
        return Ok(plan);
    }
    plan.transform_up(|plan| {
        let Some(sort) = plan.downcast_ref::<SortExec>() else {
            return Ok(Transformed::no(plan));
        };
        match sort.fetch() {
            Some(limit) if limits.contains(&limit) && !sort.preserve_partitioning() => {
                let all = Arc::new(sort.with_fetch(None));
                let limit = GlobalLimitExec::new(all, 0, Some(limit));
                Ok(Transformed::yes(Arc::new(limit)))
            }
            _ => Ok(Transformed::no(plan)),
        }
    })
    .data()
}

/// The limit of `plan`, an operator that brings partitions together, if it can be that of a
/// sort further up. Over sorts of the partitions with the same limit it is their own.
fn moved_limit(plan: &Arc<dyn ExecutionPlan>) -> Option<usize> {
    if !plan.is::<SortPreservingMergeExec>() && !plan.is::<CoalescePartitionsExec>() {
        return None;
    }
    let limit = plan.fetch()?;
    let mut input = Arc::clone(plan.children().first()?);
    while let Some(projection) = input.downcast_ref::<ProjectionExec>() {
        input = Arc::clone(projection.input());
    }
    let sort = input.downcast_ref::<SortExec>();
    sort.is_none_or(|sort| sort.fetch() != Some(limit))
        .then_some(limit)
}

/// The rows that a sort keeps.
#[derive(Clone, Copy)]
struct Top {
    limit: usize,
    options: SortOptions,
}

/// The sort `plan` by one column, with its limit and the position of the column.
fn top_of(plan: &Arc<dyn ExecutionPlan>) -> Option<(&SortExec, Top, usize)> {
    let sort = plan.downcast_ref::<SortExec>()?;
    let limit = sort.fetch().filter(|limit| *limit <= MOST_FIRST_GROUPS)?;
    let [by] = sort.expr().as_ref() else {
        return None;
    };
    let column = by.expr.downcast_ref::<Column>()?.index();
    let options = by.options;
    Some((sort, Top { limit, options }, column))
}

impl Top {
    /// `plan` with aggregates that keep only the first groups by its column number
    /// `column`, or `None` if it has none that can.
    fn limited(
        self,
        plan: &Arc<dyn ExecutionPlan>,
        column: usize,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        if let Some(aggregate) = plan.downcast_ref::<AggregateExec>() {
            // The key is the first column, and a `MIN` or `MAX` the second.
            if column != aggregate.aggr_expr().len() {
                return Ok(None);
            }
            let name = plan.schema().field(column).name().clone();
            return self.aggregate(aggregate, &name);
        }
        let column = if let Some(projection) = plan.downcast_ref::<ProjectionExec>() {
            let from = projection.expr().get(column);
            match from.and_then(|from| from.expr.downcast_ref::<Column>()) {
                Some(from) => from.index(),
                None => return Ok(None),
            }
        } else if passes_rows(plan) || plan.is::<UnionExec>() {
            column
        } else {
            return Ok(None);
        };
        let mut found = false;
        let mut inputs = Vec::new();
        for input in plan.children() {
            let limited = self.limited(input, column)?;
            found |= limited.is_some();
            inputs.push(limited.unwrap_or_else(|| Arc::clone(input)));
        }
        if !found {
            return Ok(None);
        }
        replace_children_if_necessary(Arc::clone(plan), inputs).map(Some)
    }

    /// The same for `aggregate`, whose result has the column `name`, and for the partial
    /// aggregates below it.
    fn aggregate(
        self,
        aggregate: &AggregateExec,
        name: &str,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        let limited = aggregate
            .clone()
            .try_optimize_topk(self.limit, name, self.options);
        let Some(limited) = limited else {
            return Ok(None);
        };
        let limited: Arc<dyn ExecutionPlan> = Arc::new(limited.data);
        if !matches!(
            aggregate.mode(),
            AggregateMode::Final | AggregateMode::FinalPartitioned
        ) {
            return Ok(Some(limited));
        }
        let Some(input) = self.partial(aggregate.input(), name)? else {
            return Ok(Some(limited));
        };
        replace_children_if_necessary(limited, vec![input]).map(Some)
    }

    /// The same for the partial aggregate below a final one.
    fn partial(
        self,
        plan: &Arc<dyn ExecutionPlan>,
        name: &str,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        if let Some(aggregate) = plan.downcast_ref::<AggregateExec>() {
            return match aggregate.mode() {
                AggregateMode::Partial => self.aggregate(aggregate, name),
                _ => Ok(None),
            };
        }
        let children = plan.children();
        let ([input], true) = (children.as_slice(), passes_rows(plan)) else {
            return Ok(None);
        };
        match self.partial(input, name)? {
            Some(input) => replace_children_if_necessary(Arc::clone(plan), vec![input]).map(Some),
            None => Ok(None),
        }
    }
}

/// Whether `plan` only moves rows between partitions.
fn passes_rows(plan: &Arc<dyn ExecutionPlan>) -> bool {
    plan.is::<RepartitionExec>() || plan.is::<CoalescePartitionsExec>()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use datafusion::physical_plan::displayable;

    const T: &str = "(select column1 id, column2 x from (values (1, 5), (2, 4), (3, 9), (3, 1))) t";

    async fn plan(sql: &str) -> String {
        let ctx = crate::tests::empty_context();
        let plan = crate::plan(&ctx, sql, &crate::tests::utc(), &[])
            .await
            .unwrap();
        let plan = plan.create_physical_plan().await.unwrap();
        displayable(plan.as_ref()).indent(false).to_string()
    }

    async fn rows(sql: &str) -> usize {
        let ctx = crate::tests::empty_context();
        let plan = crate::plan(&ctx, sql, &crate::tests::utc(), &[])
            .await
            .unwrap();
        let batches = plan.collect().await.unwrap();
        batches
            .iter()
            .map(arrow::array::RecordBatch::num_rows)
            .sum()
    }

    /// Both aggregates, the partial one and the final one, forget groups.
    #[tokio::test]
    async fn a_grouping_below_a_limit_keeps_the_first_groups() {
        for (sql, limited) in [
            (
                format!("select distinct id from {T} order by id limit 2"),
                2,
            ),
            (
                format!("select id k from (select distinct id from {T}) q order by k desc limit 2"),
                2,
            ),
            (
                format!("select id, max(x) m from {T} group by id order by m desc limit 1"),
                2,
            ),
            // Any row can change which groups are the first.
            (
                format!("select id, max(x) m from {T} group by id order by m limit 1"),
                0,
            ),
            (
                format!("select -id id from (select distinct id from {T}) q order by id limit 1"),
                0,
            ),
            (
                format!(
                    "select id, count(*) over () c from (select distinct id from {T}) q order by id limit 1"
                ),
                0,
            ),
        ] {
            let plan = plan(&sql).await;
            assert_eq!(plan.matches("lim=[").count(), limited, "{sql}\n{plan}");
        }
    }

    /// An aggregate that keeps the first groups takes memory for as many as the limit says,
    /// before it reads a row: a large limit ended the process (#1302).
    #[tokio::test]
    async fn a_large_limit_takes_no_memory_for_the_groups_it_names() {
        let most = super::MOST_FIRST_GROUPS;
        for (limit, offset, limited) in [
            (most, 0, 2),
            (most + 1, 0, 0),
            (most, 1, 0),
            (2_147_483_647, 0, 0),
            (usize::MAX / 2, usize::MAX / 2, 0),
        ] {
            let sql =
                format!("select distinct id from {T} order by id limit {limit} offset {offset}");
            let plan = plan(&sql).await;
            assert_eq!(plan.matches("lim=[").count(), limited, "{sql}\n{plan}");
            assert_eq!(rows(&sql).await, 3usize.saturating_sub(offset), "{sql}");
        }
    }

    /// The engine would move a sort without its limit below the join.
    #[tokio::test]
    async fn a_sort_over_a_join_keeps_its_limit() {
        let plan = plan(&format!(
            "select b.x from {T} join (select column1 id from (values (1), (3))) b2 \
             on b2.id = t.id join (select column1 id, column2 x from (values (1, 2), (3, 4))) b \
             on b.id = t.id order by b.x limit 1"
        ))
        .await;
        assert!(plan.contains("SortExec: TopK(fetch=1)"), "{plan}");
        assert!(!plan.contains("SortExec: expr"), "{plan}");
    }

    /// The outer limit stays above the window, and what is below keeps all its rows.
    #[tokio::test]
    async fn a_limit_stays_above_a_window_over_sorted_rows() {
        for sql in [
            format!(
                "select id, count(*) over () c from \
                 (select distinct id from {T} order by id desc limit 3) q \
                 where id > 1 order by id desc limit 1"
            ),
            // Only the rule itself gives the grouping an order.
            format!(
                "select id, m, count(*) over () c from (select id, max(r) m from \
                 (select id, row_number() over (partition by id order by x) r from {T}) \
                 group by id) q order by id limit 1"
            ),
        ] {
            let plan = plan(&sql).await;
            let above = plan.split(" WindowAggExec").next().unwrap();
            assert!(above.contains("fetch=1"), "{plan}");
            assert_eq!(plan.matches("fetch=1").count(), 1, "{plan}");
        }
    }
}
