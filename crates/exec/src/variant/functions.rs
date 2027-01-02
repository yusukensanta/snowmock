//! The engine functions over semi-structured values.
//!
//! | Function | Result |
//! | --- | --- |
//! | `parse_json(text [, 'd' or 's'])` | the `VARIANT` the JSON text describes |
//! | `to_variant(x)` | `x` as a `VARIANT` (also `x::VARIANT`) |
//! | `to_object(x)` | the `OBJECT` inside `x` (also `x::OBJECT`) |
//! | `to_array(x)` | the `ARRAY` inside `x`, or `x` as its one element (also `x::ARRAY`) |
//! | `to_json(v)` | the value's JSON text |
//! | `snowmock_variant_scalar(v, target)` | the value as text that the engine's cast to `target` reads ([`super::rewrite`]) |

use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray, StringArray, StringBuilder};
use arrow::compute::cast;
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Field, FieldRef, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, Time64NanosecondType, TimeUnit, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use datafusion::prelude::lit;
use snowmock_core::{SfError, SfResult, SfType, Value};

use crate::detect;
use crate::format_funcs::{self, Target};
use crate::instants::{self, Stamp};
use crate::session_formats::{OWN_TEXT, Storing};
use crate::sized::{self, Encoding};
use crate::{timestamp_tz, uuid_type};

use super::arrays::invalid_types;
use super::json::{self, Duplicates, Json, Number};
use super::typed::{Scale, Typed};
use super::{Kind, failed_cast, text_at};
use crate::format_funcs::scale_of;

pub(super) const PARSE_JSON: &str = "parse_json";
pub(super) const TO_VARIANT: &str = "to_variant";
pub(super) const TO_OBJECT: &str = "to_object";
pub(super) const TO_ARRAY: &str = "to_array";
pub(super) const TO_JSON: &str = "to_json";
pub(crate) const SCALAR: &str = "snowmock_variant_scalar";
/// The zone of a call that has not been given the session's ([`set_zone`]).
const DEFAULT_ZONE: &str = "+00:00";
/// A `TIMESTAMP_LTZ` as a `VARIANT`, with the offset that a time zone, the
/// second argument, has at that moment. The pass over the plan puts it around
/// each `TIMESTAMP_LTZ` that becomes a part of a value.
pub(super) const LTZ: &str = "snowmock_variant_ltz";
/// What the service wraps each value of an `INSERT … VALUES` in that goes to a
/// semi-structured column, with the column's name and type ([`super::cells`]).
pub(crate) const CELL: &str = "snowmock_cell";

