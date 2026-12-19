//! The columns of a recursive CTE, typed as Snowflake does.
//!
//! The engine gives a recursive CTE's columns the types of its anchor, and
//! casts each recursive step to them. Snowflake widens a number column to
//! precision 38, keeping the anchor's scale: `select 1 n union all select
//! n + 1 …` is `NUMBER(38,0)`. So the query rewrite (`snowmock_sql`) wraps
//! each column of a recursive CTE's anchor in `snowmock_widen`, which turns an
//! integer or `DECIMAL(p,s)` into `DECIMAL(38,s)` and leaves other types as
//! they are.

use std::sync::Arc;

use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::internal_err;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

use crate::arith::MAX_PRECISION;

/// The name of the engine function.
pub(crate) const NAME: &str = "snowmock_widen";

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    vec![ScalarUDF::from(Widen::new())]
}

/// The type `ty` widens to.
fn widened(ty: &DataType) -> DataType {
    match ty {
        DataType::Decimal128(_, s) if *s >= 0 => DataType::Decimal128(MAX_PRECISION, *s),
        t if t.is_integer() => DataType::Decimal128(MAX_PRECISION, 0),
        other => other.clone(),
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Widen {
    signature: Signature,
}

impl Widen {
    fn new() -> Self {
        Self {
            signature: Signature::any(1, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for Widen {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let [ty] = arg_types else {
            return internal_err!("snowmock_widen takes one argument");
        };
        Ok(widened(ty))
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let [field] = args.arg_fields else {
            return internal_err!("snowmock_widen takes one argument");
        };
        Ok(Arc::new(
            Field::new(self.name(), widened(field.data_type()), field.is_nullable())
                .with_metadata(field.metadata().clone()),
        ))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value] = args.args.as_slice() else {
            return internal_err!("snowmock_widen takes one argument");
        };
        let to = widened(&value.data_type());
        Ok(match value {
            ColumnarValue::Scalar(s) => ColumnarValue::Scalar(s.cast_to(&to)?),
            ColumnarValue::Array(a) => ColumnarValue::Array(cast(a, &to)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_widen_to_precision_38() {
        assert_eq!(widened(&DataType::Int64), DataType::Decimal128(38, 0));
        assert_eq!(widened(&DataType::UInt8), DataType::Decimal128(38, 0));
        assert_eq!(
            widened(&DataType::Decimal128(2, 1)),
            DataType::Decimal128(38, 1)
        );
        assert_eq!(widened(&DataType::Float64), DataType::Float64);
        assert_eq!(widened(&DataType::Utf8), DataType::Utf8);
    }
}
