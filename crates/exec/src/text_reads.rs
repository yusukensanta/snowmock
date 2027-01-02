//! A function of texts reads a boolean, a date, a time or a timestamp as its
//! text (recorded 2027-01-01, #1716).
//!
//! The engine's signatures take none of them. [`Planner`] casts each to text, so
//! it is written as a cast writes it ([`crate::as_text`]). It comes after
//! [`crate::argument_types`], which names the types as they are written.

use arrow::datatypes::DataType;
use datafusion::common::DFSchema;
use datafusion::error::Result;
use datafusion::logical_expr::Expr;
use datafusion::logical_expr::expr::Cast;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};

use crate::instants::Stamp;
use crate::typing::{IsBytes as _, TypeOf as _};
use crate::variant::implicit;

#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        // Bytes beside one of these are refused by types (`001044`), which name
        // the types as written.
        if expr
            .args
            .iter()
            .any(|a| a.type_of(schema).is_ok_and(|t| t.is_bytes()))
        {
            return Ok(PlannerResult::Original(expr));
        }
        for (place, arg) in expr.args.iter_mut().enumerate() {
            if !implicit::reads_as_text(expr.func.name(), place) {
                continue;
            }
            // A part of a date is written as a column that there isn't.
            let Ok(ty) = arg.type_of(schema) else {
                continue;
            };
            let read = matches!(
                ty,
                DataType::Boolean | DataType::Date32 | DataType::Time64(_)
            ) || Stamp::of(&ty).is_some();
            if read {
                let value = Box::new(std::mem::take(arg));
                *arg = Expr::Cast(Cast::new(value, DataType::Utf8));
            }
        }
        Ok(PlannerResult::Original(expr))
    }
}