/// The functions that take or return a semi-structured value.
pub(super) const NAMES: [&str; 7] = [
    PARSE_JSON, TO_VARIANT, TO_OBJECT, TO_ARRAY, TO_JSON, SCALAR, LTZ,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    ParseJson,
    To(Kind),
    Cell,
    ToJson,
    Scalar,
    Ltz,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Function {
    which: Which,
    signature: Signature,
}

/// Any number of arguments of any type: [`Function::check`] fails the calls
/// that the function can't answer, with Snowflake's errors.
fn signature() -> Signature {
    Signature::one_of(
        vec![TypeSignature::VariadicAny, TypeSignature::Nullary],
        Volatility::Immutable,
    )
}

/// The functions to register in every engine session.
pub(crate) fn functions() -> Vec<ScalarUDF> {
    [
        Which::ParseJson,
        Which::To(Kind::Variant),
        Which::To(Kind::Object),
        Which::To(Kind::Array),
        Which::ToJson,
        Which::Scalar,
        Which::Cell,
        Which::Ltz,
    ]
    .into_iter()
    .map(|which| {
        ScalarUDF::from(Function {
            which,
            signature: signature(),
        })
    })
    .collect()
}

fn call(which: Which, args: Vec<Expr>) -> Expr {
    Arc::new(ScalarUDF::from(Function {
        which,
        signature: signature(),
    }))
    .call(args)
}

/// A call of `snowmock_variant_scalar` over `value` for a cast to `target`.
/// [`set_format`] can add the session's format for that type.
pub(crate) fn scalar_call(value: Expr, target: &str) -> Expr {
    call(Which::Scalar, vec![value, lit(target), lit(DEFAULT_ZONE)])
}

/// [`scalar_call`] for a cast to `NUMBER(precision, scale)`, which fails for a
/// value with more digits.
pub(super) fn sized_call(value: Expr, precision: u8, scale: i8) -> Expr {
    let size = format!("{precision},{scale}");
    let args = vec![value, lit("FIXED"), lit(DEFAULT_ZONE), lit(size)];
    call(Which::Scalar, args)
}

/// `value`, a `TIMESTAMP_LTZ`, as a `VARIANT` that is printed in `zone`; of a
/// semi-structured value, every `TIMESTAMP_LTZ` in it.
pub(super) fn ltz_call(value: Expr, zone: &str) -> Expr {
    call(Which::Ltz, vec![value, lit(zone)])
}

/// `value` as a value of `kind`.
pub(super) fn to_kind_call(value: Expr, kind: Kind) -> Expr {
    call(Which::To(kind), vec![value])
}

/// `value` converted to the semi-structured type `kind`.
pub(crate) fn to_call(kind: Kind, value: Expr) -> Expr {
    call(Which::To(kind), vec![value])
}

/// `value` as a `VARIANT`.
pub(crate) fn to_variant_call(value: Expr) -> Expr {
    call(Which::To(Kind::Variant), vec![value])
}

/// Gives a call of `snowmock_variant_scalar` the session's time zone, which a
/// number read as a timestamp and the text of a `TIMESTAMP_LTZ` need. Whether
/// that changed it.
pub(super) fn set_zone(f: &mut ScalarFunction, zone: &str) -> bool {
    if f.func.name() == timestamp_tz::NAME {
        let zoned = Arc::new(timestamp_tz::function(zone));
        let changed = f.func != zoned;
        f.func = zoned;
        return changed;
    }
    // A cast to `FIXED` has its precision and scale as a fourth argument.
    let fixed = || constant_text(f.args.get(1).and_then(Expr::as_literal)) == Some("FIXED");
    if f.func.name() != SCALAR || !(f.args.len() == 3 || f.args.len() == 4 && fixed()) {
        return false;
    }
    let zone = lit(zone);
    let changed = f.args[2] != zone;
    f.args[2] = zone;
    changed
}

/// Gives a call of `snowmock_variant_scalar` the format that the session has
/// for its type, which `input` knows, unless it has one. Whether it is such a
/// call and has one now.
pub(crate) fn set_format(
    f: &mut ScalarFunction,
    input: impl FnOnce(Target) -> Option<String>,
    binary: Option<Encoding>,
) -> bool {
    if f.func.name() != SCALAR || f.args.len() != 3 {
        return false;
    }
    let target = constant_text(f.args.get(1).and_then(Expr::as_literal));
    let format = match target {
        Some("BINARY") => binary.map(|encoding| encoding.name().to_string()),
        target => target.and_then(temporal).and_then(input),
    };
    let Some(format) = format else {
        return false;
    };
    f.args.push(lit(format));
    true
}

/// Whether `value` is what a `VARIANT` is read as for a cast, in the session's
/// format already.
pub(crate) fn reads(value: &Expr) -> bool {
    matches!(value, Expr::ScalarFunction(f) if f.func.name() == SCALAR)
}

/// Whether the function `name` writes its first argument as text.
pub(super) fn writes_text(name: &str, args: &[Expr]) -> bool {
    match name {
        TO_JSON | PARSE_JSON => true,
        SCALAR => constant_text(args.get(1).and_then(Expr::as_literal)) == Some("VARCHAR"),
        _ => false,
    }
}

/// The kind of date or time that a cast to `target` gives.
fn temporal(target: &str) -> Option<Target> {
    Some(match target {
        "DATE" => Target::Date,
        "TIME" => Target::Time,
        "TIMESTAMP_NTZ" => Target::Ntz,
        "TIMESTAMP_LTZ" => Target::Ltz,
        "TIMESTAMP_TZ" => Target::Tz,
        _ => return None,
    })
}

pub(super) fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

pub(super) fn is_text(t: &DataType) -> bool {
    matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
}

/// Snowflake's error for a call with the wrong number of arguments.
fn arity(name: &str, expected: usize, got: usize) -> DataFusionError {
    let (code, what) = if got < expected {
        ("000938", "not enough")
    } else {
        ("000939", "too many")
    };
    sf(SfError::new(
        code,
        "22023",
        format!(
            "SQL compilation error: error line 0 at position 0\n{what} arguments for function [{}], expected {expected}, got {got}",
            name.to_ascii_uppercase()
        ),
    ))
}

/// The constant text of an option argument.
fn constant_text(value: Option<&ScalarValue>) -> Option<&str> {
    match value {
        Some(
            ScalarValue::Utf8(Some(t))
            | ScalarValue::LargeUtf8(Some(t))
            | ScalarValue::Utf8View(Some(t)),
        ) => Some(t),
        _ => None,
    }
}

/// `PARSE_JSON`'s second argument.
pub(super) fn duplicates(mode: Option<&ScalarValue>) -> Result<Duplicates> {
    match constant_text(mode) {
        Some("s") => Ok(Duplicates::Reject),
        Some("d") => Ok(Duplicates::KeepLast),
        other => Err(sf(SfError::new(
            "100050",
            "22023",
            format!(
                "Invalid parameter value: {}. Reason: Invalid PARSE_JSON second parameter. Only support constant parameter 's' or 'd'",
                other.unwrap_or("NULL")
            ),
        ))),
    }
}

/// A value of an engine type as the semi-structured value `TO_VARIANT` makes
/// of it, row by row.
pub(crate) fn values(array: &ArrayRef) -> SfResult<Vec<Option<Json>>> {
    values_of_scale(array, 9)
}

/// [`values`] of times or timestamps whose type has `scale`
/// ([`crate::format_funcs::scale_of`] the field they came in).
pub(crate) fn values_of_scale(array: &ArrayRef, scale: u8) -> SfResult<Vec<Option<Json>>> {
    let n = array.len();
    let each = |f: &dyn Fn(usize) -> SfResult<Json>| -> SfResult<Vec<Option<Json>>> {
        (0..n)
            .map(|i| array.is_valid(i).then(|| f(i)).transpose())
            .collect()
    };
    let whole = |v: i128| {
        Json::Number(Number::Fixed {
            unscaled: v,
            scale: 0,
        })
    };
    let double = |v: f64| Ok(Json::Number(Number::Double(v)));
    if Kind::of(array.data_type()).is_some() {
        let column = array.as_struct();
        return (0..n)
            .map(|i| text_at(column, i).map(json::read).transpose())
            .collect();
    }
    match array.data_type() {
        DataType::Null => Ok(vec![None; n]),
        DataType::Boolean => each(&|i| Ok(Json::Bool(array.as_boolean().value(i)))),
        DataType::Int8 => each(&|i| Ok(whole(array.as_primitive::<Int8Type>().value(i).into()))),
        DataType::Int16 => each(&|i| Ok(whole(array.as_primitive::<Int16Type>().value(i).into()))),
        DataType::Int32 => each(&|i| Ok(whole(array.as_primitive::<Int32Type>().value(i).into()))),
        DataType::Int64 => each(&|i| Ok(whole(array.as_primitive::<Int64Type>().value(i).into()))),
        DataType::UInt8 => each(&|i| Ok(whole(array.as_primitive::<UInt8Type>().value(i).into()))),
        DataType::UInt16 => {
            each(&|i| Ok(whole(array.as_primitive::<UInt16Type>().value(i).into())))
        }
        DataType::UInt32 => {
            each(&|i| Ok(whole(array.as_primitive::<UInt32Type>().value(i).into())))
        }
        DataType::UInt64 => {
            each(&|i| Ok(whole(array.as_primitive::<UInt64Type>().value(i).into())))
        }
        DataType::Decimal128(_, scale) => {
            let scale = u8::try_from(*scale)
                .map_err(|_| SfError::internal("a NUMBER with a negative scale"))?;
            each(&|i| {
                Ok(Json::Number(Number::fixed(
                    array.as_primitive::<Decimal128Type>().value(i),
                    scale,
                )))
            })
        }
        DataType::Float32 => each(&|i| double(array.as_primitive::<Float32Type>().value(i).into())),
        DataType::Float64 => each(&|i| double(array.as_primitive::<Float64Type>().value(i))),
        DataType::Date32 => each(&|i| {
            Ok(Json::Typed(Typed::Date(
                array.as_primitive::<Date32Type>().value(i),
            )))
        }),
        DataType::Time64(TimeUnit::Nanosecond) => each(&|i| {
            Ok(Json::Typed(Typed::Time(
                array.as_primitive::<Time64NanosecondType>().value(i),
                Scale(scale),
            )))
        }),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            let bytes = cast(array, &DataType::Binary)
                .map_err(|e| SfError::internal(format!("binary: {e}")))?;
            let bytes = bytes.as_binary::<i32>();
            each(&|i| Ok(Json::Typed(Typed::Binary(bytes.value(i).to_vec()))))
        }
        t if Stamp::of(t).is_some() => timestamps(array, Scale(scale)),
        t if uuid_type::is_uuid(t) => Ok((0..n)
            .map(|i| uuid_type::bytes_at(array, i).map(|bytes| Json::Typed(Typed::Uuid(bytes))))
            .collect()),
        t if is_text(t) => {
            let text = cast(array, &DataType::Utf8)
                .map_err(|e| SfError::internal(format!("text: {e}")))?;
            let text = text.as_string::<i32>();
            Ok((0..n)
                .map(|i| text.is_valid(i).then(|| Json::String(text.value(i).into())))
                .collect())
        }
        other => Err(unconvertible(other)),
    }
}

