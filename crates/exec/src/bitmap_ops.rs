//! `BITMAP_AND`, `BITMAP_OR`, `BITMAP_TO_ARRAY` and
//! `BITMAP_ABSOLUTE_POSITION` (#1204).
//!
//! What Snowflake does (recorded 2026-12-30):
//!
//! - `BITMAP_AND` and `BITMAP_OR` are NULL if either side is, and then don't
//!   read the other.
//! - `BITMAP_TO_ARRAY` gives each position plus one, in the order of the bytes.
//! - `BITMAP_ABSOLUTE_POSITION(bucket, position)` is the value that
//!   `BITMAP_BUCKET_NUMBER` and `BITMAP_BIT_POSITION` cut into the two. A
//!   `FLOAT`, a string or a `VARIANT` is a `NUMBER(18,0)` as the bucket, unless
//!   it is a string constant, and a `NUMBER(4,0)` as the position.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, Decimal128Array, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};

use crate::args;
use crate::bitmap::{bitmaps, failed, position, read, written};
use crate::bitwise::{counted, is_number, wholes};
use crate::typing::IsBytes as _;
use crate::variant::Kind;
use crate::variant::json::{Json, Number};

/// The values a bitmap holds.
const BITS: i128 = 32_768;
/// `BITMAP_TO_ARRAY`, which the pass for semi-structured values knows.
pub(crate) const TO_ARRAY: &str = "bitmap_to_array";
/// The first number that a `NUMBER(38,0)` does not hold.
const LIMIT: u128 = 10_u128.pow(38);
/// The digits of a position that isn't an exact number.
const POSITION_DIGITS: u32 = 4;

/// Fails if `value`, read from an argument of the type `ty`, has more than
/// `digits`. Snowflake's error depends on the type.
fn fits(value: i128, ty: &DataType, digits: u32) -> Result<i128> {
    if value.unsigned_abs() < 10_u128.pow(digits) {
        return Ok(value);
    }
    if ty.is_floating() {
        let size = if digits > POSITION_DIGITS { 8 } else { 2 };
        #[allow(clippy::cast_precision_loss)] // Snowflake prints six digits.
        let value = crate::arith::general(value as f64);
        let message = format!(
            "Number out of representable range: type FIXED[SB{size}]({digits},0){{not null}}, \
             value {value}"
        );
        return Err(failed("100046", "22003", message));
    }
    if i64::try_from(value).is_err() {
        let error = crate::cast::numeric_not_recognized(&value.to_string());
        return Err(DataFusionError::External(Box::new(error)));
    }
    let message = format!("Numeric value '{value}' is out of range");
    Err(failed("100039", "22003", message))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    And,
    Or,
    ToArray,
    AbsolutePosition,
}

const NAMES: [(Op, &str); 4] = [
    (Op::And, "bitmap_and"),
    (Op::Or, "bitmap_or"),
    (Op::ToArray, TO_ARRAY),
    (Op::AbsolutePosition, "bitmap_absolute_position"),
];

