//! The one `NUMBER` that has no opposite: -2^127, which `BITSHIFTLEFT(1, 127)`
//! gives. `ABS` of it would wrap back to it in the engine; Snowflake fails
//! (recorded 2026-12-28, #631).
//!
//! Unary minus is not checked here: the engine refuses it, and a call around
//! a column would stop `-k > 0` from pruning micro-partitions. Its error gets
//! Snowflake's code where the engine's errors are read (`engine_error`).

use std::sync::Arc;

use arrow::array::AsArray;
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::arith::MAX_PRECISION;

pub(crate) const NAME: &str = "snowmock_has_opposite";

/// `x`, checked, where `ty` is wide enough to hold -2^127.
pub(crate) fn checked(x: Expr, ty: &DataType) -> Expr {
    if !matches!(ty, DataType::Decimal128(MAX_PRECISION, _)) {
        return x;
    }
    let guard = ScalarUDF::from(HasOpposite {
        signature: Signature::any(1, Volatility::Immutable),
    });
    Expr::ScalarFunction(ScalarFunction::new_udf(Arc::new(guard), vec![x]))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct HasOpposite {
    signature: Signature,
}

impl ScalarUDFImpl for HasOpposite {
    fn name(&self) -> &str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, args: &[DataType]) -> Result<DataType> {
        Ok(args.first().cloned().unwrap_or(DataType::Null))
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [x] = args.arg_fields else {
            return Err(DataFusionError::Internal(format!(
                "{NAME} takes one argument"
            )));
        };
        Ok(Arc::new(Field::new(
            NAME,
            x.data_type().clone(),
            x.is_nullable(),
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let nullable = args.return_field.is_nullable();
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let [x] = arrays.as_slice() else {
            return Err(DataFusionError::Internal(format!(
                "{NAME} takes one argument"
            )));
        };
        let values = x.as_primitive_opt::<Decimal128Type>();
        let wraps = values.is_some_and(|v| v.iter().flatten().any(|v| v == i128::MIN));
        if wraps {
            let null = if nullable { "nullable" } else { "not null" };
            // A shift is the one way to -2^127, and it has no places.
            let message = format!(
                "Number out of representable range: type FIXED[SB16]({MAX_PRECISION},0)\
                 {{{null}}}, value 1.70141e+38"
            );
            let error = SfError::new("100046", "22003", message);
            return Err(DataFusionError::External(Box::new(error)));
        }
        Ok(ColumnarValue::Array(Arc::clone(x)))
    }
}
