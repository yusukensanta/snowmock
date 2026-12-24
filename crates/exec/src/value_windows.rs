//! The errors of `FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE` as window functions.
//!
//! All three need an `ORDER BY` (`002061`), and `NTH_VALUE` a position other than
//! 0 (`001046`; recorded on Snowflake, #384). Without a frame they read the whole
//! partition, which `snowmock-sql` writes into the query: here a default frame
//! looks like a written one.

use datafusion::common::ScalarValue;
use datafusion::error::Result;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawWindowExpr};
use snowmock_core::SfError;

use crate::int_args::{constant_integer, sf};

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_window(&self, expr: RawWindowExpr) -> Result<PlannerResult<RawWindowExpr>> {
        let name = expr.func_def.name().to_ascii_uppercase();
        if !["FIRST_VALUE", "LAST_VALUE", "NTH_VALUE"].contains(&name.as_str()) {
            return Ok(PlannerResult::Original(expr));
        }
        if expr.order_by.is_empty() {
            return Err(sf(SfError::new(
                "002061",
                "42601",
                format!(
                    "SQL compilation error:\nWindow function type [{name}] requires ORDER BY \
                     in window specification."
                ),
            )));
        }
        if name == "NTH_VALUE"
            && let Some(n) = expr.args.get(1)
            && let Some(ScalarValue::Int64(Some(n))) = constant_integer(n)?
        {
            if n == 0 {
                return Err(sf(SfError::new(
                    "001046",
                    "22023",
                    "SQL compilation error:\nInvalid value [0] for function 'NTH_VALUE', \
                     parameter 2: N (i.e., second argument) cannot be zero.",
                )));
            }
            // The engine counts from the end, which isn't recorded on Snowflake.
            if n < 0 {
                let call = format!("NTH_VALUE with the position {n}");
                return Err(sf(SfError::not_supported(call)));
            }
        }
        Ok(PlannerResult::Original(expr))
    }
}
