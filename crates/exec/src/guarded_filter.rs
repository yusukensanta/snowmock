//! A filter that runs with another form of its condition than it is planned with.
//!
//! The engine reads facts off a filter's condition: columns with one value, equal
//! columns, expressions equal to a constant, and statistics. It leaves out sorts and
//! repartitioning that these make needless, and refuses a plan in which one no longer
//! holds. It can't read them off [`InOrder`](crate::in_order::InOrder), which keeps the
//! same rows. So [`GuardedFilter`] has the engine's own filter for all that is asked
//! about the plan, down to the same properties object, and another one to run.

use std::fmt;
use std::sync::Arc;

use datafusion::common::Statistics;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::error::Result;
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::execution_plan::{
    CardinalityEffect, ChildrenPropertiesMode, ReplaceChildrenOptions,
};
use datafusion::physical_plan::filter::{FilterExec, FilterExecBuilder};
use datafusion::physical_plan::metrics::MetricsSet;
use datafusion::physical_plan::statistics::{ChildStats, StatisticsArgs};
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};

/// See the module's documentation.
#[derive(Debug)]
pub(crate) struct GuardedFilter {
    /// The filter as planned, never run.
    planned: Arc<dyn ExecutionPlan>,
    /// The same with a condition that keeps the same rows.
    run: Arc<dyn ExecutionPlan>,
}

impl GuardedFilter {
    /// `planned`, run with `condition`, which must be true for the same rows.
    pub(crate) fn new(planned: &FilterExec, condition: Arc<dyn PhysicalExpr>) -> Result<Self> {
        let run = FilterExecBuilder::from(planned).with_predicate(condition);
        Ok(Self {
            planned: Arc::new(planned.clone()),
            run: Arc::new(run.build()?),
        })
    }

    /// The filter that runs.
    #[cfg(test)]
    pub(crate) fn run(&self) -> Option<&FilterExec> {
        self.run.downcast_ref()
    }
}

impl DisplayAs for GuardedFilter {
    fn fmt_as(&self, t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.run.fmt_as(t, f)
    }
}

impl ExecutionPlan for GuardedFilter {
    fn name(&self) -> &'static str {
        "GuardedFilter"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        self.planned.properties()
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        self.planned.maintains_input_order()
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.planned.children()
    }

    fn replace_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
        options: ReplaceChildrenOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            planned: Arc::clone(&self.planned).replace_children(children.clone(), options)?,
            run: Arc::clone(&self.run).replace_children(children, options)?,
        }))
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let options = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
        self.replace_children(children, options)
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        self.run.apply_expressions(f)
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        self.run.execute(partition, context)
    }

    fn metrics(&self) -> Option<MetricsSet> {
        self.run.metrics()
    }

    fn child_stats_requests(&self, partition: Option<usize>) -> Vec<ChildStats> {
        self.planned.child_stats_requests(partition)
    }

    fn statistics_from_inputs(
        &self,
        input_stats: &[Arc<Statistics>],
        args: &StatisticsArgs,
    ) -> Result<Arc<Statistics>> {
        self.planned.statistics_from_inputs(input_stats, args)
    }

    fn fetch(&self) -> Option<usize> {
        self.planned.fetch()
    }

    fn cardinality_effect(&self) -> CardinalityEffect {
        self.planned.cardinality_effect()
    }
}