/// The timestamps of `array`, whose type has `scale`.
fn timestamps(array: &ArrayRef, scale: Scale) -> SfResult<Vec<Option<Json>>> {
    let bad = |e: DataFusionError| crate::engine_error(&e);
    if Stamp::of(array.data_type()) == Some(Stamp::Tz) {
        let value = |(at, minutes)| Ok(Json::Typed(Typed::Tz(at, minutes, scale)));
        let rows = instants::zoned(array).map_err(bad)?;
        return rows.map(|v| v.map(value).transpose()).collect();
    }
    let ltz = Stamp::of(array.data_type()) == Some(Stamp::Ltz);
    let value = |at| {
        Ok(Json::Typed(if ltz {
            // [`LTZ`] says what the offset is.
            Typed::Ltz(at, 0, scale)
        } else {
            Typed::Ntz(at, scale)
        }))
    };
    let rows = instants::values(array).map_err(bad)?;
    rows.map(|v| v.map(value).transpose()).collect()
}

/// The error for an engine type that Snowflake has no type for.
fn unconvertible(t: &DataType) -> SfError {
    SfError::not_supported(format!(
        "a value of the engine type {t} as a VARIANT, OBJECT or ARRAY"
    ))
}

pub(super) fn is_binary(t: &DataType) -> bool {
    matches!(
        t,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView
    )
}

