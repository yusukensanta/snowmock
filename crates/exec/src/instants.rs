//! The columns of the three timestamp types: which types the engine holds them
//! as, and their values as 128-bit nanoseconds.
//!
//! A `TIMESTAMP_NTZ` is its wall clock and a `TIMESTAMP_LTZ` its instant, both
//! since 1970; a `TIMESTAMP_TZ` is a struct of its instant and its offset
//! ([`crate::timestamp_tz`]).
//!
//! The engine's own timestamps count them in 64 bits, which end in 2262. So here they
//! are bytes of a fixed size (ADR 0016): the 128-bit number, the most significant byte
//! first, with the sign bit flipped, so that the order of the bytes is that of time and
//! the engine compares, groups and sorts them as they are. A `TIMESTAMP_LTZ` has one
//! more byte, always 0, which makes it another type. Only this module knows that: all
//! others ask here for a type and read and build their columns here.
//!
//! The range is that of the calendar ([`LAST_DAY`]).

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, FixedSizeBinaryArray, FixedSizeBinaryBuilder, Int16Array,
    StructArray, TimestampNanosecondArray,
};
use arrow::datatypes::{DataType, Int16Type, TimeUnit, TimestampNanosecondType};
use datafusion::common::{ScalarValue, internal_err};
use datafusion::error::{DataFusionError, Result};

use crate::ltz::overflow;
use crate::timestamp_tz::{fields, is_timestamp_tz};

/// Nanoseconds in a minute, which an offset counts.
const MINUTE: i128 = 60_000_000_000;

/// How many bytes a `TIMESTAMP_NTZ` has.
const NTZ: i32 = 16;
/// How many a `TIMESTAMP_LTZ` has.
const LTZ: i32 = 17;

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
            DataType::FixedSizeBinary(NTZ) => Some(Self::Ntz),
            DataType::FixedSizeBinary(LTZ) => Some(Self::Ltz),
            ty if is_timestamp_tz(ty) => Some(Self::Tz),
            _ => None,
        }
    }
}

/// What the engine holds a `TIMESTAMP_NTZ` as.
pub(crate) fn ntz_type() -> DataType {
    DataType::FixedSizeBinary(NTZ)
}

/// What the engine holds a `TIMESTAMP_LTZ` as.
pub(crate) fn ltz_type() -> DataType {
    DataType::FixedSizeBinary(LTZ)
}

// The engine has timestamps of its own too: of a file, and between two casts. These count
// as well.

/// `error`, a text of the engine, with the names of the timestamps in place of the types
/// that it knows them as.
pub(crate) fn with_names(error: &str) -> String {
    let shown = |ty: DataType| ty.to_string();
    error
        .replace(&shown(DataType::Struct(fields())), "TIMESTAMP_TZ")
        .replace(&shown(ltz_type()), "TIMESTAMP_LTZ")
        // Before the type of its bytes, which is that of a `TIMESTAMP_NTZ`.
        .replace(&shown(crate::uuid_type::struct_type()), "UUID")
        .replace(&shown(ntz_type()), "TIMESTAMP_NTZ")
}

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

/// The number that a timestamp's bytes stand for. `None` for other bytes: too few, too
/// many, or with another last byte than a `TIMESTAMP_LTZ` has.
fn number(bytes: &[u8]) -> Option<i128> {
    let (number, rest) = bytes.split_first_chunk::<16>()?;
    matches!(rest, [] | [0]).then(|| i128::from_be_bytes(*number) ^ i128::MIN)
}

/// The bytes of a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` column, each of which is a
/// [`number`].
fn stamps(array: &dyn Array) -> Result<&FixedSizeBinaryArray> {
    if !matches!(Stamp::of(array.data_type()), Some(Stamp::Ntz | Stamp::Ltz)) {
        return internal_err!("{} is no timestamp", array.data_type());
    }
    let stamps = array.as_fixed_size_binary();
    if stamps.iter().flatten().any(|bytes| number(bytes).is_none()) {
        return internal_err!("bytes that are no timestamp");
    }
    Ok(stamps)
}

