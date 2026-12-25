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
    DataType, Decimal128Type, Field, FieldRef, Float32Type, Float64Type, Int8Type, Int16Type,
    Int32Type, Int64Type, TimeUnit, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Expr, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use datafusion::prelude::lit;
use snowmock_core::{SfError, SfResult, SfType, Value, civil};

use crate::date_trunc::local;

use super::arrays::invalid_types;
use super::json::{self, Duplicates, Json, Number};
use super::{Kind, failed_cast, text_at};

pub(super) const PARSE_JSON: &str = "parse_json";
pub(super) const TO_VARIANT: &str = "to_variant";
pub(super) const TO_OBJECT: &str = "to_object";
pub(super) const TO_ARRAY: &str = "to_array";
pub(super) const TO_JSON: &str = "to_json";
pub(super) const SCALAR: &str = "snowmock_variant_scalar";
/// The zone of a call that has not been given the session's ([`set_zone`]).
const DEFAULT_ZONE: &str = "+00:00";
/// What the service wraps each value of an `INSERT … VALUES` in that goes to a
/// semi-structured column, with the column's name and type ([`super::cells`]).
pub(super) const CELL: &str = "snowmock_cell";

/// The functions that take or return a semi-structured value.
pub(super) const NAMES: [&str; 6] = [PARSE_JSON, TO_VARIANT, TO_OBJECT, TO_ARRAY, TO_JSON, SCALAR];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    ParseJson,
    To(Kind),
    Cell,
    ToJson,
    Scalar,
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
pub(super) fn scalar_call(value: Expr, target: &str) -> Expr {
    call(Which::Scalar, vec![value, lit(target), lit(DEFAULT_ZONE)])
}

/// `value` as a `VARIANT`.
pub(super) fn to_variant_call(value: Expr) -> Expr {
    call(Which::To(Kind::Variant), vec![value])
}

