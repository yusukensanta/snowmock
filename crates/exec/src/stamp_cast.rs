//! The casts to and from timestamps in which no time zone has a part.
//!
//! The engine has them too, but only for the timestamps that it counts in 64
//! bits. The ones here read and build timestamps through [`crate::instants`], so
//! they don't depend on how wide those are (ADR 0016). [`crate::ltz`] has the casts
//! that a zone changes, and puts these in the place of the engine's.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Date32Array, Time64NanosecondArray};
use arrow::compute::{CastOptions, cast_with_options};
use arrow::datatypes::{
    DataType, Date32Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampSecondType,
};
use datafusion::error::{DataFusionError, Result};
use snowmock_core::SfError;

use crate::instants::{self, Stamp};
use crate::ltz::overflow;
use crate::{as_text, detect};

const DAY: i128 = 86_400_000_000_000;

/// The timestamp of 64 bits that the engine casts to and from.
const ENGINE: DataType = DataType::Timestamp(TimeUnit::Nanosecond, None);

/// Whether the engine's cast from `from` to `to` has a `TIMESTAMP_NTZ` or
/// `TIMESTAMP_LTZ` on one side.
pub(crate) fn is_one(from: &DataType, to: &DataType) -> bool {
    let stamp = |ty| matches!(Stamp::of(ty), Some(Stamp::Ntz | Stamp::Ltz));
    from != to && !from.is_null() && (stamp(from) || stamp(to))
}

/// `array` as `to`, one of which is a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`. The wall
/// clock of a `TIMESTAMP_LTZ` is the one in UTC, as in the engine. `safe` makes a
/// value that doesn't convert NULL, as `TRY_CAST` does.
pub(crate) fn cast(array: &ArrayRef, to: &DataType, safe: bool) -> Result<ArrayRef> {
    if let Some(stamp) = Stamp::of(to).filter(|stamp| *stamp != Stamp::Tz) {
        let values = nanos(array, safe)?.into_iter().map(|at| match at {
            Some(at) if safe && !instants::fits(at) => Ok(None),
            at => Ok(at),
        });
        return instants::column(stamp == Stamp::Ltz, values, overflow);
    }
    let options = CastOptions {
        safe,
        ..CastOptions::default()
    };
    let values = instants::values(array)?;
    Ok(match to {
        DataType::Date32 => Arc::new(
            values
                .map(|at| {
                    let days = at.map(|at| i32::try_from(day_and_time(at).0));
                    days.transpose().map_err(|_| overflow())
                })
                .collect::<Result<Date32Array>>()?,
        ),
        DataType::Time64(TimeUnit::Nanosecond) => Arc::new(
            values
                .map(|at| {
                    let time = at.map(|at| i64::try_from(day_and_time(at).1));
                    time.transpose().map_err(|_| overflow())
                })
                .collect::<Result<Time64NanosecondArray>>()?,
        ),
        to if to.is_string() => cast_with_options(&as_text::to_text(array)?, to, &options)?,
        // What else the engine makes of a timestamp, it makes of its own.
        to => {
            let own = instants::to_engine(values.map(Ok), overflow)?;
            cast_with_options(&own, to, &options)?
        }
    })
}

/// The days since 1970 and the nanoseconds since midnight of a wall clock. A division
/// of 128 bits is slow, and few values need one.
fn day_and_time(at: i128) -> (i128, i128) {
    const SHORT: i64 = 86_400_000_000_000;
    match i64::try_from(at) {
        Ok(at) => (at.div_euclid(SHORT).into(), at.rem_euclid(SHORT).into()),
        Err(_) => (at.div_euclid(DAY), at.rem_euclid(DAY)),
    }
}

