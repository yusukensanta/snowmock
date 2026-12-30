//! Casts to `TIMESTAMP_NTZ(n)` and `TIMESTAMP_LTZ(n)`, as an engine function.
//!
//! The engine's timestamps are nanoseconds with no scale, and its `TIMESTAMP`
//! cast fails on Snowflake's `TIMESTAMP_NTZ(n)` and `TIMESTAMP_LTZ` spellings.
//! The query rewrite (`snowmock_sql`) turns `x::TIMESTAMP_NTZ(n)` into
//! `snowmock_timestamp_scale(CAST(x AS TIMESTAMP), n, false)`, and
//! `TIMESTAMP_LTZ(n)` into `snowmock_timestamp_scale(snowmock_to_ltz(x), n,
//! true)`; `TIMESTAMP` alone is `TIMESTAMP_NTZ(9)`. The inner cast does the
//! conversion and fails the way the engine always has. This function then cuts
//! the value to `n` fractional digits, gives an LTZ result the UTC zone the
//! engine's instants carry, and records `n` in the result field's metadata
//! under [`SCALE`], as a `TIME(n)` cast does ([`crate::time_scale`]).
//!
//! The scale is the cast's, whatever the input's. The value is cut, not
//! rounded, as Snowflake does (recorded in #214, as for `TIME` in #187).
//!
//! Where the session zone comes in, for a cast to or from `TIMESTAMP_LTZ`, is
//! [`crate::ltz`].

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

use crate::instants::{self, Stamp, ltz_type, ntz_type};
use crate::ltz::overflow;
use crate::now::{NTZ_SCALE, SCALE};

/// Whether `func` is the function here.
pub(crate) fn is(func: &ScalarUDF) -> bool {
    func.inner().is::<TimestampScale>()
}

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

pub(crate) const NAME: &str = "snowmock_timestamp_scale";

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
    if ltz { ltz_type() } else { ntz_type() }
}

/// Whether the engine holds a `TIMESTAMP_NTZ` or a `TIMESTAMP_LTZ` as `ty`.
fn takes(ty: &DataType) -> bool {
    matches!(Stamp::of(ty), Some(Stamp::Ntz | Stamp::Ltz))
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
        if !takes(input.data_type()) {
            return internal_err!("{NAME} takes a timestamp, not {}", input.data_type());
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
        let (scale, ltz) = (scale(Some(scale_arg))?, zoned(Some(ltz_arg))?);
        if !takes(&value.data_type()) {
            return internal_err!("{NAME} takes a timestamp, not {}", value.data_type());
        }
        let is_scalar = matches!(value, ColumnarValue::Scalar(_));
        let array = value.to_array(if is_scalar { 1 } else { args.number_rows })?;
        let cut = instants::values(&array)?.map(|v| Ok(v.map(|v| instants::cut(v, scale))));
        let out = instants::column(ltz, cut, overflow)?;
        Ok(if is_scalar {
            ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?)
        } else {
            ColumnarValue::Array(out)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