/// Whether [`values`] reads this type.
pub(super) fn convertible(t: &DataType) -> bool {
    json_type(t)
        || Stamp::of(t).is_some()
        || is_binary(t)
        || uuid_type::is_uuid(t)
        || matches!(t, DataType::Date32 | DataType::Time64(TimeUnit::Nanosecond))
}

/// Whether [`values`] reads this type, and JSON has values of it.
pub(super) fn json_type(t: &DataType) -> bool {
    Kind::of(t).is_some()
        || is_text(t)
        || t.is_integer()
        || matches!(
            t,
            DataType::Null
                | DataType::Boolean
                | DataType::Decimal128(..)
                | DataType::Float32
                | DataType::Float64
        )
}

/// `from` as a column of `kind`: `TO_VARIANT`, `TO_OBJECT` or `TO_ARRAY`.
pub(crate) fn convert(kind: Kind, from: &ArrayRef) -> SfResult<ArrayRef> {
    convert_of_scale(kind, from, 9)
}

/// [`convert`] of times or timestamps whose type has `scale`.
fn convert_of_scale(kind: Kind, from: &ArrayRef, scale: u8) -> SfResult<ArrayRef> {
    let source = Kind::of(from.data_type());
    if source == Some(kind) {
        return Ok(Arc::clone(from));
    }
    // A column of NULLs has whatever type the engine gave it.
    if from.logical_null_count() == from.len() {
        return Ok(kind.column(StringArray::new_null(from.len())));
    }
    if kind == Kind::Object && source.is_none() && *from.data_type() != DataType::Null {
        return Err(SfError::not_supported(format!(
            "a value of the engine type {} as an OBJECT",
            from.data_type()
        )));
    }
    if !convertible(from.data_type()) {
        return Err(unconvertible(from.data_type()));
    }
    let mut out = StringBuilder::new();
    for value in values_of_scale(from, scale)? {
        let value = match (kind, value) {
            (_, None) | (Kind::Object | Kind::Array, Some(Json::Null)) => None,
            (Kind::Variant, Some(v)) => Some(v),
            (Kind::Object, Some(v)) if matches!(v, Json::Object(_)) => Some(v),
            // A string is read as JSON, which has to be an object (recorded
            // 2026-12-26).
            (Kind::Object, Some(Json::String(text))) => {
                match json::parse(&text, Duplicates::Reject) {
                    Ok(Some(object @ Json::Object(_))) => Some(object),
                    _ => return Err(failed_cast(&Json::String(text), "OBJECT")),
                }
            }
            (Kind::Object, Some(v)) => return Err(failed_cast(&v, "OBJECT")),
            (Kind::Array, Some(v)) if matches!(v, Json::Array(_)) => Some(v),
            (Kind::Array, Some(v)) if v.depth() >= json::MAX_DEPTH => {
                return Err(SfError::not_supported(
                    "an array around a value that is nested 1,000 levels deep",
                ));
            }
            (Kind::Array, Some(v)) => Some(Json::Array(vec![v])),
        };
        out.append_option(value.map(|v| v.stored()));
    }
    Ok(kind.column(out.finish()))
}

/// A double in plain digits, which the engine's cast from text to a number
/// reads.
fn plain(v: f64) -> String {
    format!("{v}")
}

