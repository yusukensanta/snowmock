//! Casts to `TIMESTAMP_NTZ(n)` and `TIMESTAMP_LTZ(n)`, as an engine function.
//!
//! The engine's timestamps are nanoseconds with no scale, and its `TIMESTAMP`
//! cast fails on Snowflake's `TIMESTAMP_NTZ(n)` and `TIMESTAMP_LTZ` spellings.
//! The query rewrite (`snowmock_sql`) turns `x::TIMESTAMP_NTZ(n)` into
//! `snowmock_timestamp_scale(CAST(x AS TIMESTAMP), n, false)`, and
//! `TIMESTAMP_LTZ(n)` likewise with `true`; `TIMESTAMP` alone is
//! `TIMESTAMP_NTZ(9)`. The engine's cast does the conversion and fails the way
//! it always has. This function then cuts the value to `n` fractional digits,
//! gives an LTZ result the UTC zone the engine's instants carry, and records
//! `n` in the result field's metadata under [`SCALE`], as a `TIME(n)` cast
//! does ([`crate::time_scale`]).
//!
//! The scale is the cast's, whatever the input's. The value is cut, not
//! rounded: Snowflake's choice was not recorded for timestamps (#162), so this
//! follows what #187 recorded for `TIME`.
//!
//! The session time zone is UTC here, so a wall time and an instant are the
//! same number of nanoseconds.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Array, AsArray};
use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit, TimestampNanosecondType};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

use crate::now::{NTZ_SCALE, SCALE};

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(TimestampScale {
        signature: Signature::any(3, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TimestampScale {
    signature: Signature,
}

const NAME: &str = "snowmock_timestamp_scale";

/// The scale argument, which the rewrite writes as a literal from 0 to 9.
fn scale(arg: Option<&ScalarValue>) -> Result<u32> {
    let Some(ScalarValue::Int64(Some(n))) = arg else {
        return internal_err!("{NAME} takes a constant scale");
    };
    match u32::try_from(*n) {
        Ok(n) if n <= 9 => Ok(n),
        _ => internal_err!("{NAME}: scale {n} is outside 0-9"),
    }
}

/// Whether the result is `TIMESTAMP_LTZ`, from the constant flag argument.
fn zoned(arg: Option<&ScalarValue>) -> Result<bool> {
    let Some(ScalarValue::Boolean(Some(b))) = arg else {
        return internal_err!("{NAME} takes a constant flag");
    };
    Ok(*b)
}

fn result_type(ltz: bool) -> DataType {
    DataType::Timestamp(TimeUnit::Nanosecond, ltz.then(|| Arc::from("UTC")))
}

/// `v` cut to a multiple of `step` nanoseconds, rounding toward the past.
fn cut(v: i64, step: i64) -> i64 {
    v.div_euclid(step) * step
}

impl ScalarUDFImpl for TimestampScale {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let scale = scale(args.scalar_arguments.get(1).copied().flatten())?;
        let ltz = zoned(args.scalar_arguments.get(2).copied().flatten())?;
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{NAME} takes three arguments");
        };
        if !matches!(
            input.data_type(),
            DataType::Timestamp(TimeUnit::Nanosecond, _)
        ) {
            return internal_err!("{NAME} takes a Timestamp(ns), not {}", input.data_type());
        }
        let mut entries = BTreeMap::from([(SCALE.to_string(), scale.to_string())]);
        if !ltz {
            entries.insert(NTZ_SCALE.to_string(), scale.to_string());
        }
        let metadata: FieldMetadata = entries.into();
        Ok(Arc::new(metadata.add_to_field(Field::new(
            NAME,
            result_type(ltz),
            input.is_nullable(),
        ))))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value, scale_arg, ltz_arg] = args.args.as_slice() else {
            return internal_err!("{NAME} takes three arguments");
        };
        let (ColumnarValue::Scalar(scale_arg), ColumnarValue::Scalar(ltz_arg)) =
            (scale_arg, ltz_arg)
        else {
            return internal_err!("{NAME} takes a constant scale");
        };
        let step = 10_i64.pow(9 - scale(Some(scale_arg))?);
        let tz = zoned(Some(ltz_arg))?.then(|| Arc::<str>::from("UTC"));
        Ok(match value {
            ColumnarValue::Scalar(ScalarValue::TimestampNanosecond(v, _)) => ColumnarValue::Scalar(
                ScalarValue::TimestampNanosecond(v.map(|v| cut(v, step)), tz),
            ),
            ColumnarValue::Array(array)
                if matches!(
                    array.data_type(),
                    DataType::Timestamp(TimeUnit::Nanosecond, _)
                ) =>
            {
                let cut = array
                    .as_primitive::<TimestampNanosecondType>()
                    .unary::<_, TimestampNanosecondType>(|v| cut(v, step))
                    .with_timezone_opt(tz);
                ColumnarValue::Array(Arc::new(cut))
            }
            other => {
                return internal_err!("{NAME} takes a Timestamp(ns), not {}", other.data_type());
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn values_are_cut_toward_the_past() {
        let v = 1_704_164_645_987_654_321;
        assert_eq!(cut(v, 1_000_000), 1_704_164_645_987_000_000);
        assert_eq!(cut(v, 1_000_000_000), 1_704_164_645_000_000_000);
        assert_eq!(cut(v, 1), v);
        // Before 1970 the cut still goes to the earlier instant.
        assert_eq!(cut(-1, 1_000_000_000), -1_000_000_000);
    }

    #[test]
    fn only_a_constant_scale_from_0_to_9() {
        assert_eq!(scale(Some(&ScalarValue::Int64(Some(9)))).unwrap(), 9);
        assert!(scale(Some(&ScalarValue::Int64(Some(10)))).is_err());
        assert!(scale(Some(&ScalarValue::Int64(None))).is_err());
        assert!(scale(None).is_err());
        assert!(zoned(Some(&ScalarValue::Boolean(Some(true)))).unwrap());
        assert!(zoned(None).is_err());
    }
}
