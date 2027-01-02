//! What the engine's casts to a number don't do as Snowflake's.
//!
//! A cast of a text to `NUMBER` or `FLOAT` keeps the engine's cast, over
//! [`cast_of_text`], which writes such a text the way the engine reads it and
//! leaves any other alone. So `.` and `e3` are 0 and `1e` is 1 as a `NUMBER`,
//! and a `FLOAT` also reads hexadecimal (`0x1A`) and the suffixes `d` and `f`
//! (recorded on Snowflake 2026-12-26, `recorded_calls/conversions.txt`).
//!
//! A `FLOAT` cast to `NUMBER` rounds the exact binary value, so `2.675`, which
//! is a little less, is `2.67`; the engine multiplies by 100 first and gives
//! `2.68`. [`cast_of_float`] does it.

use std::borrow::Cow;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Decimal128Array, StringArray};
use arrow::datatypes::{DataType, Field, FieldRef};
use arrow::datatypes::{Float64Type, i256};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility, lit,
};

use snowmock_core::SfError;

use crate::args::{self, Texts};
use crate::{as_text, cast};

pub(crate) const NAME: &str = "snowmock_number_text";

/// Whether `text` is a `NUMBER` without any digit before the exponent, or with an
/// exponent without digits, and if so the text that the engine reads for it.
fn fixed(text: &str) -> Option<Cow<'_, str>> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        // The message shows no spaces.
        return (!text.is_empty()).then_some(Cow::Borrowed(""));
    }
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let whole = digits(unsigned);
    let mut rest = &unsigned[whole..];
    let mut fraction = 0;
    let point = rest.starts_with('.');
    if point {
        fraction = digits(&rest[1..]);
        rest = &rest[1 + fraction..];
    }
    let number = whole + fraction > 0;
    let mantissa = &trimmed[..trimmed.len() - rest.len()];
    let mut exponent = false;
    if let Some(after) = rest.strip_prefix(['e', 'E']) {
        let sign = after.starts_with(['+', '-']);
        let after_sign = if sign { &after[1..] } else { after };
        if digits(after_sign) != after_sign.len() {
            return None;
        }
        // `1e` and `1e+` are 1; `1e-` and `e+` are no number.
        if after_sign.is_empty() && sign && (after.starts_with('-') || !number) {
            return None;
        }
        exponent = true;
        if after_sign.is_empty() && number {
            return Some(Cow::Borrowed(mantissa));
        }
    } else if !rest.is_empty() {
        return None;
    }
    (!number && (point || exponent)).then_some(Cow::Borrowed("0"))
}

/// Whether `text` is a `FLOAT` in one of the forms the engine doesn't read, and
/// if so the text that it reads for it. A suffix is read only by a cast, not for
/// a value that is stored (`suffix`).
fn float(text: &str, suffix: bool) -> Option<Cow<'_, str>> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return (!text.is_empty()).then_some(Cow::Borrowed(""));
    }
    let (negative, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    // A `+` before `0x` is no number.
    if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        let value = hexadecimal(hex)?;
        let value = if negative { -value } else { value };
        return Some(Cow::Owned(format!("{value:?}")));
    }
    if !suffix {
        return None;
    }
    let number = trimmed.strip_suffix(['d', 'D', 'f', 'F'])?;
    // A suffix follows digits only, not `inf` or `nan`.
    let digit = number.ends_with(|c: char| c.is_ascii_digit() || c == '.');
    (digit && number.parse::<f64>().is_ok()).then_some(Cow::Borrowed(number))
}

/// The number that the hexadecimal `text` after `0x` says, such as `1a.8p3`.
fn hexadecimal(text: &str) -> Option<f64> {
    let (mantissa, exponent) = match text.split_once(['p', 'P']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let mut value = 0.0_f64;
    for c in whole.chars() {
        value = value * 16.0 + f64::from(c.to_digit(16)?);
    }
    let mut place = 1.0_f64;
    for c in fraction.chars() {
        place /= 16.0;
        value += f64::from(c.to_digit(16)?) * place;
    }
    Some(value * 2.0_f64.powi(exponent))
}

pub(crate) fn read(text: &str, is_float: bool) -> Option<Cow<'_, str>> {
    if is_float {
        float(text, true)
    } else {
        fixed(text)
    }
}

