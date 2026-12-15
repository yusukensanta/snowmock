//! Casts to `TIME(n)`, as an engine function.
//!
//! The engine's `TIME` has no scale, so the query rewrite (`snowmock_sql`)
//! turns `x::TIME(n)` into `snowmock_time_scale(CAST(x AS TIME), n)` (and
//! `TRY_CAST` likewise); `TIME` without a scale is `TIME(9)`. The engine's
//! cast does the conversion and fails the way it always has. This function
//! then cuts the value to `n` fractional digits and records `n` in the result
//! field's metadata, under the key a current-time function's scale uses
//! ([`crate::now`]).
//!
//! Recorded on Snowflake in #187:
//! - The value is truncated, not rounded: `'23:59:59.9999'::time(4)::time(0)`
//!   is `23:59:59`.
//! - The scale is the cast's, whatever the input's: `current_time(3)::time` is
//!   `TIME(9)`, and `current_time(9)::time(2)` keeps two digits.
//! - The result is nullable when its input is, and always for `TRY_CAST`; the
//!   engine's cast already gives that.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, AsArray};
use arrow::datatypes::{DataType, Field, FieldRef, Time64NanosecondType, TimeUnit};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

use crate::now::SCALE;

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(TimeScale {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TimeScale {
    signature: Signature,
}

/// The scale argument, which the rewrite writes as a literal from 0 to 9.
fn scale(arg: Option<&ScalarValue>) -> Result<u32> {
    let Some(ScalarValue::Int64(Some(n))) = arg else {
        return internal_err!("snowmock_time_scale takes a constant scale");
    };
    match u32::try_from(*n) {
        Ok(n) if n <= 9 => Ok(n),
        _ => internal_err!("snowmock_time_scale: scale {n} is outside 0-9"),
    }
}

/// Nanoseconds per unit of the last digit kept at `scale`.
fn step(scale: u32) -> i64 {
    10_i64.pow(9 - scale)
}

impl ScalarUDFImpl for TimeScale {
    fn name(&self) -> &'static str {
        "snowmock_time_scale"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let scale = scale(args.scalar_arguments.get(1).copied().flatten())?;
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("snowmock_time_scale takes two arguments");
        };
        if input.data_type() != &DataType::Time64(TimeUnit::Nanosecond) {
            return internal_err!(
                "snowmock_time_scale takes a Time64(ns), not {}",
                input.data_type()
            );
        }
        let metadata: FieldMetadata =
            BTreeMap::from([(SCALE.to_string(), scale.to_string())]).into();
        Ok(Arc::new(metadata.add_to_field(Field::new(
            self.name(),
            input.data_type().clone(),
            input.is_nullable(),
        ))))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value, scale_arg] = args.args.as_slice() else {
            return internal_err!("snowmock_time_scale takes two arguments");
        };
        let ColumnarValue::Scalar(scale_arg) = scale_arg else {
            return internal_err!("snowmock_time_scale takes a constant scale");
        };
        let step = step(scale(Some(scale_arg))?);
        // A time of day is never negative, so division truncates.
        Ok(match value {
            ColumnarValue::Scalar(ScalarValue::Time64Nanosecond(v)) => {
                ColumnarValue::Scalar(ScalarValue::Time64Nanosecond(v.map(|v| v / step * step)))
            }
            ColumnarValue::Array(array)
                if array.data_type() == &DataType::Time64(TimeUnit::Nanosecond) =>
            {
                let cut = array
                    .as_primitive::<Time64NanosecondType>()
                    .unary::<_, Time64NanosecondType>(|v| v / step * step);
                ColumnarValue::Array(Arc::new(cut))
            }
            other => {
                return internal_err!(
                    "snowmock_time_scale takes a Time64(ns), not {}",
                    other.data_type()
                );
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn steps_cut_to_the_scale() {
        let v: i64 = 86_399_999_900_000; // 23:59:59.9999
        assert_eq!(v / step(0) * step(0), 86_399_000_000_000);
        assert_eq!(v / step(3) * step(3), 86_399_999_000_000);
        assert_eq!(v / step(9) * step(9), v);
    }

    #[test]
    fn only_a_constant_scale_from_0_to_9() {
        assert_eq!(scale(Some(&ScalarValue::Int64(Some(9)))).unwrap(), 9);
        assert!(scale(Some(&ScalarValue::Int64(Some(10)))).is_err());
        assert!(scale(Some(&ScalarValue::Int64(Some(-1)))).is_err());
        assert!(scale(Some(&ScalarValue::Int64(None))).is_err());
        assert!(scale(None).is_err());
    }
}
