//! `ROW_NUMBER`, `RANK`, `DENSE_RANK` and `NTILE`, which Snowflake types as
//! `NUMBER(18,0)`, also in what is computed from them (`+ 1` is a
//! `NUMBER(19,0)`; recorded 2027-01-01, #1594), where the engine's are unsigned
//! 64-bit integers, which count as `NUMBER(38,0)`. Each is the engine's
//! function with its results converted, as [`crate::counted_calls`] does.

use std::ops::Range;
use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::compute::{SortOptions, cast};
use arrow::datatypes::{DataType, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::function::{
    ExpressionArgs, PartitionEvaluatorArgs, WindowUDFFieldArgs,
};
use datafusion::logical_expr::window_state::WindowAggState;
use datafusion::logical_expr::{
    LimitEffect, PartitionEvaluator, Signature, WindowUDF, WindowUDFImpl,
};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::prelude::SessionContext;

const TYPE: DataType = DataType::Decimal128(18, 0);

const FUNCTIONS: [&str; 4] = ["row_number", "rank", "dense_rank", "ntile"];

/// Replaces each of the functions in `ctx` with its converting wrapper.
pub(crate) fn wrap_all(ctx: &SessionContext) {
    let funcs = ctx.state().window_functions().clone();
    for name in FUNCTIONS {
        if let Some(inner) = funcs.get(name) {
            ctx.register_udwf(WindowUDF::from(Ranking {
                inner: Arc::clone(inner),
            }));
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Ranking {
    inner: Arc<WindowUDF>,
}

impl WindowUDFImpl for Ranking {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn aliases(&self) -> &[String] {
        self.inner.aliases()
    }

    fn signature(&self) -> &Signature {
        self.inner.signature()
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        self.inner.inner().coerce_types(arg_types)
    }

    fn expressions(&self, args: ExpressionArgs) -> Vec<Arc<dyn PhysicalExpr>> {
        self.inner.inner().expressions(args)
    }

    fn partition_evaluator(
        &self,
        args: PartitionEvaluatorArgs,
    ) -> Result<Box<dyn PartitionEvaluator>> {
        let inner = self.inner.inner().partition_evaluator(args)?;
        Ok(Box::new(Converted(inner)))
    }

    fn field(&self, args: WindowUDFFieldArgs) -> Result<FieldRef> {
        let field = self.inner.inner().field(args)?;
        Ok(Arc::new(field.as_ref().clone().with_data_type(TYPE)))
    }

    fn sort_options(&self) -> Option<SortOptions> {
        self.inner.inner().sort_options()
    }

    fn limit_effect(&self, args: &[Arc<dyn PhysicalExpr>]) -> LimitEffect {
        self.inner.inner().limit_effect(args)
    }
}

/// The engine's evaluator, its results converted.
#[derive(Debug)]
struct Converted(Box<dyn PartitionEvaluator>);

impl PartitionEvaluator for Converted {
    fn memoize(&mut self, state: &mut WindowAggState) -> Result<()> {
        self.0.memoize(state)
    }

    fn get_range(&self, idx: usize, n_rows: usize) -> Result<Range<usize>> {
        self.0.get_range(idx, n_rows)
    }

    fn is_causal(&self) -> bool {
        self.0.is_causal()
    }

    fn evaluate_all(&mut self, values: &[ArrayRef], num_rows: usize) -> Result<ArrayRef> {
        Ok(cast(&self.0.evaluate_all(values, num_rows)?, &TYPE)?)
    }

    fn evaluate(&mut self, values: &[ArrayRef], range: &Range<usize>) -> Result<ScalarValue> {
        self.0.evaluate(values, range)?.cast_to(&TYPE)
    }

    fn evaluate_ranges(
        &mut self,
        values: &[ArrayRef],
        ranges: &[Range<usize>],
    ) -> Result<ArrayRef> {
        Ok(cast(&self.0.evaluate_ranges(values, ranges)?, &TYPE)?)
    }

    fn evaluate_all_with_rank(
        &self,
        num_rows: usize,
        ranks_in_partition: &[Range<usize>],
    ) -> Result<ArrayRef> {
        let ranks = self
            .0
            .evaluate_all_with_rank(num_rows, ranks_in_partition)?;
        Ok(cast(&ranks, &TYPE)?)
    }

    fn supports_bounded_execution(&self) -> bool {
        self.0.supports_bounded_execution()
    }

    fn uses_window_frame(&self) -> bool {
        self.0.uses_window_frame()
    }

    fn include_rank(&self) -> bool {
        self.0.include_rank()
    }
}
