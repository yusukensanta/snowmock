//! Casts to `TIMESTAMP_TZ(n)`, as an engine function.
//!
//! The engine has no timestamp that carries its own offset, so the query
//! rewrite (`snowmock_sql`) turns `x::TIMESTAMP_TZ(n)` into
//! `snowmock_timestamp_tz(x, n, try)` (`TIMESTAMP_TZ` alone is `(9)`). The
//! function returns a struct of the UTC instant and the offset in minutes
//! ([`INSTANT`], [`OFFSET`]); the result conversion reads that struct as
//! `Value::TimestampTz` and the result type as `TIMESTAMP_TZ(n)`, with `n` in
//! the field's metadata under [`SCALE`].
//!
//! The source is read here, not by the engine's own cast, because that cast
//! drops the offset. A string with an offset after a space (`+01:00`, `+0100`
//! or `Z`) keeps it. A string without one, a date and a `TIMESTAMP_NTZ` or
//! `TIMESTAMP_LTZ` value get offset `+00:00`, not yet the session's (#221). A
//! `TIMESTAMP_TZ` source keeps its offset and takes the new scale.
//!
//! The value is cut to `n` fractional digits, as for the other timestamp types
//! ([`crate::timestamp_scale`]). A string that is not a timestamp fails with
//! `100035`, or is NULL under `TRY_CAST`.
//!
//! Only the cast and the result conversion know this type: other functions,
//! comparisons and table columns do not take it yet.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, Int16Array, Int16Builder, StructArray, TimestampNanosecondArray,
    TimestampNanosecondBuilder,
};
use arrow::compute::cast;
use arrow::compute::kernels::cast_utils::string_to_timestamp_nanos;
use arrow::datatypes::{
    DataType, Field, FieldRef, Fields, Int16Type, TimeUnit, TimestampNanosecondType,
};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::now::SCALE;

/// The struct field holding the UTC instant, in nanoseconds.
pub(crate) const INSTANT: &str = "instant";
/// The struct field holding the offset from UTC, in minutes.
pub(crate) const OFFSET: &str = "offset_minutes";

const NAME: &str = "snowmock_timestamp_tz";

