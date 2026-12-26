//! `WIDTH_BUCKET(x, min, max, n)`: which of `n` equal parts of the range from
//! `min` to `max` holds `x`, from 1, with 0 before the range and `n + 1` from
//! its end on. A range from a larger to a smaller number counts downwards.
//!
//! Recorded on Snowflake 2026-12-26 (#569): `n` is rounded to a whole number,
//! which has to be positive, and `min` differs from `max`, or the call fails
//! with `100150`.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array, StringArray};
use arrow::compute::{CastOptions, cast, cast_with_options};
use arrow::datatypes::{DataType, Decimal128Type, Field, FieldRef, Float64Type, i256};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::args;
use crate::bitwise::{is_number, wholes};

const NAME: &str = "width_bucket";

pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(WidthBucket {
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct WidthBucket {
    signature: Signature,
}

fn failed(error: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// The places after the point that a string or a `FLOAT` among decimals counts.
const PLACES: i8 = 12;

/// The places of the decimal numbers of type `ty`.
fn places(ty: &DataType) -> i8 {
    match ty {
        DataType::Decimal128(_, scale) => *scale,
        ty if ty.is_string() => PLACES,
        _ => 0,
    }
}

/// `array` as `to`, where a text that is no such number fails with `100038`.
fn exact(array: &ArrayRef, to: &DataType) -> Result<ArrayRef> {
    let options = CastOptions {
        safe: false,
        ..CastOptions::default()
    };
    cast_with_options(array, to, &options).map_err(|e| {
        let texts = cast(array, &DataType::Utf8).ok();
        let texts = texts.as_ref().map(AsArray::as_string::<i32>);
        let wrong = texts.and_then(|texts| {
            let mut texts = texts.iter().flatten();
            texts.find(|text| {
                let one: ArrayRef = Arc::new(StringArray::from(vec![*text]));
                cast_with_options(&one, to, &options).is_err()
            })
        });
        wrong.map_or_else(
            || e.into(),
            |text| failed(crate::cast::numeric_not_recognized(text)),
        )
    })
}

/// The values of `array` in units of `10^-scale`.
fn units(array: &ArrayRef, scale: i8) -> Result<Vec<Option<i256>>> {
    let ten = |by: i8| i256::from_i128(10).wrapping_pow(u32::try_from(by).unwrap_or(0));
    let array = if array.data_type().is_string() {
        exact(array, &DataType::Decimal128(38, PLACES))?
    } else if matches!(array.data_type(), DataType::Decimal128(..)) {
        Arc::clone(array)
    } else {
        cast(array, &DataType::Decimal128(38, 0))?
    };
    let factor = ten(scale - places(array.data_type()));
    let values = array.as_primitive::<Decimal128Type>().iter();
    Ok(values
        .map(|v| v.map(|v| i256::from_i128(v).wrapping_mul(factor)))
        .collect())
}

/// Which part holds `x`, for any order of `min` and `max`.
fn bucket<T: Copy + PartialOrd>(x: T, min: T, max: T, n: i128, inside: impl Fn() -> i128) -> i128 {
    let (before, after) = if min < max {
        (x < min, x >= max)
    } else {
        (x > min, x <= max)
    };
    if before {
        0
    } else if after {
        n.saturating_add(1)
    } else {
        inside()
    }
}

/// `100150`.
fn invalid(n: i128, min: &str, max: &str) -> DataFusionError {
    let message = format!(
        "Invalid argument for width bucket function, want {n} (num_buckets) > 0 and {min} \
         (min_value) != {max} (max_value)"
    );
    failed(SfError::new("100150", "22000", message))
}

/// The number `value` in units of `10^-scale`, without zeros at its end.
fn text(value: i256, scale: i8) -> String {
    let digits = value.to_string();
    let (sign, digits) = digits.split_at(usize::from(digits.starts_with('-')));
    let scale = usize::try_from(scale).unwrap_or(0);
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (whole, rest) = digits.split_at(digits.len() - scale);
    let rest = rest.trim_end_matches('0');
    let point = if rest.is_empty() { "" } else { "." };
    format!("{sign}{whole}{point}{rest}")
}

/// The part of each row.
fn buckets(call: &ScalarFunctionArgs, rows: usize) -> Result<Vec<Option<i128>>> {
    let arrays = call
        .args
        .iter()
        .map(|a| a.to_array(rows))
        .collect::<Result<Vec<_>>>()?;
    let n = wholes(&arrays[3])?;
    if arrays[..3].iter().any(|a| a.data_type().is_floating()) {
        let floats = arrays[..3]
            .iter()
            .map(|a| exact(a, &DataType::Float64))
            .collect::<Result<Vec<_>>>()?;
        let values: Vec<_> = floats
            .iter()
            .map(AsArray::as_primitive::<Float64Type>)
            .collect();
        return (0..rows)
            .map(|row| {
                let Some(n) = n[row].filter(|_| values.iter().all(|v| v.is_valid(row))) else {
                    return Ok(None);
                };
                let [x, min, max] = [0, 1, 2].map(|i| values[i].value(row));
                if n <= 0 || (min - max).abs() == 0.0 {
                    return Err(invalid(n, &min.to_string(), &max.to_string()));
                }
                // Not recorded, and the parts of such a range can't be computed.
                if !(max - min).is_finite() {
                    let what = "WIDTH_BUCKET over a range that isn't finite";
                    return Err(failed(SfError::not_supported(what)));
                }
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let inside = || {
                    let part = ((x - min) * n as f64 / (max - min)).floor() as i128;
                    part.saturating_add(1)
                };
                Ok(Some(bucket(x, min, max, n, inside)))
            })
            .collect();
    }
    let scale = arrays[..3].iter().map(|a| places(a.data_type())).max();
    let scale = scale.unwrap_or(0);
    let values = arrays[..3]
        .iter()
        .map(|a| units(a, scale))
        .collect::<Result<Vec<_>>>()?;
    (0..rows)
        .map(|row| {
            let (Some(n), Some(x), Some(min), Some(max)) =
                (n[row], values[0][row], values[1][row], values[2][row])
            else {
                return Ok(None);
            };
            if n <= 0 || min == max {
                return Err(invalid(n, &text(min, scale), &text(max, scale)));
            }
            let part = x.wrapping_sub(min).checked_mul(i256::from_i128(n));
            let part = part.and_then(|p| p.checked_div(max.wrapping_sub(min)));
            let part = part.and_then(i256::to_i128);
            // Outside the range the part isn't needed.
            let found = bucket(x, min, max, n, || part.map_or(-1, |p| p.saturating_add(1)));
            if found < 0 {
                let what = "WIDTH_BUCKET with numbers of this size";
                return Err(failed(SfError::not_supported(what)));
            }
            Ok(Some(found))
        })
        .collect()
}

impl ScalarUDFImpl for WidthBucket {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        Ok(types.to_vec())
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let name = NAME.to_ascii_uppercase();
        let got = args.arg_fields.len();
        if got != 4 {
            return Err(failed(args::arity(&name, 4, got)));
        }
        if !args.arg_fields.iter().all(|f| is_number(f.data_type())) {
            return Err(failed(crate::variant::invalid_types(&name, &args)));
        }
        // As many digits as the number of parts has, and 2 at least.
        let n = args.arg_fields[3].data_type();
        let constant = args.scalar_arguments[3].and_then(|v| v.cast_to(&DataType::Utf8).ok());
        let constant = constant.and_then(|v| v.try_as_str().flatten().map(str::len));
        let digits = match n {
            DataType::Decimal128(p, s) => p.saturating_sub(u8::try_from(*s).unwrap_or(0)),
            _ => constant.map_or(18, |n| u8::try_from(n).unwrap_or(38)),
        };
        let ty = DataType::Decimal128(digits.clamp(2, 38), 0);
        Ok(Arc::new(Field::new(NAME, ty, true)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| {
            let DataType::Decimal128(precision, _) = call.return_field.data_type() else {
                return datafusion::common::internal_err!("{NAME} gives a number");
            };
            let buckets: Decimal128Array = buckets(&call, rows)?.into_iter().collect();
            Ok(Arc::new(buckets.with_precision_and_scale(*precision, 0)?))
        })
    }
}
