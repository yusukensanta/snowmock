//! The columns of the three timestamp types: which types the engine holds them
//! as, and their values as 128-bit nanoseconds.
//!
//! A `TIMESTAMP_NTZ` is its wall clock and a `TIMESTAMP_LTZ` its instant, both
//! since 1970; a `TIMESTAMP_TZ` is a struct of its instant and its offset
//! ([`crate::timestamp_tz`]). The engine counts them in 64 bits, which end in
//! 2262. They are to be wider (ADR 0016), so only this module and
//! [`crate::stamp_cast`] know how wide they are: all others ask here for a type and
//! read and build their columns here.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, Int16Array, StructArray, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Int16Type, TimeUnit, TimestampNanosecondType};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};

use crate::ltz::overflow;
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

// The engine has timestamps of its own too: of a file, and between two casts. These count
// as well.

/// Whether `ty` is a `TIMESTAMP_NTZ`.
pub(crate) fn is_ntz(ty: &DataType) -> bool {
    matches!(ty, DataType::Timestamp(_, None)) || Stamp::of(ty) == Some(Stamp::Ntz)
}

/// Whether `ty` is a `TIMESTAMP_LTZ`.
pub(crate) fn is_ltz(ty: &DataType) -> bool {
    matches!(ty, DataType::Timestamp(_, Some(_))) || Stamp::of(ty) == Some(Stamp::Ltz)
}

/// Whether `ty` is a `TIMESTAMP_NTZ` or a `TIMESTAMP_LTZ`.
pub(crate) fn is_ntz_or_ltz(ty: &DataType) -> bool {
    is_ntz(ty) || is_ltz(ty)
}

/// Whether `ty` is a `DATE`, a `TIME`, a `TIMESTAMP_NTZ` or a `TIMESTAMP_LTZ`, or an
/// interval. A `TIMESTAMP_TZ` isn't, as a struct isn't to the engine.
pub(crate) fn is_temporal(ty: &DataType) -> bool {
    ty.is_temporal() || is_ntz_or_ltz(ty)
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
    Ok((0..parts.len()).map(|i| zoned_row(parts, i)))
}

/// Row `i` of a `TIMESTAMP_TZ` column.
fn zoned_row(parts: &StructArray, i: usize) -> Option<(i128, i16)> {
    let instants = parts.column(0).as_primitive::<TimestampNanosecondType>();
    let offsets = parts.column(1).as_primitive::<Int16Type>();
    // What a NULL struct has in its fields is arbitrary.
    (parts.is_valid(i) && instants.is_valid(i) && offsets.is_valid(i))
        .then(|| (i128::from(instants.value(i)), offsets.value(i)))
}

/// The value of row `i` of a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` column.
pub(crate) fn value(array: &dyn Array, i: usize) -> Result<Option<i128>> {
    let Some(values) = array.as_primitive_opt::<TimestampNanosecondType>() else {
        return internal_err!("{} is no timestamp", array.data_type());
    };
    Ok(values.is_valid(i).then(|| values.value(i).into()))
}

/// The instant and the offset of row `i` of a `TIMESTAMP_TZ` column.
pub(crate) fn zoned_value(array: &dyn Array, i: usize) -> Result<Option<(i128, i16)>> {
    if !is_timestamp_tz(array.data_type()) {
        return internal_err!("{} is no TIMESTAMP_TZ", array.data_type());
    }
    Ok(zoned_row(array.as_struct(), i))
}

/// The values of the engine's own timestamps, which count nanoseconds in 64 bits.
pub(crate) fn of_engine(array: &dyn Array) -> Result<impl Iterator<Item = Option<i128>>> {
    let Some(values) = array.as_primitive_opt::<TimestampNanosecondType>() else {
        return internal_err!("{} is no timestamp of the engine", array.data_type());
    };
    Ok(values.iter().map(|v| v.map(i128::from)))
}

/// A column of the engine's own timestamps, without a zone. A value that they can't
/// hold fails with `far`.
pub(crate) fn to_engine(
    values: impl Iterator<Item = Result<Option<i128>>>,
    far: impl Fn() -> DataFusionError,
) -> Result<ArrayRef> {
    let narrow = |v| i64::try_from(v).map_err(|_| far());
    let out = values
        .map(|value| value?.map(narrow).transpose())
        .collect::<Result<TimestampNanosecondArray>>()?;
    Ok(Arc::new(out))
}

/// The wall clock of an instant at an offset in minutes.
pub(crate) fn at_offset(instant: i128, minutes: i16) -> i128 {
    instant + i128::from(minutes) * MINUTE
}

// In this module the checks of the range are `held`, `fits` and `clamped` only, so a wider type
// needs them here as well.

/// Whether the engine can hold a value.
pub(crate) fn fits(value: i128) -> bool {
    i64::try_from(value).is_ok()
}

/// A value, or the nearest one that the engine can hold.
pub(crate) fn clamped(value: i128) -> i128 {
    value.clamp(i64::MIN.into(), i64::MAX.into())
}

/// A value as the engine holds it, or the error `far` for one that it can't.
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

/// One `TIMESTAMP_NTZ`, or a `TIMESTAMP_LTZ` with `ltz`.
pub(crate) fn scalar(ltz: bool, value: Option<i128>) -> Result<ScalarValue> {
    ScalarValue::try_from_array(&column(ltz, std::iter::once(Ok(value)), overflow)?, 0)
}

/// A value without the digits after `scale` ones, cut toward the past.
pub(crate) fn cut(value: i128, scale: u32) -> i128 {
    let step = 10_i128.pow(9_u32.saturating_sub(scale));
    value.div_euclid(step) * step
}

/// [`cut`] for each value of a column of any of the three types.
pub(crate) fn cut_column(array: &dyn Array, scale: u32) -> Result<ArrayRef> {
    match Stamp::of(array.data_type()) {
        Some(Stamp::Tz) => {
            let cut = |(at, minutes)| (cut(at, scale), minutes);
            zoned_column(zoned(array)?.map(|v| Ok(v.map(cut))), overflow)
        }
        Some(stamp) => {
            let out = values(array)?.map(|v| Ok(v.map(|v| cut(v, scale))));
            column(stamp == Stamp::Ltz, out, overflow)
        }
        None => internal_err!("{} is no timestamp", array.data_type()),
    }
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

    #[test]
    fn values_are_cut_toward_the_past() {
        let v = 1_704_164_645_987_654_321;
        assert_eq!(cut(v, 3), 1_704_164_645_987_000_000);
        assert_eq!(cut(v, 0), 1_704_164_645_000_000_000);
        assert_eq!(cut(v, 9), v);
        // Before 1970 the cut still goes to the earlier instant.
        assert_eq!(cut(-1, 0), -1_000_000_000);
        // At the first instant there is no earlier one to go to.
        let first = [Some(i64::MIN.into())];
        for made in [
            column(false, first.into_iter().map(Ok), far).unwrap(),
            column(true, first.into_iter().map(Ok), far).unwrap(),
            zoned_column(first.into_iter().map(|v| Ok(v.map(|v| (v, 0)))), far).unwrap(),
        ] {
            let same = cut_column(&made, 9).unwrap();
            assert_eq!(&same, &made);
            let error = cut_column(&made, 3).unwrap_err().to_string();
            assert!(error.contains("1677-09-21"), "{error}");
        }
    }
}
