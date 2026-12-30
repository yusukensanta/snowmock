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
use std::sync::{Arc, LazyLock};

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, FieldRef, Fields};
use datafusion::common::ScalarValue;
use datafusion::common::internal_err;
use datafusion::common::metadata::FieldMetadata;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    Volatility,
};
use snowmock_core::SfError;

use crate::cast::not_recognized;
use crate::date_trunc::local;
use crate::instants::{self, is_ltz, is_ntz_or_ltz, ltz_type};
use crate::now::SCALE;
use crate::stamp_cast;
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

pub(crate) fn fields() -> Fields {
    FIELDS.clone()
}

/// Made once: the type of each cell of a result is compared with them.
static FIELDS: LazyLock<Fields> = LazyLock::new(|| {
    Fields::from(vec![
        Field::new(INSTANT, ltz_type(), true),
        Field::new(OFFSET, DataType::Int16, true),
    ])
});

/// Whether `t` is the struct a `TIMESTAMP_TZ` is held as.
pub(crate) fn is_timestamp_tz(t: &DataType) -> bool {
    matches!(t, DataType::Struct(f) if *f == *FIELDS)
}

/// `array`, strings, dates or timestamps, as a `TIMESTAMP_TZ` column of scale 9:
/// what a cast gives in a session in the zone `tz`. `safe` makes a string that
/// is no timestamp NULL.
pub(crate) fn from_array(array: &ArrayRef, tz: Tz, safe: bool) -> Result<ArrayRef> {
    let values = read(array, safe, tz)?;
    instants::zoned_column(values.into_iter().map(Ok), ltz::overflow)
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

const MINUTE: i128 = 60_000_000_000;

/// A wall clock in `tz` as the instant and the zone's offset in minutes.
/// `string` says that it was written as text, which a skipped hour reads
/// differently ([`ltz::from_wall`]).
pub(crate) fn zoned_wall(wall: i128, tz: Tz, string: bool) -> Option<(i128, i16)> {
    let at = ltz::from_wall(wall, tz, string)?;
    // For a time the clock skips, a string keeps its wall clock and the offset
    // after the change; another value moves to the time after it.
    let shown = if string { wall } else { local(at, Some(&tz))? };
    // Whole minutes, so the wall clock is kept where the zone had seconds.
    let offset = (shown - at) / MINUTE;
    Some((shown - offset * MINUTE, i16::try_from(offset).ok()?))
}

/// The zone's offset at an instant, in minutes.
fn offset_at(instant: i128, tz: Tz) -> Option<i16> {
    let offset = local(instant, Some(&tz))? - instant;
    i16::try_from(offset / MINUTE).ok()
}

/// A timestamp string as the UTC instant and the offset it was written with;
/// without one it is a wall clock in `tz`. `None` for one that the engine can't
/// hold, too.
fn parse(text: &str, tz: Tz) -> Option<(i128, i16)> {
    let (wall, offset) = detect::timestamp(text)?;
    let value = match offset {
        None => zoned_wall(wall, tz, true)?,
        Some(offset) => (
            wall - i128::from(offset) * MINUTE,
            i16::try_from(offset).ok()?,
        ),
    };
    instants::fits(value.0).then_some(value)
}

/// The instants and the offsets of `array`, which is a string, date, timestamp or
/// `TIMESTAMP_TZ` column; `Err` names the first bad string.
fn read(array: &ArrayRef, try_: bool, tz: Tz) -> Result<Vec<Option<(i128, i16)>>> {
    let unread = |text: &str| {
        sf(if detect::timestamp(text).is_some() {
            detect::far_timestamp(Some(text))
        } else {
            not_recognized("100035", "Timestamp", text)
        })
    };
    match array.data_type() {
        ty if is_timestamp_tz(ty) => Ok(instants::zoned(array)?.collect()),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            let text = cast(array, &DataType::Utf8)?;
            let read = |text: &str| match parse(text, tz) {
                None if !try_ => Err(unread(text)),
                value => Ok(value),
            };
            text.as_string::<i32>()
                .iter()
                .map(|text| text.map_or(Ok(None), read))
                .collect()
        }
        DataType::Null => Ok(vec![None; array.len()]),
        ty if matches!(ty, DataType::Date32 | DataType::Date64) || is_ntz_or_ltz(ty) => {
            let instant_already = is_ltz(ty);
            let read = |at: i128| {
                let found = if instant_already {
                    offset_at(at, tz).map(|offset| (at, offset))
                } else {
                    zoned_wall(at, tz, false)
                };
                match found.filter(|(at, _)| instants::fits(*at)) {
                    None if !try_ => Err(ltz::overflow()),
                    value => Ok(value),
                }
            };
            stamp_cast::nanos(array, try_)?
                .into_iter()
                .map(|at| at.map_or(Ok(None), read))
                .collect()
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
        let (mut scale, try_) = options(
            args.scalar_arguments.get(1).copied().flatten(),
            args.scalar_arguments.get(2).copied().flatten(),
        )?;
        let Some(input) = args.arg_fields.first() else {
            return internal_err!("{NAME} takes three arguments");
        };
        // A number has its own decimal places, whatever the type says. The
        // cast of it is rewritten once the statement is planned
        // ([`crate::format_funcs::from_numbers`]).
        let from = input.data_type();
        if from.is_integer() || matches!(from, DataType::Decimal128(..)) {
            scale = u32::from(crate::format_funcs::places(from).min(9));
        }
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
        let array = value.to_array(args.number_rows)?;
        let values = read(&array, try_, ltz::zone(&self.time_zone)?)?;
        let cut = values.into_iter().map(|value| {
            let cut = value.map(|(at, offset)| (instants::cut(at, scale), offset));
            Ok(cut.filter(|(at, _)| !try_ || instants::fits(*at)))
        });
        let out = instants::zoned_column(cut, ltz::overflow)?;
        Ok(ColumnarValue::Array(out))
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
}