/// The values of a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` column.
pub(crate) fn values(array: &dyn Array) -> Result<impl Iterator<Item = Option<i128>>> {
    Ok(stamps(array)?.iter().map(|v| v.and_then(number)))
}

/// The instants of a `TIMESTAMP_TZ` column and their minutes east of UTC.
pub(crate) fn zoned(array: &dyn Array) -> Result<impl Iterator<Item = Option<(i128, i16)>>> {
    if !is_timestamp_tz(array.data_type()) {
        return internal_err!("{} is no TIMESTAMP_TZ", array.data_type());
    }
    let parts = array.as_struct();
    stamps(parts.column(0))?;
    Ok((0..parts.len()).map(|i| zoned_row(parts, i)))
}

/// Row `i` of a `TIMESTAMP_TZ` column.
fn zoned_row(parts: &StructArray, i: usize) -> Option<(i128, i16)> {
    let instants = parts.column(0).as_fixed_size_binary();
    let offsets = parts.column(1).as_primitive::<Int16Type>();
    // What a NULL struct has in its fields is arbitrary.
    let is_valid = parts.is_valid(i) && instants.is_valid(i) && offsets.is_valid(i);
    let instant = is_valid.then(|| number(instants.value(i)))??;
    Some((instant, offsets.value(i)))
}

/// The value of row `i` of a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` column.
pub(crate) fn value(array: &dyn Array, i: usize) -> Result<Option<i128>> {
    let row = array.slice(i, 1);
    Ok(stamps(&row)?.iter().next().flatten().and_then(number))
}

/// The instant and the offset of row `i` of a `TIMESTAMP_TZ` column.
pub(crate) fn zoned_value(array: &dyn Array, i: usize) -> Result<Option<(i128, i16)>> {
    if !is_timestamp_tz(array.data_type()) {
        return internal_err!("{} is no TIMESTAMP_TZ", array.data_type());
    }
    let row = array.slice(i, 1);
    Ok(zoned(&row)?.next().flatten())
}