/// Gives a call of `snowmock_variant_scalar` the session's time zone, which a
/// number read as a timestamp needs. Whether that changed it.
pub(super) fn set_zone(f: &mut ScalarFunction, zone: &str) -> bool {
    let timestamp = matches!(
        constant_text(f.args.get(1).and_then(Expr::as_literal)),
        Some("TIMESTAMP_NTZ" | "TIMESTAMP_LTZ")
    );
    if f.func.name() != SCALAR || !timestamp || f.args.len() != 3 {
        return false;
    }
    let zone = lit(zone);
    let changed = f.args[2] != zone;
    f.args[2] = zone;
    changed
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

fn is_text(t: &DataType) -> bool {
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
pub(super) fn values(array: &ArrayRef) -> SfResult<Vec<Option<Json>>> {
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

/// The types `TO_VARIANT` takes on Snowflake and not here: a date, time,
/// timestamp or binary value inside a `VARIANT` keeps its type there, which
/// JSON text cannot say.
fn unconvertible(t: &DataType) -> SfError {
    SfError::not_supported(format!(
        "a value of the engine type {t} as a VARIANT, OBJECT or ARRAY"
    ))
}

/// Whether [`values`] reads this type.
pub(super) fn convertible(t: &DataType) -> bool {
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
pub(super) fn convert(kind: Kind, from: &ArrayRef) -> SfResult<ArrayRef> {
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
    for value in values(from)? {
        let value = match (kind, value) {
            (_, None) | (Kind::Object | Kind::Array, Some(Json::Null)) => None,
            (Kind::Variant, Some(v)) => Some(v),
            (Kind::Object, Some(v)) if matches!(v, Json::Object(_)) => Some(v),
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

/// `100046`: a number that no `NUMBER` holds.
fn out_of_range(number: Number) -> SfError {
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

/// Whether the engine casts `text` to one of `types`.
fn casts(text: &str, types: &[DataType]) -> bool {
    let column: ArrayRef = Arc::new(StringArray::from(vec![text]));
    types
        .iter()
        .any(|t| cast(&column, t).is_ok_and(|out| out.is_valid(0)))
}

/// Whether the cast of the string `text` to `target` works. Where it doesn't,
/// the error names the `VARIANT` and not the string (recorded 2026-12-25).
fn converts(text: &str, target: &str) -> bool {
    let nanos = |zone: Option<&str>| {
        DataType::Timestamp(TimeUnit::Nanosecond, zone.map(std::convert::Into::into))
    };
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
        "DATE" => casts(text, &[DataType::Date32]),
        "TIME" => casts(text, &[DataType::Time64(TimeUnit::Nanosecond)]),
        "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => {
            casts(text, &[nanos(None), nanos(Some("+00:00"))])
        }
        "BINARY" => text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit()),
        _ => true,
    }
}

/// The wall clock in `zone` that is `number` seconds after 1970 began.
fn seconds(number: Number, zone: Tz) -> Option<String> {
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
    let wall = local(i64::try_from(nanos).ok()?, Some(&zone))?;
    Some(civil::timestamp_text(wall))
}

/// [`seconds`] as text that names the instant: a wall clock in the session's
/// zone would name two when the clock repeats an hour.
fn instant(number: Number) -> Option<String> {
    let wall = seconds(number, DEFAULT_ZONE.parse().ok()?)?;
    Some(format!("{wall} {DEFAULT_ZONE}"))
}

/// The time that a string of digits stands for, as text for a cast to `target`.
/// How large the number is says what it counts: seconds since 1970 began, or
/// milli-, micro- or nanoseconds. It is an instant, which a type without a zone
/// shows in UTC, though a number is shown in the session's zone (recorded
/// 2026-12-25 for seconds and milliseconds).
fn digits(text: &str, target: &str) -> Option<SfResult<String>> {
    const YEAR: i128 = 31_536_000_000;
    let text = text.trim();
    let bare = text.strip_prefix(['-', '+']).unwrap_or(text);
    if bare.is_empty() || !bare.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match target {
        "DATE" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" => {}
        "TIMESTAMP_TZ" => {
            return Some(Err(SfError::not_supported(
                "a cast of a VARIANT that holds digits to TIMESTAMP_TZ",
            )));
        }
        _ => return None,
    }
    let count: i128 = text.parse().ok()?;
    let scale = match count {
        ..YEAR => 0,
        n if n < YEAR * 1000 => 3,
        n if n < YEAR * 1_000_000 => 6,
        _ => 9,
    };
    let number = Number::Fixed {
        unscaled: count,
        scale,
    };
    let time = if target == "TIMESTAMP_LTZ" {
        instant(number)
    } else {
        seconds(number, DEFAULT_ZONE.parse().ok()?)
    };
    let Some(mut wall) = time else {
        return Some(Err(SfError::not_supported(format!(
            "a timestamp of {count} seconds"
        ))));
    };
    if target == "DATE" {
        wall.truncate(wall.find([' ', 'T']).unwrap_or(wall.len()));
    }
    Some(Ok(wall))
}

/// `100046`: whether `text`, rounded to `NUMBER(precision, scale)`, has too
/// many digits.
fn too_many_digits(text: &str, precision: u8, scale: u8) -> Option<SfError> {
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

/// The values of a `VARIANT` column as text for a column of the type `ty`.
pub(super) fn read_as(from: &ArrayRef, target: &str, ty: SfType, zone: Tz) -> SfResult<ArrayRef> {
    let texts = texts(from, |v| {
        let Some(text) = scalar(v, target, zone)? else {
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

/// The text of `value` for a cast to `target` (`None`: SQL NULL).
fn scalar(value: Json, target: &str, zone: Tz) -> SfResult<Option<String>> {
    let fits = |n: Number| match n {
        Number::Fixed { unscaled, .. } => unscaled.unsigned_abs() < 10u128.pow(38),
        Number::Double(v) => v.abs() < 1e38,
    };
    if let Json::String(s) = &value
        && let Some(time) = digits(s, target)
    {
        return time.map(Some);
    }
    Ok(Some(match (target, value) {
        ("VARCHAR", v) => return Ok(v.varchar()),
        (_, Json::Null) => return Ok(None),
        (_, Json::String(s)) if converts(&s, target) => s,
        ("FIXED", Json::Number(n)) if !fits(n) => return Err(out_of_range(n)),
        ("FIXED" | "REAL", Json::Number(Number::Double(v))) => plain(v),
        ("FIXED" | "REAL", Json::Number(n)) => n.text(),
        ("FIXED" | "REAL", Json::Bool(b)) => u8::from(b).to_string(),
        ("BOOLEAN", Json::Bool(b)) => b.to_string(),
        ("TIMESTAMP_NTZ" | "TIMESTAMP_LTZ", Json::Number(n)) => {
            let time = if target == "TIMESTAMP_LTZ" {
                instant(n)
            } else {
                seconds(n, zone)
            };
            time.ok_or_else(|| {
                SfError::not_supported(format!("a timestamp of {} seconds", n.text()))
            })?
        }
        ("TIMESTAMP_TZ", Json::Number(_)) => {
            return Err(SfError::not_supported(
                "a cast of a VARIANT that holds a number to TIMESTAMP_TZ",
            ));
        }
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
        }
    }

    /// Fails a call that the function can't answer, from its arguments' types.
    fn check(&self, args: &ReturnFieldArgs) -> Result<()> {
        let types: Vec<&DataType> = args.arg_fields.iter().map(|f| f.data_type()).collect();
        let name = Self::name_of(self.which);
        let (least, most) = match self.which {
            Which::ParseJson => (1, 2),
            Which::Scalar => (3, 3),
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
                convertible(first) && matches!(Kind::of(first), None | Some(Kind::Variant))
            }
            Which::ToJson => convertible(first) && !is_text(first),
            Which::To(Kind::Object) => {
                matches!(Kind::of(first), Some(Kind::Object | Kind::Variant))
                    || *first == DataType::Null
            }
            Which::Scalar => Kind::of(first).is_some() || *first == DataType::Null,
            // The pass over the plan takes it away, with Snowflake's errors.
            Which::Cell => true,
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
            Which::ParseJson | Which::Cell => Kind::Variant.data_type(),
            Which::To(kind) => kind.data_type(),
            Which::ToJson | Which::Scalar => DataType::Utf8,
        };
        // A cast to an OBJECT or ARRAY and PARSE_JSON can make a NULL.
        let keeps = matches!(self.which, Which::To(Kind::Variant) | Which::ToJson);
        let nullable = !keeps || args.arg_fields.iter().any(|f| f.is_nullable());
        Ok(Arc::new(Field::new(self.name(), ty, nullable)))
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
            Which::To(kind) => convert(kind, &array).map_err(sf)?,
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
            Which::Scalar => {
                let zone = match args.args.get(2) {
                    Some(ColumnarValue::Scalar(s)) => constant_text(Some(s)),
                    _ => None,
                };
                let (Some(target), Some(zone)) = (constant_text(option.as_ref()), zone) else {
                    return datafusion::common::internal_err!("{SCALAR} takes constants");
                };
                let zone = crate::ltz::zone(zone)?;
                Arc::new(texts(&array, |v| scalar(v, target, zone)).map_err(sf)?)
            }
        };
        Ok(ColumnarValue::Array(out))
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
