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
//! or `Z`) keeps it. A string without one, a date and a `TIMESTAMP_NTZ` are a
//! wall clock in the session's zone, read as for a `TIMESTAMP_LTZ`, and take the
//! offset between that wall clock and the instant. A `TIMESTAMP_LTZ` keeps its
//! instant and takes the zone's offset then (recorded, #575). A `TIMESTAMP_TZ`
//! source keeps its offset and takes the new scale.
//!
//! The value is cut to `n` fractional digits, as for the other timestamp types
//! ([`crate::timestamp_scale`]). A string that is not a timestamp fails with
//! `100035`, and one that the engine can't hold with `SNOWMOCK-0001`. Both are
//! NULL under `TRY_CAST`.
//!
//! Comparisons take such a value by its instant ([`crate::tz_compare`]). Most
//! other functions do not take it yet.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::timezone::Tz;
use arrow::array::{
    Array, ArrayRef, AsArray, Int16Array, Int16Builder, StructArray, TimestampNanosecondArray,
    TimestampNanosecondBuilder,
};
use arrow::compute::{CastOptions, cast, cast_with_options};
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

use crate::date_trunc::local;
use crate::now::SCALE;
use crate::{detect, ltz};

/// The struct field holding the UTC instant, in nanoseconds.
pub(crate) const INSTANT: &str = "instant";
/// The struct field holding the offset from UTC, in minutes.
pub(crate) const OFFSET: &str = "offset_minutes";

pub(crate) const NAME: &str = "snowmock_timestamp_tz";