/// A double with all its digits: `2.675` is a little less than that.
fn exact(v: f64) -> String {
    if !v.is_finite() {
        return plain(v);
    }
    // No double has more than 1074 digits after the point.
    let text = format!("{v:.1100}");
    // Rounding looks at the first digit that is dropped only, and no scale
    // keeps more than 37.
    let end = text
        .find('.')
        .map_or(text.len(), |at| text.len().min(at + 39));
    text[..end]
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

/// `100046`: a number that no `NUMBER` holds.
pub(super) fn out_of_range(number: Number) -> SfError {
    let shown = match number {
        Number::Double(v) => crate::as_text::float(v),
        fixed @ Number::Fixed { .. } => fixed.text(),
    };
    SfError::new(
        "100046",
        "22003",
        format!("Number out of representable range: type FIXED, value {shown}"),
    )
}

/// Whether the cast of the string `text` to `target` works. Where it doesn't,
/// the error names the `VARIANT` and not the string (recorded 2026-12-25).
fn converts(text: &str, target: &str) -> bool {
    match target {
        "FIXED" => Value::numeric_literal(text.trim()).is_some(),
        "REAL" => {
            let word = text.trim().trim_start_matches(['+', '-']);
            let known = ["nan", "inf", "infinity"];
            Value::numeric_literal(text.trim()).is_some()
                || known.iter().any(|k| word.eq_ignore_ascii_case(k))
        }
        "BOOLEAN" => {
            const WORDS: [&str; 12] = [
                "true", "t", "yes", "y", "on", "1", "false", "f", "no", "n", "off", "0",
            ];
            WORDS.iter().any(|w| text.trim().eq_ignore_ascii_case(w))
        }
        "DATE" => detect::date(text).is_some(),
        "TIME" => detect::time(text).is_some(),
        "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => detect::timestamp(text).is_some(),
        "UUID" => uuid_type::parse(text).is_some(),
        "BINARY" => text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit()),
        _ => true,
    }
}

/// `text`, marked as one that snowmock wrote for itself.
fn marked(text: String) -> String {
    if text.starts_with(OWN_TEXT) {
        return text;
    }
    format!("{OWN_TEXT}{text}")
}

/// The text of a date or timestamp for the engine to read: marked if its year isn't one
/// of 0 to 9999, which a text of the user can't have.
fn readable(text: String) -> String {
    if detect::has_far_year(&text) {
        return marked(text);
    }
    text
}

/// The instant `number` seconds after 1970 began, in nanoseconds.
fn nanos(number: Number) -> Option<i128> {
    let nanos = match number {
        Number::Fixed { unscaled, scale } => {
            let digits = u32::from(scale);
            if digits <= 9 {
                unscaled.checked_mul(10i128.pow(9 - digits))?
            } else {
                unscaled / 10i128.checked_pow(digits - 9)?
            }
        }
        #[allow(clippy::cast_possible_truncation)] // out of range fails below
        Number::Double(v) => (v * 1e9).round() as i128,
    };
    instants::fits(nanos).then_some(nanos)
}

/// `100046`: whether `text`, rounded to `NUMBER(precision, scale)`, has too
/// many digits.
fn too_many_digits(text: &str, precision: u8, scale: u8) -> Option<SfError> {
    // A double has more digits than a number literal can; rounding needs only
    // the first one dropped.
    let text = match text.split_once('.') {
        Some((whole, fraction)) if whole.len() + fraction.len() > 38 => {
            let keep = fraction.len().min(usize::from(scale) + 1);
            &text[..whole.len() + 1 + keep]
        }
        _ => text,
    };
    let Value::Number { unscaled, scale: s } = Value::numeric_literal(text)? else {
        return None;
    };
    let shift = 10i128.checked_pow(u32::from(s.abs_diff(scale)))?;
    let rounded = if s > scale {
        json::rounded(unscaled, shift)
    } else {
        unscaled.checked_mul(shift)?
    };
    let limit = 10u128.checked_pow(u32::from(precision))?;
    (rounded.unsigned_abs() >= limit).then(|| {
        out_of_range(Number::Fixed {
            unscaled: rounded,
            scale,
        })
    })
}

/// The precision and scale that [`sized_call`] wrote.
fn size(text: &str) -> Option<(u8, u8)> {
    let (precision, scale) = text.split_once(',')?;
    Some((precision.parse().ok()?, scale.parse().ok()?))
}

/// Whether `text`, what a cast to `NUMBER(precision, scale)` reads of `value`,
/// has too many digits for it.
fn cast_overflow(text: &str, precision: u8, scale: u8, value: &Json) -> Option<SfError> {
    // Snowflake takes no space but those of ASCII around a number.
    if !text.is_ascii() {
        return Some(failed_cast(value, "FIXED"));
    }
    let text = text.trim();
    // Cutting a long fraction would cut an exponent off with it.
    let counted = match Value::numeric_literal(text) {
        Some(Value::Number { unscaled, scale: s }) if text.contains(['e', 'E']) => {
            Some(Number::Fixed { unscaled, scale: s }.text())
        }
        _ => Some(text.to_string()),
    };
    counted
        .and_then(|text| too_many_digits(&text, precision, scale))
        .or_else(|| {
            // Too long to be counted in digits, so far past the limit.
            let size = text.parse::<f64>().ok()?.abs();
            let limit = 10f64.powi(i32::from(precision) - i32::from(scale));
            (size.is_finite() && size >= limit * 1.000_001).then(|| match value {
                Json::Number(number) => out_of_range(*number),
                _ => failed_cast(value, "FIXED"),
            })
        })
}