/// The nanoseconds since 1970 of text, dates, timestamps and what else the engine
/// casts to one. A text that is no timestamp is NULL if `safe`. A value can be
/// outside the range.
pub(crate) fn nanos(array: &ArrayRef, safe: bool) -> Result<Vec<Option<i128>>> {
    macro_rules! units {
        ($unit:ty, $nanos:expr) => {
            array
                .as_primitive::<$unit>()
                .iter()
                .map(|v| v.map(|v| i128::from(v) * $nanos))
                .collect()
        };
    }
    let options = CastOptions {
        safe,
        ..CastOptions::default()
    };
    if matches!(Stamp::of(array.data_type()), Some(Stamp::Ntz | Stamp::Ltz)) {
        return Ok(instants::values(array)?.collect());
    }
    Ok(match array.data_type() {
        DataType::Date32 => units!(Date32Type, DAY),
        DataType::Timestamp(TimeUnit::Second, _) => units!(TimestampSecondType, 1_000_000_000),
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            units!(TimestampMillisecondType, 1_000_000)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => units!(TimestampMicrosecondType, 1_000),
        ty if ty.is_string() => {
            let texts = cast_with_options(array, &DataType::Utf8, &options)?;
            let read = |text: &str| match wall(text) {
                Err(_) if safe => Ok(None),
                wall => wall.map(Some),
            };
            texts
                .as_string::<i32>()
                .iter()
                .map(|text| text.map_or(Ok(None), read))
                .collect::<Result<_, SfError>>()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        _ => {
            let own = cast_with_options(array, &ENGINE, &options)?;
            instants::of_engine(&own)?.collect()
        }
    })
}

/// The wall clock that `text` has, whatever offset it names.
fn wall(text: &str) -> Result<i128, SfError> {
    let Some((wall, _)) = detect::timestamp(text) else {
        return Err(crate::cast::not_recognized("100035", "Timestamp", text));
    };
    if instants::fits(wall) {
        Ok(wall)
    } else {
        Err(detect::far_timestamp(Some(text)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::instants::{ltz_type, ntz_type};
    use arrow::array::{StringArray, TimestampSecondArray, new_null_array};

    fn texts(texts: &[Option<&str>]) -> ArrayRef {
        Arc::new(StringArray::from(texts.to_vec()))
    }

    /// Whatever the engine casts, it casts to the same.
    #[test]
    fn casts_are_as_the_engines() {
        let options = CastOptions {
            safe: false,
            ..CastOptions::default()
        };
        let dates: ArrayRef = Arc::new(Date32Array::from(vec![Some(0), None, Some(-1), Some(9)]));
        let seconds: ArrayRef = Arc::new(TimestampSecondArray::from(vec![Some(-1), None]));
        let whole: ArrayRef = Arc::new(arrow::array::Int64Array::from(vec![Some(-5), None]));
        let ends = [Some(i64::MIN.into()), None, Some(-1), Some(i64::MAX.into())];
        for ltz in [false, true] {
            let to = if ltz { ltz_type() } else { ntz_type() };
            for from in [&dates, &seconds, &whole] {
                let engine = cast_with_options(from, &to, &options).unwrap();
                assert_eq!(&cast(from, &to, false).unwrap(), &engine);
            }
            let stamps = instants::column(ltz, ends.into_iter().map(Ok), overflow).unwrap();
            for to in [
                DataType::Date32,
                DataType::Time64(TimeUnit::Nanosecond),
                DataType::Timestamp(TimeUnit::Second, None),
                DataType::Int64,
            ] {
                let engine = cast_with_options(&stamps, &to, &options).unwrap();
                assert_eq!(&cast(&stamps, &to, false).unwrap(), &engine, "{to}");
            }
        }
    }

    #[test]
    fn a_text_is_read_without_its_offset() {
        let read = texts(&[Some("1970-01-01 00:00:01 +05:00"), None, Some("1")]);
        let out = cast(&read, &ntz_type(), false).unwrap();
        let second = Some(1_000_000_000);
        let values: Vec<_> = instants::values(&out).unwrap().collect();
        assert_eq!(values, [second, None, second]);
    }

    #[test]
    fn what_does_not_convert_fails_or_is_null() {
        let far: ArrayRef = Arc::new(Date32Array::from(vec![2_932_896]));
        for (from, error) in [
            (texts(&[Some("x")]), "Timestamp 'x' is not recognized"),
            (texts(&[Some("9999-12-31")]), "'9999-12-31', outside"),
            (far, "a timestamp outside"),
        ] {
            let found = cast(&from, &ntz_type(), false).unwrap_err().to_string();
            assert!(found.contains(error), "{found}");
            let tried = cast(&from, &ntz_type(), true).unwrap();
            assert_eq!(&tried, &new_null_array(&ntz_type(), 1));
        }
    }
}
