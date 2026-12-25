//! `DECODE` with fewer than three arguments.
//!
//! Snowflake's `DECODE(expr, search, result, …[, default])` is a conditional,
//! which the query rewrite (`snowmock-sql`) turns into a `CASE` typed like any
//! other. The name is also the engine's own two-argument decoding function
//! (`decode(binary, 'hex')`), which Snowflake doesn't have under that name.
//! This replaces it, so a call with fewer than three arguments fails with
//! `000938` as it does on Snowflake (#193).

use datafusion::common::DFSchema;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use snowmock_core::SfError;

/// The engine name of `DECODE`.
const NAME: &str = "decode";

/// Fails a call to the engine's `decode` the way Snowflake fails `DECODE`.
#[derive(Debug, Default)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        expr: RawScalarExpr,
        _schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != NAME {
            return Ok(PlannerResult::Original(expr));
        }
        // The query rewrite leaves a longer call only when the subject has a
        // new value each time it is evaluated.
        if expr.args.len() > 2 {
            return Err(DataFusionError::External(Box::new(SfError::not_supported(
                "DECODE of a value that is new each time (a sequence, RANDOM) \
                     with a search value that is NULL or no literal",
            ))));
        }
        Err(DataFusionError::External(Box::new(SfError::new(
            "000938",
            "22023",
            format!(
                "SQL compilation error: error line 0 at position 0\nnot enough arguments for function [DECODE], expected 3, got {}",
                expr.args.len()
            ),
        ))))
    }
}