/// What `array` is for a column of type `to`, where the engine's cast isn't
/// Snowflake's: the numbers of a `FLOAT` for a `NUMBER`, or texts written as
/// the engine reads them.
pub(crate) fn stored(array: &ArrayRef, to: &DataType, safe: bool) -> Result<Option<ArrayRef>> {
    let from = array.data_type();
    let is_float = to.is_floating();
    if let DataType::Decimal128(precision, scale) = *to
        && from.is_floating()
    {
        let numbers = FloatToNumber::new(precision, scale, false);
        return numbers.cast(array, safe).map(Some);
    }
    let is_number = is_float || matches!(to, DataType::Decimal128(..));
    if !(is_number && from.is_string()) {
        return Ok(None);
    }
    let text = Texts::new(&ColumnarValue::Array(Arc::clone(array)))?;
    let values: StringArray = (0..array.len())
        .map(|row| {
            let text = text.get(row)?;
            let read = if is_float {
                float(text, false)
            } else {
                fixed(text)
            };
            Some(read.unwrap_or(Cow::Borrowed(text)))
        })
        .collect();
    Ok(Some(Arc::new(values)))
}

/// `value`, a text, as the engine's cast to a `FLOAT` (`is_float`) or a `NUMBER`
/// reads it.
pub(crate) fn cast_of_text(value: Expr, is_float: bool) -> Expr {
    if let Expr::Literal(constant, metadata) = &value
        && let Some(Some(text)) = constant.try_as_str()
    {
        return match read(text, is_float) {
            Some(text) => Expr::Literal(ScalarValue::from(text.as_ref()), metadata.clone()),
            None => value,
        };
    }
    if matches!(&value, Expr::ScalarFunction(f) if f.func.name() == NAME) {
        return value;
    }
    function().call(vec![value, lit(is_float)])
}

/// The function that [`cast_of_text`] plans, to register in every session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(NumberText {
        signature: Signature::any(2, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NumberText {
    signature: Signature,
}

impl ScalarUDFImpl for NumberText {
    fn name(&self) -> &'static str {
        NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let text = &args.arg_fields[0];
        let field = Field::new(NAME, DataType::Utf8, text.is_nullable());
        Ok(Arc::new(field.with_metadata(text.metadata().clone())))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let text = Texts::new(&call.args[0])?;
        let is_float = matches!(
            &call.args[1],
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true)))
        );
        if let Texts::Many(texts) = &text {
            return Ok(ColumnarValue::Array(read_all(texts, is_float)));
        }
        args::result(&call.args, call.number_rows, |rows| {
            let values: StringArray = (0..rows)
                .map(|row| {
                    let text = text.get(row)?;
                    Some(read(text, is_float).unwrap_or(Cow::Borrowed(text)))
                })
                .collect();
            Ok(Arc::new(values) as Arc<dyn Array>)
        })
    }
}

/// `texts` as the engine's cast reads them. Nearly every column is read as it
/// is, and is then passed on instead of copied (#1274).
fn read_all(texts: &StringArray, is_float: bool) -> ArrayRef {
    let mut all = texts.iter().flatten();
    if all.all(|text| read(text, is_float).is_none()) {
        return Arc::new(texts.clone());
    }
    let values: StringArray = texts
        .iter()
        .map(|text| text.map(|text| read(text, is_float).unwrap_or(Cow::Borrowed(text))))
        .collect();
    Arc::new(values)
}

pub(crate) const FLOAT: &str = "snowmock_float_to_number";