/// The error of a cast of `value` to a `NUMBER` that is too narrow for it,
/// where `rounded` says so of its digits: a string is named as a string, and a
/// double isn't rounded (recorded 2026-12-26, #530).
fn too_narrow(value: &Json, rounded: SfError) -> SfError {
    match value {
        Json::String(_) => failed_cast(value, "FIXED"),
        Json::Number(double @ Number::Double(_)) => out_of_range(*double),
        _ => rounded,
    }
}

/// The values of a `VARIANT` column as text for a column of the type `ty`.
pub(super) fn read_as(
    from: &ArrayRef,
    target: &str,
    ty: SfType,
    storing: &Storing,
) -> SfResult<ArrayRef> {
    let format = match target {
        "BINARY" => storing.formats().binary_input().map(Encoding::name),
        target => temporal(target).and_then(|target| storing.input(target)),
    };
    let texts = texts(from, |v| {
        // Only a value that becomes text is written in a format.
        let v = match target {
            "VARCHAR" => v.printed(storing.formats(), storing.zone())?,
            _ => v,
        };
        let Some(text) = scalar(v, target, storing.zone(), format)? else {
            return Ok(None);
        };
        match ty {
            SfType::Number { precision, scale } => {
                if let Some(e) = too_many_digits(&text, precision, scale) {
                    return Err(e);
                }
            }
            SfType::Varchar { length }
                if text.chars().count() > usize::try_from(length).unwrap_or(usize::MAX) =>
            {
                return Err(SfError::new(
                    "100078",
                    "22000",
                    format!("String '{text}' is too long and would be truncated"),
                ));
            }
            _ => {}
        }
        Ok(Some(text))
    })?;
    Ok(Arc::new(texts))
}

/// The text of `value` for a cast to `target` (`None`: SQL NULL). A date or
/// time is read in the session's `format`, if it has one.
fn scalar(
    mut value: Json,
    target: &str,
    zone: Tz,
    format: Option<&str>,
) -> SfResult<Option<String>> {
    value.show_in(zone);
    if let (Json::String(text), Some(target_kind), Some(format)) =
        (&value, temporal(target), format)
    {
        let read = format_funcs::own_text(target_kind, text, format);
        return read.map(Some).ok_or_else(|| failed_cast(&value, target));
    }
    if let (Json::String(text), "BINARY", Some(format)) = (&value, target, format) {
        let encoding = if format == Encoding::Utf8.name() {
            Encoding::Utf8
        } else {
            Encoding::Base64
        };
        // Hexadecimal text, as without a format.
        let bytes = encoding.bytes(text);
        return bytes
            .map(|bytes| Some(sized::to_hex(&bytes)))
            .ok_or_else(|| failed_cast(&value, target));
    }
    if format.is_some() && target != "BINARY" && matches!(value, Json::Typed(_) | Json::Number(_)) {
        // The format is for strings.
        let text = scalar(value, target, zone, None)?;
        return Ok(text.map(marked));
    }
    let fits = |n: Number| match n {
        Number::Fixed { unscaled, .. } => unscaled.unsigned_abs() < 10u128.pow(38),
        Number::Double(v) => v.abs() < 1e38,
    };
    Ok(Some(match (target, value) {
        ("VARCHAR", v) => return Ok(v.varchar()),
        (_, Json::Null) => return Ok(None),
        (_, Json::String(s)) if converts(&s, target) => s,
        ("FIXED", Json::Number(n)) if !fits(n) => return Err(out_of_range(n)),
        // Every binary digit, as the value is rounded from them (#762).
        ("FIXED", Json::Number(Number::Double(v))) => exact(v),
        ("REAL", Json::Number(Number::Double(v))) => plain(v),
        ("FIXED" | "REAL", Json::Number(n)) => n.text(),
        ("FIXED" | "REAL", Json::Bool(b)) => u8::from(b).to_string(),
        ("BOOLEAN", Json::Bool(b)) => b.to_string(),
        ("TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ", Json::Number(n)) => nanos(n)
            .and_then(|at| Typed::Ltz(at, 0, Scale::FULL).cast(target, zone))
            .map(readable)
            .ok_or_else(|| {
                SfError::not_supported(format!("a timestamp of {} seconds", n.text()))
            })?,
        ("UUID", Json::Typed(v @ Typed::Uuid(_))) => v.text(),
        // Another size is an internal error on Snowflake (recorded 2026-12-31).
        ("UUID", Json::Typed(v @ Typed::Binary(_))) => {
            uuid_type::of_hex(&v.text()).ok_or_else(|| {
                SfError::not_supported("a VARIANT of bytes that are not 16 as a UUID")
            })?
        }
        (_, Json::Typed(v)) => match v.cast(target, zone) {
            Some(text) => readable(text),
            None => return Err(failed_cast(&Json::Typed(v), target)),
        },
        (_, v) => return Err(failed_cast(&v, target)),
    }))
}