/// The function to register in every engine session, whose zone is `time_zone`.
pub(crate) fn function(time_zone: &str) -> ScalarUDF {
    ScalarUDF::from(TimestampTz {
        signature: Signature::any(3, Volatility::Immutable),
        time_zone: time_zone.to_string(),
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct TimestampTz {
    signature: Signature,
    time_zone: String,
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

/// A column of UTC instants and their offsets in minutes.
pub(crate) fn column(instants: Vec<Option<i64>>, offsets: Vec<Option<i16>>) -> Result<ArrayRef> {
    let instants = TimestampNanosecondArray::from(instants).with_timezone("UTC");
    let nulls = instants.nulls().cloned();
    let columns: Vec<ArrayRef> = vec![Arc::new(instants), Arc::new(Int16Array::from(offsets))];
    Ok(Arc::new(StructArray::try_new(fields(), columns, nulls)?))
}

/// `array`, strings, dates or timestamps, as a `TIMESTAMP_TZ` column of scale 9:
/// what a cast gives in a session in the zone `tz`. `safe` makes a string that
/// is no timestamp NULL.
pub(crate) fn from_array(array: &ArrayRef, tz: Tz, safe: bool) -> Result<ArrayRef> {
    let (instants, offsets) = read(array, safe, tz)?;
    let nulls = instants.nulls().cloned();
    let columns: Vec<ArrayRef> = vec![Arc::new(instants), Arc::new(offsets)];
    Ok(Arc::new(StructArray::try_new(fields(), columns, nulls)?))
}

/// The `TIMESTAMP_TZ` column `array` with its instants cut to `step` nanoseconds.
pub(crate) fn cut_column(array: &ArrayRef, step: i64) -> Result<ArrayRef> {
    let (instants, offsets) = parts(array.as_struct());
    let instants = instants.unary::<_, TimestampNanosecondType>(|v| cut(v, step));
    let instants = instants.with_timezone("UTC");
    let nulls = instants.nulls().cloned();
    let columns: Vec<ArrayRef> = vec![Arc::new(instants), Arc::new(offsets)];
    Ok(Arc::new(StructArray::try_new(fields(), columns, nulls)?))
}

/// The instants and the offsets of a `TIMESTAMP_TZ` column. An instant is NULL
/// where the value is.
pub(crate) fn parts(array: &StructArray) -> (TimestampNanosecondArray, Int16Array) {
    let column = array.column(0).as_primitive::<TimestampNanosecondType>();
    let offsets = array.column(1).as_primitive::<Int16Type>().clone();
    // A NULL struct's children are arbitrary: mask them.
    let instants = TimestampNanosecondArray::from_iter(
        (0..array.len())
            .map(|i| (array.is_valid(i) && column.is_valid(i)).then(|| column.value(i))),
    );
    (instants.with_timezone("UTC"), offsets)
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

const MINUTE: i128 = 60_000_000_000;

/// A wall clock in `tz` as the instant and the zone's offset in minutes.
/// `string` says that it was written as text, which a skipped hour reads
/// differently ([`ltz::from_wall`]).
pub(crate) fn zoned_wall(wall: i128, tz: Tz, string: bool) -> Option<(i64, i16)> {
    let at = ltz::from_wall(wall, tz, string)?;
    // For a time the clock skips, a string keeps its wall clock and the offset
    // after the change; another value moves to the time after it.
    let shown = if string { wall } else { local(at, Some(&tz))? };
    // Whole minutes, so the wall clock is kept where the zone had seconds.
    let offset = (shown - i128::from(at)) / MINUTE;
    let instant = shown - offset * MINUTE;
    Some((i64::try_from(instant).ok()?, i16::try_from(offset).ok()?))
}

/// The zone's offset at an instant, in minutes.
fn offset_at(instant: i64, tz: Tz) -> Option<i16> {
    let offset = local(instant, Some(&tz))? - i128::from(instant);
    i16::try_from(offset / MINUTE).ok()
}

/// A timestamp string as the UTC instant and the offset it was written with;
/// without one it is a wall clock in `tz`.
fn parse(text: &str, tz: Tz) -> Option<(i64, i16)> {
    let (wall, offset) = detect::timestamp(text)?;
    let Some(offset) = offset else {
        return zoned_wall(wall, tz, true);
    };
    let instant = wall - i128::from(offset) * MINUTE;
    Some((i64::try_from(instant).ok()?, i16::try_from(offset).ok()?))
}

/// The instant and offset columns of `array`, which is a string, date,
/// timestamp or `TIMESTAMP_TZ` column; `Err` names the first bad string.
fn read(array: &ArrayRef, try_: bool, tz: Tz) -> Result<(TimestampNanosecondArray, Int16Array)> {
    if let Some(s) = array.as_any().downcast_ref::<StructArray>()
        && is_timestamp_tz(array.data_type())
    {
        return Ok(parts(s));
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
                match parse(text.value(i), tz) {
                    Some((instant, offset)) => {
                        instants.append_value(instant);
                        offsets.append_value(offset);
                    }
                    None if try_ => {
                        instants.append_null();
                        offsets.append_null();
                    }
                    None if detect::timestamp(text.value(i)).is_some() => {
                        return Err(sf(detect::far_timestamp(Some(text.value(i)))));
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
            let instant_already = matches!(array.data_type(), DataType::Timestamp(_, Some(_)));
            // A date past 2262 would be NULL without `safe: false`.
            let options = CastOptions {
                safe: false,
                ..CastOptions::default()
            };
            let ns_type = DataType::Timestamp(TimeUnit::Nanosecond, None);
            let ns = cast_with_options(array, &ns_type, &options).map_err(|_| ltz::overflow())?;
            let ns = ns.as_primitive::<TimestampNanosecondType>();
            let mut instants = TimestampNanosecondBuilder::with_capacity(ns.len());
            let mut offsets = Int16Builder::with_capacity(ns.len());
            for v in ns {
                let Some(v) = v else {
                    instants.append_null();
                    offsets.append_null();
                    continue;
                };
                let found = if instant_already {
                    offset_at(v, tz).map(|offset| (v, offset))
                } else {
                    zoned_wall(v.into(), tz, false)
                };
                match found {
                    Some((instant, offset)) => {
                        instants.append_value(instant);
                        offsets.append_value(offset);
                    }
                    None if try_ => {
                        instants.append_null();
                        offsets.append_null();
                    }
                    None => {
                        return Err(ltz::overflow());
                    }
                }
            }
            Ok((instants.finish().with_timezone("UTC"), offsets.finish()))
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
        let (instants, offsets) = read(&array, try_, ltz::zone(&self.time_zone)?)?;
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
    fn strings_keep_the_offset_after_the_space() {
        let wall = 1_704_164_645_000_000_000;
        let tz = ltz::zone("Asia/Tokyo").unwrap();
        let parse = |text| parse(text, tz);
        assert_eq!(
            parse("2024-01-02 03:04:05"),
            Some((wall - 9 * 3_600_000_000_000, 540))
        );
        assert_eq!(
            parse("2024-01-02 03:04:05 +01:00"),
            Some((wall - 3_600_000_000_000, 60))
        );
        assert_eq!(parse("2024-01-02 03:04:05 Z"), Some((wall, 0)));
        assert_eq!(parse("nope"), None);
    }

    #[test]
    fn values_are_cut_toward_the_past() {
        assert_eq!(cut(1_987_654_321, 1_000_000), 1_987_000_000);
        assert_eq!(cut(-1, 1_000_000_000), -1_000_000_000);
    }
}