/// The engine's own type for a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`.
pub(crate) fn engines_type(ty: &DataType) -> Option<DataType> {
    let zone = match Stamp::of(ty)? {
        Stamp::Ntz => None,
        Stamp::Ltz => Some("UTC".into()),
        Stamp::Tz => return None,
    };
    Some(DataType::Timestamp(TimeUnit::Nanosecond, zone))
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

// The checks of the range are `held`, `fits` and `clamped` only.

/// How many days a timestamp can be before or after 1970: about 246,000 years. The
/// calendar that the zones are computed with ends a little later, in the year 262142.
pub(crate) const LAST_DAY: i64 = 90_000_000;

/// The end of the range, in nanoseconds.
const LAST: i128 = LAST_DAY as i128 * 1440 * MINUTE;

/// Whether a timestamp can have this value, in nanoseconds since 1970.
#[must_use]
pub fn fits(value: i128) -> bool {
    (-LAST..=LAST).contains(&value)
}

/// A value, or the nearest one that a timestamp can have.
pub(crate) fn clamped(value: i128) -> i128 {
    value.clamp(-LAST, LAST)
}

/// The value, or the error `far` for one that no timestamp can have.
fn held(value: i128, far: &impl Fn() -> DataFusionError) -> Result<i128> {
    if fits(value) { Ok(value) } else { Err(far()) }
}

/// The bytes of each value, with the one more of a `TIMESTAMP_LTZ` if `ltz`.
fn bytes(ltz: bool, values: impl Iterator<Item = Result<Option<i128>>>) -> Result<ArrayRef> {
    let mut out = FixedSizeBinaryBuilder::new(if ltz { LTZ } else { NTZ });
    for value in values {
        match value?.map(|number| (number ^ i128::MIN).to_be_bytes()) {
            Some(number) if ltz => {
                let mut bytes = [0; 17];
                bytes[..16].copy_from_slice(&number);
                out.append_value(bytes)?;
            }
            Some(number) => out.append_value(number)?,
            None => out.append_null(),
        }
    }
    Ok(Arc::new(out.finish()))
}

/// A column of `TIMESTAMP_NTZ`, or of `TIMESTAMP_LTZ` with `ltz`. A value that
/// is out of range fails with `far`.
pub(crate) fn column(
    ltz: bool,
    values: impl Iterator<Item = Result<Option<i128>>>,
    far: impl Fn() -> DataFusionError,
) -> Result<ArrayRef> {
    bytes(
        ltz,
        values.map(|value| value?.map(|v| held(v, &far)).transpose()),
    )
}

/// A column of `TIMESTAMP_TZ`, of instants and their minutes east of UTC. An
/// instant out of range fails with `far`.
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
    let instants = bytes(true, instants.into_iter().map(Ok))?;
    let nulls = instants.nulls().cloned();
    let columns: Vec<ArrayRef> = vec![instants, Arc::new(Int16Array::from(offsets))];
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
        assert!(fits(LAST) && fits(-LAST));
        assert_eq!([clamped(LAST + 1), clamped(-LAST - 1)], [LAST, -LAST]);
        for value in [LAST + 1, -LAST - 1] {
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
    fn an_error_names_the_types_as_snowflake_does() {
        let tz = DataType::Struct(fields());
        let error = format!("no {} or {} with {tz}", ntz_type(), ltz_type());
        let named = "no TIMESTAMP_NTZ or TIMESTAMP_LTZ with TIMESTAMP_TZ";
        assert_eq!(with_names(&error), named);
    }

    /// Not 1970, which the engine would show for a value.
    #[test]
    fn other_bytes_are_an_error_and_no_timestamp() {
        let bytes = |one: &[u8]| -> ArrayRef {
            let one = std::iter::once(one.to_vec());
            Arc::new(FixedSizeBinaryArray::try_from_iter(one).unwrap())
        };
        let mut last = [0x80; 17];
        assert!(values(&bytes(&last)).is_err() && value(&bytes(&last), 0).is_err());
        last[16] = 0;
        assert!(value(&bytes(&last), 0).unwrap().is_some());
        for size in [1, 8, 15, 18] {
            let array = bytes(&vec![0x80; size]);
            assert!(
                values(&array).is_err() && value(&array, 0).is_err(),
                "{size}"
            );
        }
    }

    #[test]
    fn values_are_cut_toward_the_past() {
        let v = 1_704_164_645_987_654_321;
        assert_eq!(cut(v, 3), 1_704_164_645_987_000_000);
        assert_eq!(cut(v, 0), 1_704_164_645_000_000_000);
        assert_eq!(cut(v, 9), v);
        // Before 1970 the cut still goes to the earlier instant.
        assert_eq!(cut(-1, 0), -1_000_000_000);
        // Also from the first instant that 64 bits have.
        let first = [Some(i64::MIN.into())];
        for made in [
            column(false, first.into_iter().map(Ok), far).unwrap(),
            column(true, first.into_iter().map(Ok), far).unwrap(),
            zoned_column(first.into_iter().map(|v| Ok(v.map(|v| (v, 0)))), far).unwrap(),
        ] {
            let same = cut_column(&made, 9).unwrap();
            assert_eq!(&same, &made);
            let earlier = cut_column(&made, 3).unwrap();
            let earlier = match Stamp::of(earlier.data_type()) {
                Some(Stamp::Tz) => zoned_value(&earlier, 0).unwrap().map(|(at, _)| at),
                _ => value(&earlier, 0).unwrap(),
            };
            assert_eq!(earlier, Some(-9_223_372_036_855_000_000));
        }
    }
}