/// `001007`: `x::OBJECT` of a value that can't be one. The brackets show the
/// cast, also where the statement calls `TO_OBJECT`.
fn not_an_object(args: &ReturnFieldArgs) -> SfError {
    let shown = match args.scalar_arguments.first().copied().flatten() {
        Some(value) => match value.try_as_str() {
            Some(Some(text)) => format!("'{text}'"),
            _ => value.to_string().to_uppercase(),
        },
        None => args.arg_fields[0].name().clone(),
    };
    SfError::new(
        "001007",
        "22023",
        format!(
            "SQL compilation error:\ninvalid type [CAST({shown} AS OBJECT)] for parameter 'TO_OBJECT'"
        ),
    )
}

impl Function {
    const fn name_of(which: Which) -> &'static str {
        match which {
            Which::ParseJson => PARSE_JSON,
            Which::To(Kind::Variant) => TO_VARIANT,
            Which::To(Kind::Object) => TO_OBJECT,
            Which::To(Kind::Array) => TO_ARRAY,
            Which::Cell => CELL,
            Which::ToJson => TO_JSON,
            Which::Scalar => SCALAR,
            Which::Ltz => LTZ,
        }
    }

    /// Fails a call that the function can't answer, from its arguments' types.
    fn check(&self, args: &ReturnFieldArgs) -> Result<()> {
        let types: Vec<&DataType> = args.arg_fields.iter().map(|f| f.data_type()).collect();
        let name = Self::name_of(self.which);
        let (least, most) = match self.which {
            Which::ParseJson => (1, 2),
            Which::Ltz => (2, 2),
            Which::Scalar => (3, 4),
            Which::Cell => (4, 4),
            _ => (1, 1),
        };
        if types.len() < least {
            return Err(arity(name, least, types.len()));
        }
        if types.len() > most {
            return Err(arity(name, most, types.len()));
        }
        let first = types[0];
        let known = match self.which {
            // A number or a boolean is read as its text.
            Which::ParseJson => {
                convertible(first)
                    && !is_binary(first)
                    && matches!(Kind::of(first), None | Some(Kind::Variant))
            }
            Which::ToJson => (json_type(first) && !is_text(first)) || uuid_type::is_uuid(first),
            Which::To(Kind::Object) => {
                matches!(Kind::of(first), Some(Kind::Object | Kind::Variant))
                    || *first == DataType::Null
            }
            Which::Scalar => Kind::of(first).is_some() || *first == DataType::Null,
            // The pass over the plan takes it away, with Snowflake's errors.
            Which::Cell | Which::Ltz => true,
            Which::To(_) => convertible(first),
        };
        if known {
            return Ok(());
        }
        Err(sf(match self.which {
            Which::To(Kind::Object) => not_an_object(args),
            Which::ParseJson | Which::ToJson if convertible(first) => invalid_types(name, args),
            _ => unconvertible(first),
        }))
    }
}