/// The functions, to register.
pub(crate) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES.into_iter().map(|(op, name)| {
        ScalarUDF::from(Function {
            op,
            name,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    op: Op,
    name: &'static str,
    signature: Signature,
}

/// The value at `position` of the bitmap `bucket`, or `100354`. Buckets of 0 and
/// below count down.
fn absolute(bucket: i128, position: u16) -> Result<i128> {
    let position = i128::from(position);
    let value = if bucket > 0 {
        (bucket - 1)
            .checked_mul(BITS)
            .and_then(|first| first.checked_add(position + 1))
    } else {
        bucket
            .checked_mul(BITS)
            .and_then(|first| first.checked_sub(position))
    };
    value.filter(|v| v.unsigned_abs() < LIMIT).ok_or_else(|| {
        let message = format!("Invalid bucket number {bucket}.");
        failed("100354", "42P19", message)
    })
}

impl Function {
    fn combined(&self, call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
        let left = bitmaps(&call.args[0].to_array(rows)?)?;
        let right = bitmaps(&call.args[1].to_array(rows)?)?;
        let out: Vec<Option<Vec<u8>>> = left
            .into_iter()
            .zip(right)
            .map(|pair| {
                let (Some(left), Some(right)) = pair else {
                    return Ok(None);
                };
                let mut set: BTreeSet<u16> = read(&left)?.into_iter().collect();
                let right: BTreeSet<u16> = read(&right)?.into_iter().collect();
                if self.op == Op::And {
                    set.retain(|p| right.contains(p));
                } else {
                    set.extend(right);
                }
                Ok(Some(written(&set)))
            })
            .collect::<Result<_>>()?;
        let out: BinaryArray = out.iter().map(Option::as_deref).collect();
        Ok(Arc::new(out))
    }
}

/// The `ARRAY` of each row's positions, counted from 1.
fn arrays(call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
    let texts: Vec<Option<String>> = bitmaps(&call.args[0].to_array(rows)?)?
        .into_iter()
        .map(|bytes| {
            let Some(bytes) = bytes else {
                return Ok(None);
            };
            let numbers = read(&bytes)?.into_iter().map(|p| {
                Json::Number(Number::Fixed {
                    unscaled: i128::from(p) + 1,
                    scale: 0,
                })
            });
            Ok(Some(Json::Array(numbers.collect()).stored()))
        })
        .collect::<Result<_>>()?;
    Ok(Kind::Array.column(StringArray::from(texts)))
}

fn absolutes(call: &ScalarFunctionArgs, rows: usize) -> Result<ArrayRef> {
    let DataType::Decimal128(precision, _) = call.return_field.data_type() else {
        return datafusion::common::internal_err!("BITMAP_ABSOLUTE_POSITION gives a number");
    };
    let bucket_type = call.args[0].data_type();
    let position_type = call.args[1].data_type();
    let inexact = position_type.is_floating() || position_type.is_string();
    // The digits that the result's type leaves for the bucket, unless it is at
    // its widest.
    let digits = (*precision < 38).then(|| u32::from(*precision - 5));
    let buckets = wholes(&call.args[0].to_array(rows)?)?;
    let positions = wholes(&call.args[1].to_array(rows)?)?;
    let out: Vec<Option<i128>> = buckets
        .into_iter()
        .zip(positions)
        .map(|pair| match pair {
            // A position beside a NULL bucket isn't checked.
            (Some(bucket), Some(at)) => {
                let bucket = match digits {
                    Some(digits) => fits(bucket, &bucket_type, digits)?,
                    None => bucket,
                };
                let at = if inexact {
                    fits(at, &position_type, POSITION_DIGITS)?
                } else {
                    at
                };
                absolute(bucket, position(at)?).map(Some)
            }
            _ => Ok(None),
        })
        .collect::<Result<_>>()?;
    let out: Decimal128Array = out.into_iter().collect();
    Ok(Arc::new(out.with_precision_and_scale(*precision, 0)?))
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &str {
        self.name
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
        let name = self.name.to_ascii_uppercase();
        let expected = if self.op == Op::ToArray { 1 } else { 2 };
        let got = args.arg_fields.len();
        if got != expected {
            let error = args::arity(&name, expected, got);
            return Err(DataFusionError::External(Box::new(error)));
        }
        let fits = |ty: &DataType| match self.op {
            Op::AbsolutePosition => is_number(ty),
            _ => ty.is_bytes() || *ty == DataType::Null,
        };
        if !args.arg_fields.iter().all(|f| fits(f.data_type())) {
            let error = crate::variant::invalid_types(&name, &args);
            return Err(DataFusionError::External(Box::new(error)));
        }
        let ty = match self.op {
            Op::And | Op::Or => DataType::Binary,
            Op::ToArray => Kind::Array.data_type(),
            Op::AbsolutePosition => {
                // Five digits more than the bucket has, 18 if it says none.
                let constant = args.scalar_arguments.first().copied().flatten();
                let digits = match args.arg_fields[0].data_type() {
                    DataType::Decimal128(precision, _) => *precision,
                    ty if ty.is_integer() => counted(ty, constant, false),
                    // A string constant has its own digits, 18 at least.
                    ty if ty.is_string() && constant.is_some() => {
                        counted(ty, constant, false).max(18)
                    }
                    _ => 18,
                };
                DataType::Decimal128(digits.saturating_add(5).min(38), 0)
            }
        };
        let nullable = args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(self.name, ty, nullable)))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        args::result(&call.args, call.number_rows, |rows| match self.op {
            Op::And | Op::Or => self.combined(&call, rows),
            Op::ToArray => arrays(&call, rows),
            Op::AbsolutePosition => absolutes(&call, rows),
        })
    }
}