/// `value` times ten to the `scale`, rounded half away from zero from all its
/// binary digits; `None` for no number or one past 128 bits.
fn scaled(value: f64, scale: u8) -> Option<i128> {
    if !value.is_finite() {
        return None;
    }
    // `value` is `mantissa * 2^exponent`.
    let bits = value.to_bits();
    let biased = i32::try_from((bits >> 52) & 0x7ff).ok()?;
    let fraction = bits & ((1 << 52) - 1);
    let mantissa = if biased == 0 {
        fraction
    } else {
        fraction | (1 << 52)
    };
    let exponent = biased.max(1) - 1075;
    // Under 2^53 times under 2^127, so it fits 256 bits.
    let product = i256::from_i128(10_i128.checked_pow(u32::from(scale))?)
        .checked_mul(i256::from_i128(i128::from(mantissa)))?;
    let number = if exponent >= 0 {
        let factor = 1_i128.checked_shl(u32::try_from(exponent).ok()?);
        let factor = factor.filter(|f| exponent < 127 && *f > 0);
        match factor {
            Some(factor) => product.checked_mul(i256::from_i128(factor))?,
            None if product == i256::ZERO => product,
            None => return None,
        }
    } else {
        match u8::try_from(-exponent) {
            // The half is added before the digits after the point are dropped.
            Ok(places) if places < 200 => (product + (i256::ONE << (places - 1))) >> places,
            // Less than half of the last place.
            _ => i256::ZERO,
        }
    };
    let number = number.to_i128()?;
    Some(if value < 0.0 { -number } else { number })
}

