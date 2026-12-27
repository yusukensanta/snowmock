//! The columns of the three timestamp types: which types the engine holds them
//! as, and their values as 128-bit nanoseconds.
//!
//! A `TIMESTAMP_NTZ` is its wall clock and a `TIMESTAMP_LTZ` its instant, both
//! since 1970; a `TIMESTAMP_TZ` is a struct of its instant and its offset
//! ([`crate::timestamp_tz`]). The engine counts them in 64 bits, which end in
//! 2262. They are to be wider (ADR 0016). A function that reads and builds its
//! columns here doesn't know how wide they are; the others are to follow.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Int16Array, StructArray, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Int16Type, TimeUnit, TimestampNanosecondType};
use datafusion::common::internal_err;
use datafusion::error::{DataFusionError, Result};

use crate::timestamp_tz::{fields, is_timestamp_tz};

/// Nanoseconds in a minute, which an offset counts.
const MINUTE: i128 = 60_000_000_000;

/// The type of a timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stamp {
    Ntz,
    Ltz,
    Tz,
}

impl Stamp {
    /// The one that the engine holds as `ty`.
    pub(crate) fn of(ty: &DataType) -> Option<Self> {
        match ty {
            DataType::Timestamp(TimeUnit::Nanosecond, None) => Some(Self::Ntz),
            DataType::Timestamp(TimeUnit::Nanosecond, Some(_)) => Some(Self::Ltz),
            ty if is_timestamp_tz(ty) => Some(Self::Tz),
            _ => None,
        }
    }
}

/// What the engine holds a `TIMESTAMP_NTZ` as.
pub(crate) fn ntz_type() -> DataType {
    DataType::Timestamp(TimeUnit::Nanosecond, None)
}

/// What the engine holds a `TIMESTAMP_LTZ` as.
pub(crate) fn ltz_type() -> DataType {
    DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
}

/// The values of a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` column.
pub(crate) fn values(array: &dyn Array) -> Result<impl Iterator<Item = Option<i128>>> {
    let Some(values) = array.as_primitive_opt::<TimestampNanosecondType>() else {
        return internal_err!("{} is no timestamp", array.data_type());
    };
    Ok(values.iter().map(|v| v.map(i128::from)))
}

/// The instants of a `TIMESTAMP_TZ` column and their minutes east of UTC.
pub(crate) fn zoned(array: &dyn Array) -> Result<impl Iterator<Item = Option<(i128, i16)>>> {
    if !is_timestamp_tz(array.data_type()) {
        return internal_err!("{} is no TIMESTAMP_TZ", array.data_type());
    }
    let parts = array.as_struct();
    let instants = parts.column(0).as_primitive::<TimestampNanosecondType>();
    let offsets = parts.column(1).as_primitive::<Int16Type>();
    // What a NULL struct has in its fields is arbitrary.
    Ok((0..parts.len()).map(|i| {
        (parts.is_valid(i) && instants.is_valid(i))
            .then(|| (i128::from(instants.value(i)), offsets.value(i)))
    }))
}

/// The wall clock of an instant at an offset in minutes.
pub(crate) fn at_offset(instant: i128, minutes: i16) -> i128 {
    instant + i128::from(minutes) * MINUTE
}

/// A value as the engine holds it, or the error `far` for one that it can't. This
/// is the only check of the range, so a wider type needs one here as well.
fn held(value: i128, far: &impl Fn() -> DataFusionError) -> Result<i64> {
    i64::try_from(value).map_err(|_| far())
}

/// A column of `TIMESTAMP_NTZ`, or of `TIMESTAMP_LTZ` with `ltz`. A value that
/// the engine can't hold fails with `far`.
pub(crate) fn column(
    ltz: bool,
    values: impl Iterator<Item = Result<Option<i128>>>,
    far: impl Fn() -> DataFusionError,
) -> Result<ArrayRef> {
    let out = values
        .map(|value| value?.map(|v| held(v, &far)).transpose())
        .collect::<Result<TimestampNanosecondArray>>()?;
    Ok(Arc::new(if ltz { out.with_timezone("UTC") } else { out }))
}

/// A column of `TIMESTAMP_TZ`, of instants and their minutes east of UTC. An
/// instant that the engine can't hold fails with `far`.
pub(crate) fn zoned_column(
    values: impl Iterator<Item = Result<Option<(i128, i16)>>>,
    far: impl Fn() -> DataFusionError,
) -> Result<ArrayRef> {
    let (mut instants, mut offsets) = (Vec::new(), Vec::new());
    for value in values {
        let value = value?;
        instants.push(value.map(|(at, _)| held(at, &far)).transpose()?);
        offsets.push(value.map(|(_, minutes)| minutes));
    }
    let instants = TimestampNanosecondArray::from(instants).with_timezone("UTC");
    let nulls = instants.nulls().cloned();
    let columns: Vec<ArrayRef> = vec![Arc::new(instants), Arc::new(Int16Array::from(offsets))];
    Ok(Arc::new(StructArray::try_new(fields(), columns, nulls)?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn far() -> DataFusionError {
        DataFusionError::Internal("far".into())
    }

    #[test]
    fn a_column_gives_the_values_that_it_was_made_of() {
        let ends = [Some(i64::MIN.into()), None, Some(-1), Some(i64::MAX.into())];
        for (ltz, ty, stamp) in [
            (false, ntz_type(), Stamp::Ntz),
            (true, ltz_type(), Stamp::Ltz),
        ] {
            let made = column(ltz, ends.into_iter().map(Ok), far).unwrap();
            assert_eq!(made.data_type(), &ty);
            assert_eq!(Stamp::of(&ty), Some(stamp));
            assert_eq!(values(&made).unwrap().collect::<Vec<_>>(), ends);
            assert!(zoned(&made).is_err());
        }
        let ends = ends.map(|v| v.map(|v| (v, -480)));
        let made = zoned_column(ends.into_iter().map(Ok), far).unwrap();
        assert_eq!(Stamp::of(made.data_type()), Some(Stamp::Tz));
        assert_eq!(zoned(&made).unwrap().collect::<Vec<_>>(), ends);
        assert!(values(&made).is_err());
    }

    #[test]
    fn a_value_past_the_ends_is_the_error_of_the_caller() {
        for value in [i128::from(i64::MAX) + 1, i128::from(i64::MIN) - 1] {
            let one = |v| std::iter::once(Ok(Some(v)));
            for made in [
                column(false, one(value), far),
                zoned_column(std::iter::once(Ok(Some((value, 0)))), far),
            ] {
                assert!(made.unwrap_err().to_string().contains("far"), "{value}");
            }
        }
        assert_eq!(at_offset(0, -1), -60_000_000_000);
    }
}
