//! A number or a string under `NOT`, `AND` or `OR` is read as a `BOOLEAN`, as
//! Snowflake reads it (#1537, recorded 2026-12-31,
//! `crates/service/tests/it/boolean_operands.rs`): a number is TRUE if it is
//! not zero, and a string is one of the words of a boolean (`100037` if it is
//! none).
//!
//! The engine refuses both while it plans the statement, so the query rewrite
//! (`snowmock-sql`) marks each operand that may not be a `BOOLEAN`, and
//! [`Planner`] puts the reading in place of the mark.

use datafusion::arrow::datatypes::{DataType, FieldRef};
use datafusion::common::{DFSchema, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawScalarExpr};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ExprSchemable, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, Volatility,
};

use crate::{boolean_numbers, to_boolean};
use datafusion::logical_expr::expr::Cast;

/// The engine name of the mark.
const MARK: &str = "snowmock_condition";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![ScalarUDF::from(Marked {
        signature: Signature::any(1, Volatility::Immutable),
    })]
}

/// Puts the reading of an operand in place of its mark.
#[derive(Debug)]
pub(crate) struct Planner;

impl ExprPlanner for Planner {
    fn plan_scalar(
        &self,
        mut expr: RawScalarExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawScalarExpr>> {
        if expr.func.name() != MARK {
            return Ok(PlannerResult::Original(expr));
        }
        match expr.args.pop() {
            Some(operand) if expr.args.is_empty() => {
                Ok(PlannerResult::Planned(read(operand, schema)?))
            }
            _ => internal_err!("{MARK} takes one operand"),
        }
    }
}

/// `value` as a `BOOLEAN` if it is a number or a string, else as it is.
fn read(mut value: Expr, schema: &DFSchema) -> Result<Expr> {
    let ty = value.get_type(schema)?;
    if ty.is_string() {
        return Ok(to_boolean::words(value, false));
    }
    boolean_numbers::read(&mut value, &ty);
    // A `NUMBER` is read by comparing it with 0, which is no comparison of the
    // statement's: the cast tells them apart ([`crate::typed_texts`]).
    if matches!(ty, DataType::Decimal128(..)) {
        value = Expr::Cast(Cast::new(Box::new(value), DataType::Boolean));
    }
    Ok(value)
}

/// The mark, which [`Planner`] takes out before anything runs.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Marked {
    signature: Signature,
}

impl ScalarUDFImpl for Marked {
    fn name(&self) -> &str {
        MARK
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, args: &[DataType]) -> Result<DataType> {
        Ok(args.first().cloned().unwrap_or(DataType::Boolean))
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let Some(field) = args.arg_fields.first() else {
            return internal_err!("{MARK} takes one operand");
        };
        Ok(std::sync::Arc::clone(field))
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        internal_err!("{MARK} that wasn't planned")
    }
}
