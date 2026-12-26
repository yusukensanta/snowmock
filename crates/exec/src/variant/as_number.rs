//! `AS_NUMBER(v, p, s)` and `AS_DECIMAL`: the exact number in a `VARIANT` as
//! `NUMBER(p,s)`, `NUMBER(38,0)` by default, rounded half away from zero. A
//! value of any other kind, a double too, gives NULL (recorded 2026-12-26).

use std::sync::Arc;

use arrow::array::{Array, Decimal128Array};
use arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use snowmock_core::SfError;

use super::Kind;
use super::arrays::arity;
use super::flatten::wrong_type;
use super::functions::{out_of_range, values};
use super::json::{Json, Number};

const NAMES: [&str; 2] = ["as_number", "as_decimal"];
const MOST: u8 = 38;

pub(super) fn is_ours(name: &str) -> bool {
    NAMES.contains(&name)
}

/// The functions to register in every engine session.
pub(super) fn functions() -> impl Iterator<Item = ScalarUDF> {
    NAMES.into_iter().map(|name| {
        ScalarUDF::from(AsNumber {
            name,
            signature: Signature::one_of(
                vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
                Volatility::Immutable,
            ),
        })
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct AsNumber {
    name: &'static str,
    signature: Signature,
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn invalid(code: &str, message: impl std::fmt::Display) -> DataFusionError {
    let message = format!("SQL compilation error:\n{message}");
    sf(SfError::new(code, "22023", message))
}

impl AsNumber {
    fn shown(&self) -> String {
        self.name.to_ascii_uppercase()
    }

    /// The constant argument at `place`, a whole number from 0 to `most`.
    fn digits(&self, args: &ReturnFieldArgs, place: usize, most: u8) -> Result<Option<u8>> {
        let Some(field) = args.arg_fields.get(place) else {
            return Ok(None);
        };
        let name = self.shown();
        let argument = format!("argument {} to function {name} needs to be", place + 1);
        let Some(value) = args.scalar_arguments.get(place).copied().flatten() else {
            let found = field.name().to_uppercase();
            let message = format!("{argument} constant, found '{found}'");
            return Err(invalid("001015", message));
        };
        let whole = match value {
            ScalarValue::Decimal128(Some(v), _, 0) => i64::try_from(*v).ok(),
            ScalarValue::Int64(v) => *v,
            _ => None,
        };
        let Some(whole) = whole else {
            let found = match value.try_as_str() {
                Some(Some(text)) => format!("'{text}'"),
                _ => value.to_string().to_lowercase(),
            };
            let message = format!("{argument} an integer, found: '{found}'");
            return Err(invalid("001016", message));
        };
        let digits = u8::try_from(whole).ok().filter(|n| *n <= most);
        digits.map(Some).ok_or_else(|| {
            let parameter = ["?, precision...", "?, ?, scale"][place - 1];
            let message = format!("invalid value [{whole}] for parameter '{name}({parameter})'");
            invalid("001008", message)
        })
    }
}

/// `number` with `scale` digits after the point; `None` where that takes more
/// digits than there are.
fn rounded(number: Number, scale: u8) -> Option<i128> {
    let Number::Fixed {
        unscaled,
        scale: own,
    } = number
    else {
        return None;
    };
    if own <= scale {
        return unscaled.checked_mul(10_i128.checked_pow(u32::from(scale - own))?);
    }
    // More digits than an `i128` has: less than half of the last place.
    let Some(unit) = 10_i128.checked_pow(u32::from(own - scale)) else {
        return Some(0);
    };
    let (whole, rest) = (unscaled / unit, unscaled % unit);
    let up = rest.unsigned_abs() >= unit.unsigned_abs() / 2;
    Some(whole + if up { unscaled.signum() } else { 0 })
}

impl ScalarUDFImpl for AsNumber {
    fn name(&self) -> &'static str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let count = args.arg_fields.len();
        if !(1..=3).contains(&count) {
            return Err(sf(arity(self.name, count.clamp(1, 3), count)));
        }
        let value = args.arg_fields[0].data_type();
        if Kind::of(value) != Some(Kind::Variant) {
            let constant = args.scalar_arguments.first().copied().flatten();
            let parameter = format!("{}(variantValue...)", self.shown());
            return Err(wrong_type(value, constant, &parameter));
        }
        let precision = self.digits(&args, 1, MOST)?.unwrap_or(MOST);
        if precision == 0 {
            let what = format!("{} with a precision of 0", self.shown());
            return Err(sf(SfError::not_supported(what)));
        }
        let scale = self.digits(&args, 2, precision)?.unwrap_or(0);
        let scale = i8::try_from(scale).unwrap_or_default();
        let ty = DataType::Decimal128(precision, scale);
        Ok(Arc::new(Field::new(self.name, ty, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let ty = args.return_field.data_type().clone();
        let DataType::Decimal128(precision, scale) = ty else {
            return datafusion::common::internal_err!("{} gives a NUMBER", self.name);
        };
        let Some(value) = args.args.first() else {
            return datafusion::common::internal_err!("{} takes a value", self.name);
        };
        let scale = scale.unsigned_abs();
        let limit = 10_u128.pow(u32::from(precision));
        let number = |value: Option<Json>| match value {
            Some(Json::Number(number @ Number::Fixed { scale: own, .. })) => {
                match rounded(number, scale) {
                    Some(v) if v.unsigned_abs() < limit => Ok(Some(v)),
                    // The message has the rounded number.
                    Some(v) if own > scale => {
                        Err(sf(out_of_range(Number::Fixed { unscaled: v, scale })))
                    }
                    _ => Err(sf(out_of_range(number))),
                }
            }
            _ => Ok(None),
        };
        let column = values(&value.to_array(args.number_rows)?).map_err(sf)?;
        let column: Decimal128Array = column
            .into_iter()
            .map(number)
            .collect::<Result<Vec<_>>>()?
            .into();
        Ok(ColumnarValue::Array(Arc::new(
            column.with_data_type(args.return_field.data_type().clone()),
        )))
    }
}