/// The function to register in every engine session.
pub(crate) fn function() -> ScalarUDF {
    ScalarUDF::from(TimestampTz {
        signature: Signature::any(3, Volatility::Immutable),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TimestampTz {
    signature: Signature,
}

/// The struct type a `TIMESTAMP_TZ` is held as in the engine.
pub(crate) fn struct_type() -> DataType {
    DataType::Struct(fields())
}

fn fields() -> Fields {
    Fields::from(vec![
        Field::new(
            INSTANT,
            DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::from("UTC"))),
            true,
        ),
        Field::new(OFFSET, DataType::Int16, true),
    ])
}

/// Whether `t` is the struct a `TIMESTAMP_TZ` is held as.
pub(crate) fn is_timestamp_tz(t: &DataType) -> bool {
    matches!(t, DataType::Struct(f) if *f == fields())
}

/// The scale and `try` arguments, which the rewrite writes as literals.
fn options(scale: Option<&ScalarValue>, try_: Option<&ScalarValue>) -> Result<(u32, bool)> {
    let scale = match scale {
        Some(ScalarValue::Int64(Some(n))) => u32::try_from(*n).ok().filter(|n| *n <= 9),
        _ => None,
    };
    let try_ = match try_ {
        Some(ScalarValue::Boolean(Some(b))) => Some(*b),
        _ => None,
    };
    let (Some(scale), Some(try_)) = (scale, try_) else {
        return internal_err!("{NAME} takes a constant scale from 0 to 9 and a constant try flag");
    };
    Ok((scale, try_))
}

fn sf(e: SfError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

/// `v` cut to a multiple of `step` nanoseconds, rounding toward the past.
fn cut(v: i64, step: i64) -> i64 {
    v.div_euclid(step) * step
}

/// An offset such as `+01:00`, `-0800` or `Z`, in minutes.
fn offset_minutes(text: &str) -> Option<i16> {
    if text == "Z" {
        return Some(0);
    }
    let sign: i16 = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &text[1..];
    let digits: String = match rest.split_once(':') {
        Some((h, m)) if h.len() == 2 && m.len() == 2 => format!("{h}{m}"),
        Some(_) => return None,
        None => rest.to_string(),
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = match digits.len() {
        2 => (digits.as_str(), "0"),
        4 => digits.split_at(2),
        _ => return None,
    };
    let (hours, minutes): (i16, i16) = (hours.parse().ok()?, minutes.parse().ok()?);
    (hours <= 23 && minutes <= 59).then_some(sign * (hours * 60 + minutes))
}

/// A timestamp string as the UTC instant and the offset it was written with.
///
/// The offset follows a space, as Snowflake reads it; without one the value is
/// at the session's offset, UTC.
fn parse(text: &str) -> Option<(i64, i16)> {
    let text = text.trim();
    let (wall, offset) = match text.rsplit_once(' ') {
        Some((wall, tail)) if tail.len() <= 6 && offset_minutes(tail).is_some() => {
            (wall.trim_end(), offset_minutes(tail)?)
        }
        _ => (text, 0),
    };
    let wall = string_to_timestamp_nanos(wall).ok()?;
    Some((
        wall.checked_sub(i64::from(offset) * 60_000_000_000)?,
        offset,
    ))
}

/// The instant and offset columns of `array`, which is a string, date,
/// timestamp or `TIMESTAMP_TZ` column; `Err` names the first bad string.
fn read(array: &ArrayRef, try_: bool) -> Result<(TimestampNanosecondArray, Int16Array)> {
    if let Some(s) = array.as_any().downcast_ref::<StructArray>()
        && is_timestamp_tz(array.data_type())
    {
        {
            let column = s.column(0).as_primitive::<TimestampNanosecondType>();
            let offset = s.column(1).as_primitive::<Int16Type>().clone();
            // A NULL struct's children are arbitrary: mask them.
            let instant = TimestampNanosecondArray::from_iter(
                (0..s.len())
                    .map(|i| (s.is_valid(i) && column.is_valid(i)).then(|| column.value(i))),
            )
            .with_timezone("UTC");
            return Ok((instant, offset));
        }
    }
    match array.data_type() {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            let text = cast(array, &DataType::Utf8)?;
            let text = text.as_string::<i32>();
            let mut instants = TimestampNanosecondBuilder::with_capacity(text.len());
            let mut offsets = Int16Builder::with_capacity(text.len());
            for i in 0..text.len() {
                if text.is_null(i) {
                    instants.append_null();
                    offsets.append_null();
                    continue;
                }
                match parse(text.value(i)) {
                    Some((instant, offset)) => {
                        instants.append_value(instant);
                        offsets.append_value(offset);
                    }
                    None if try_ => {
                        instants.append_null();
                        offsets.append_null();
                    }
                    None => {
                        return Err(sf(SfError::new(
                            "100035",
                            "22007",
                            format!("Timestamp '{}' is not recognized", text.value(i)),
                        )));
                    }
                }
            }
            Ok((instants.finish().with_timezone("UTC"), offsets.finish()))
        }
        DataType::Null => {
            let n = array.len();
            Ok((
                TimestampNanosecondArray::new_null(n).with_timezone("UTC"),
                Int16Array::new_null(n),
            ))
        }
        DataType::Date32 | DataType::Date64 | DataType::Timestamp(..) => {
            // A wall time or an instant at the session's offset, UTC.
            let instant = cast(array, &DataType::Timestamp(TimeUnit::Nanosecond, None))?;
            let instant = instant
                .as_primitive::<TimestampNanosecondType>()
                .clone()
                .with_timezone("UTC");
            let offsets =
                Int16Array::from_iter((0..instant.len()).map(|i| instant.is_valid(i).then_some(0)));
            Ok((instant, offsets))
        }
        other => Err(sf(SfError::not_supported(format!(
            "a cast of {other} to TIMESTAMP_TZ"
        )))),
    }
}

impl ScalarUDFImpl for TimestampTz {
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
        let (scale, try_) = options(
            args.scalar_arguments.get(1).copied().flatten(),
            args.scalar_arguments.get(2).copied().flatten(),
        )?;
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{NAME} takes three arguments");
        };
        let metadata: FieldMetadata =
            BTreeMap::from([(SCALE.to_string(), scale.to_string())]).into();
        Ok(Arc::new(metadata.add_to_field(Field::new(
            NAME,
            struct_type(),
            input.is_nullable() || try_,
        ))))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [value, scale_arg, try_arg] = args.args.as_slice() else {
            return internal_err!("{NAME} takes three arguments");
        };
        let (ColumnarValue::Scalar(scale_arg), ColumnarValue::Scalar(try_arg)) =
            (scale_arg, try_arg)
        else {
            return internal_err!("{NAME} takes a constant scale");
        };
        let (scale, try_) = options(Some(scale_arg), Some(try_arg))?;
        let step = 10_i64.pow(9 - scale);
        let array = value.to_array(args.number_rows)?;
        let (instants, offsets) = read(&array, try_)?;
        let instants = instants.unary::<_, TimestampNanosecondType>(|v| cut(v, step));
        let instants = instants.with_timezone("UTC");
        let nulls = instants.nulls().cloned();
        let out = StructArray::try_new(
            fields(),
            vec![Arc::new(instants) as ArrayRef, Arc::new(offsets)],
            nulls,
        )?;
        Ok(ColumnarValue::Array(Arc::new(out)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn offsets_are_read_in_minutes() {
        assert_eq!(offset_minutes("+01:00"), Some(60));
        assert_eq!(offset_minutes("-08:00"), Some(-480));
        assert_eq!(offset_minutes("+0530"), Some(330));
        assert_eq!(offset_minutes("+09"), Some(540));
        assert_eq!(offset_minutes("Z"), Some(0));
        assert_eq!(offset_minutes("+24:00"), None);
        assert_eq!(offset_minutes("+01:60"), None);
        assert_eq!(offset_minutes("01:00"), None);
        assert_eq!(offset_minutes("+1"), None);
    }

    #[test]
    fn strings_keep_the_offset_after_the_space() {
        let wall = 1_704_164_645_000_000_000;
        assert_eq!(parse("2024-01-02 03:04:05"), Some((wall, 0)));
        assert_eq!(
            parse("2024-01-02 03:04:05 +01:00"),
            Some((wall - 3_600_000_000_000, 60))
        );
        assert_eq!(parse("2024-01-02 03:04:05 Z"), Some((wall, 0)));
        assert_eq!(parse("nope"), None);
        assert_eq!(parse("2024-01-02 03:04:05 +99:00"), None);
    }

    #[test]
    fn values_are_cut_toward_the_past() {
        assert_eq!(cut(1_987_654_321, 1_000_000), 1_987_000_000);
        assert_eq!(cut(-1, 1_000_000_000), -1_000_000_000);
    }
}