impl ScalarUDFImpl for Function {
    fn name(&self) -> &'static str {
        Self::name_of(self.which)
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        datafusion::common::internal_err!("return_field_from_args is used instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        self.check(&args)?;
        if self.which == Which::ParseJson && args.arg_fields.len() == 2 {
            duplicates(args.scalar_arguments.get(1).copied().flatten())?;
        }
        let ty = match self.which {
            Which::Ltz => {
                let own = args
                    .arg_fields
                    .first()
                    .and_then(|f| Kind::of(f.data_type()));
                own.unwrap_or(Kind::Variant).data_type()
            }
            Which::ParseJson | Which::Cell => Kind::Variant.data_type(),
            Which::To(kind) => kind.data_type(),
            Which::ToJson | Which::Scalar => DataType::Utf8,
        };
        // A cast to an OBJECT or ARRAY and PARSE_JSON can make a NULL.
        let keeps = matches!(
            self.which,
            Which::To(Kind::Variant) | Which::ToJson | Which::Ltz
        );
        let nullable = !keeps || args.arg_fields.iter().any(|f| f.is_nullable());
        let field = Field::new(self.name(), ty, nullable);
        // A `VARIANT` read as text has the greatest length (recorded 2027-01-01, #1716).
        let text = self.which == Which::Scalar
            && args
                .scalar_arguments
                .get(1)
                .copied()
                .flatten()
                .is_some_and(|to| matches!(to.try_as_str(), Some(Some("VARCHAR"))));
        Ok(Arc::new(match self.which {
            Which::ToJson => sized::longest(field),
            _ if text => sized::longest(field),
            _ => field,
        }))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let option = match args.args.get(1) {
            Some(ColumnarValue::Scalar(s)) => Some(s.clone()),
            Some(ColumnarValue::Array(_)) => {
                return Err(sf(SfError::not_supported(format!(
                    "{} with an option that is not a constant",
                    self.name().to_ascii_uppercase()
                ))));
            }
            None => None,
        };
        let Some(first) = args.args.first() else {
            return Err(arity(self.name(), 1, 0));
        };
        let array = first.to_array(args.number_rows)?;
        let out: ArrayRef = match self.which {
            Which::ParseJson => {
                // Anything but a string is read as its text.
                let texts: StringArray = values(&array)
                    .map_err(sf)?
                    .into_iter()
                    .map(|v| v.and_then(Json::varchar))
                    .collect();
                let array: ArrayRef = Arc::new(texts);
                let mode = match &option {
                    Some(mode) => duplicates(Some(mode))?,
                    None => Duplicates::Reject,
                };
                parse_column(&array, Kind::Variant, mode).map_err(sf)?
            }
            Which::To(kind) => {
                let scale = args.arg_fields.first().map_or(9, |f| scale_of(f));
                convert_of_scale(kind, &array, scale).map_err(sf)?
            }
            Which::Cell => {
                return datafusion::common::internal_err!("{CELL} is left in a plan");
            }
            Which::ToJson => {
                let rows = values(&array).map_err(sf)?.into_iter();
                Arc::new(
                    rows.map(|v| v.map(|v| v.compact()))
                        .collect::<StringArray>(),
                ) as ArrayRef
            }
            Which::Ltz if no_ltz(&array) => array,
            Which::Ltz => {
                let zone = crate::ltz::zone(constant_text(option.as_ref()).unwrap_or("UTC"))?;
                // A timestamp becomes a VARIANT here, with the scale of its type.
                let scale = args.arg_fields.first().map_or(9, |f| scale_of(f));
                let rows = values_of_scale(&array, scale).map_err(sf)?;
                let rows = rows.into_iter().map(|v| {
                    v.map(|mut v| {
                        v.show_in(zone);
                        v.stored()
                    })
                });
                let kind = Kind::of(array.data_type()).unwrap_or(Kind::Variant);
                kind.column(rows.collect())
            }
            Which::Scalar => {
                let zone = match args.args.get(2) {
                    Some(ColumnarValue::Scalar(s)) => constant_text(Some(s)),
                    _ => None,
                };
                let (Some(target), Some(zone)) = (constant_text(option.as_ref()), zone) else {
                    return datafusion::common::internal_err!("{SCALAR} takes constants");
                };
                let zone = crate::ltz::zone(zone)?;
                let last = match args.args.get(3) {
                    Some(ColumnarValue::Scalar(s)) => constant_text(Some(s)),
                    _ => None,
                };
                // For a number it is the size of the cast, not a format.
                let size = last.filter(|_| target == "FIXED").and_then(size);
                let format = last.filter(|_| target != "FIXED");
                let read = |v: Json| {
                    let Some((precision, scale)) = size else {
                        return scalar(v, target, zone, format);
                    };
                    let value = v.clone();
                    let text = scalar(v, target, zone, format)?;
                    match text
                        .as_deref()
                        .and_then(|t| cast_overflow(t, precision, scale, &value))
                    {
                        Some(e) => Err(too_narrow(&value, e)),
                        None => Ok(text),
                    }
                };
                Arc::new(texts(&array, read).map_err(sf)?)
            }
        };
        Ok(ColumnarValue::Array(out))
    }
}

/// Whether no value of a semi-structured column has a `TIMESTAMP_LTZ`, known
/// without reading the values: `@l` starts one in the stored text.
fn no_ltz(array: &ArrayRef) -> bool {
    Kind::of(array.data_type()).is_some() && {
        let texts = array.as_struct().column(0).as_string::<i32>();
        !texts.iter().flatten().any(|text| text.contains("@l"))
    }
}

/// `PARSE_JSON` over a column of text, as values of `kind`.
pub(super) fn parse_column(array: &ArrayRef, kind: Kind, mode: Duplicates) -> SfResult<ArrayRef> {
    if *array.data_type() == DataType::Null {
        return Ok(kind.column(StringArray::new_null(array.len())));
    }
    let text = cast(array, &DataType::Utf8).map_err(|e| SfError::internal(format!("text: {e}")))?;
    let text = text.as_string::<i32>();
    let mut out = StringBuilder::new();
    for text in text {
        let value = match text {
            Some(text) => json::parse(text, mode)?,
            None => None,
        };
        out.append_option(value.map(|v| v.stored()));
    }
    Ok(kind.column(out.finish()))
}

/// `f` of each value of a semi-structured column, as a column of text.
fn texts(array: &ArrayRef, f: impl Fn(Json) -> SfResult<Option<String>>) -> SfResult<StringArray> {
    if *array.data_type() == DataType::Null {
        return Ok(StringArray::new_null(array.len()));
    }
    let column = array.as_struct();
    let mut out = StringBuilder::new();
    for i in 0..column.len() {
        match text_at(column, i) {
            Some(text) => out.append_option(f(json::read(text)?)?),
            None => out.append_null(),
        }
    }
    Ok(out.finish())
}