/// `value`, a `FLOAT`, cast to `NUMBER(precision, scale)`; NULL where it
/// doesn't fit if `try_`.
pub(crate) fn cast_of_float(value: Expr, precision: u8, scale: i8, try_: bool) -> Expr {
    let constant = value.column_refs().is_empty();
    ScalarUDF::from(FloatToNumber::new(precision, scale, constant)).call(vec![value, lit(try_)])
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct FloatToNumber {
    precision: u8,
    scale: i8,
    /// Whether the message calls the source `not null`.
    constant: bool,
    signature: Signature,
}

impl FloatToNumber {
    fn new(precision: u8, scale: i8, constant: bool) -> Self {
        Self {
            precision,
            scale,
            constant,
            signature: Signature::any(2, Volatility::Immutable),
        }
    }

    /// The numbers of `values`; NULL for one that doesn't fit if `try_`.
    fn cast(&self, values: &ArrayRef, try_: bool) -> Result<ArrayRef> {
        let values = arrow::compute::cast(values, &DataType::Float64)?;
        let numbers = values.as_primitive::<Float64Type>().iter().map(|value| {
            let Some(value) = value else { return Ok(None) };
            match self.number(value) {
                Err(_) if try_ => Ok(None),
                number => number.map(Some),
            }
        });
        let numbers: Decimal128Array = numbers.collect::<Result<Vec<_>>>()?.into();
        let ty = DataType::Decimal128(self.precision, self.scale);
        Ok(Arc::new(numbers.with_data_type(ty)))
    }

    fn number(&self, value: f64) -> Result<i128> {
        let limit = 10_u128.pow(u32::from(self.precision));
        let fits = scaled(value, self.scale.unsigned_abs()).filter(|v| v.unsigned_abs() < limit);
        fits.ok_or_else(|| {
            let width = cast::width_of_precision(usize::from(self.precision));
            let null = if self.constant {
                "not null"
            } else {
                "nullable"
            };
            let shown = as_text::float(value).to_ascii_lowercase();
            let message = format!(
                "Number out of representable range: type FIXED[SB{width}]({},{}){{{null}}}, value \
                 {shown}",
                self.precision, self.scale
            );
            let error = SfError::new("100046", "22003", message);
            DataFusionError::External(Box::new(error))
        })
    }
}

impl ScalarUDFImpl for FloatToNumber {
    fn name(&self) -> &'static str {
        FLOAT
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Decimal128(self.precision, self.scale))
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let value = &args.arg_fields[0];
        let try_ = !matches!(
            args.scalar_arguments[1],
            Some(ScalarValue::Boolean(Some(false)))
        );
        let ty = DataType::Decimal128(self.precision, self.scale);
        let field = Field::new(FLOAT, ty, try_ || value.is_nullable());
        Ok(Arc::new(field.with_metadata(value.metadata().clone())))
    }

    fn invoke_with_args(&self, call: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let try_ = matches!(
            &call.args[1],
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true)))
        );
        args::result(&call.args, call.number_rows, |rows| {
            self.cast(&call.args[0].to_array(rows)?, try_)
        })
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::{Array, AsArray, StringArray};

    use super::{fixed, float, read_all, scaled};

    #[test]
    fn a_column_that_is_read_as_it_is_is_not_copied() {
        let texts = StringArray::from(vec![Some("12"), None, Some("abc"), Some(""), Some("1.5")]);
        for is_float in [false, true] {
            let read = read_all(&texts, is_float);
            let read = read.as_string::<i32>();
            assert_eq!(read, &texts);
            assert_eq!(read.value_data().as_ptr(), texts.value_data().as_ptr());
        }
        // One text to rewrite, in a slice: the others stay, and so do the NULLs.
        let texts = StringArray::from(vec![Some("7"), Some("1"), None, Some("."), Some("x")]);
        let read = read_all(&texts.slice(1, 4), false);
        let expected = StringArray::from(vec![Some("1"), None, Some("0"), Some("x")]);
        assert_eq!(read.as_string::<i32>(), &expected);
        assert_eq!(read.len(), 4);
    }

    #[test]
    fn a_float_is_rounded_from_its_binary_value() {
        for (value, scale, number) in [
            (2.675, 2, 267),
            (1.005, 2, 100),
            (2.5, 0, 3),
            (-2.5, 0, -3),
            (0.5, 0, 1),
            (0.499_999_999_999_999_94, 0, 0),
            (1e23, 0, 99_999_999_999_999_991_611_392),
            (0.1, 20, 10_000_000_000_000_000_555),
        ] {
            assert_eq!(scaled(value, scale), Some(number), "{value}");
        }
        assert_eq!(scaled(f64::NAN, 0), None);
        assert_eq!(scaled(1e40, 0), None);
        assert_eq!(scaled(f64::MAX, 37), None);
        assert_eq!(scaled(f64::MIN_POSITIVE, 37), Some(0));
        assert_eq!(scaled(5e-324, 0), Some(0));
        assert_eq!(scaled(0.0, 37), Some(0));
        assert_eq!(scaled(-1e22, 0), Some(-10_000_000_000_000_000_000_000));
        assert_eq!(scaled(1e-37, 37), Some(1));
    }

    #[test]
    fn numbers_without_digits() {
        for text in [".", "e3", "e", "E", "-e", "-.", "+.", ".e", ".e+3", ".e5"] {
            assert_eq!(fixed(text).as_deref(), Some("0"), "{text}");
        }
        assert_eq!(fixed("1e").as_deref(), Some("1"));
        assert_eq!(fixed(" 1.e+ ").as_deref(), Some("1."));
        for text in [
            "e+", "5e-", "..", "1.2.3", "e1.5", "-", "+", "", "abc", "1e3", "12.5",
        ] {
            assert_eq!(fixed(text), None, "{text}");
        }
    }

    #[test]
    fn floats_in_hexadecimal_and_with_a_suffix() {
        for (text, read) in [
            ("0x1A", "26.0"),
            ("-0x1A", "-26.0"),
            ("0X1a.8", "26.5"),
            ("0x1p3", "8.0"),
            ("0x1p-2", "0.25"),
            ("0x.8", "0.5"),
            ("0x1.", "1.0"),
            ("0x1d", "29.0"),
            ("1d", "1"),
            (" .5f ", ".5"),
            ("1e3d", "1e3"),
        ] {
            assert_eq!(float(text, true).as_deref(), Some(read), "{text}");
        }
        for text in [
            "+0x1A", "0x", "0x1p", "d", ".d", "infd", "NaNf", "1dd", "1 d", "1L", "1.5", "inf",
        ] {
            assert_eq!(float(text, true), None, "{text}");
        }
        for text in ["1d", "1.5f"] {
            assert_eq!(float(text, false), None, "{text}");
        }
    }
}
