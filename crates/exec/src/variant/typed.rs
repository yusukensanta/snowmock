//! The values in a `VARIANT` that JSON has no form for: dates, times,
//! timestamps and binary.
//!
//! Such a value keeps its type: `TYPEOF` names it, and a cast to another type
//! mostly fails (recorded 2026-12-25). In JSON it is printed as a string. The
//! text that the engine holds writes it as a word that starts with `@`, which
//! only [`super::json::read`] knows ([`Typed::stored`]).

use arrow::array::timezone::Tz;
use snowmock_core::civil;

use crate::date_trunc::{instant, local};
use crate::{as_text, ltz};

const SECOND: i128 = 1_000_000_000;

/// A value of a type that JSON doesn't have. Times are in nanoseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// A `DATE`: days since 1970.
    Date(i32),
    /// A `TIME`: since midnight.
    Time(i64),
    /// A `TIMESTAMP_NTZ`: the wall clock since 1970.
    Ntz(i64),
    /// A `TIMESTAMP_LTZ`: the instant, and the seconds east of UTC of the
    /// session that made the value, which is how it is printed. Some time zones
    /// had an offset with seconds before 1972.
    Ltz(i64, i32),
    /// A `TIMESTAMP_TZ`: the instant and its minutes east of UTC.
    Tz(i64, i16),
    /// A `BINARY`.
    Binary(Vec<u8>),
}

/// The wall clock of an instant at an offset in minutes.
fn at(instant: i64, offset: i16) -> i128 {
    i128::from(instant) + i128::from(offset) * 60 * SECOND
}

/// The seconds east of UTC of `zone` at an instant.
pub(super) fn offset(instant: i64, zone: Tz) -> Option<i32> {
    let east = local(instant, Some(&zone))? - i128::from(instant);
    i32::try_from(east / SECOND).ok()
}

/// A wall clock and its offset as text that the engine reads as an instant.
fn zoned(wall: i128, offset: i16) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let minutes = offset.unsigned_abs();
    format!(
        "{} {sign}{:02}:{:02}",
        civil::timestamp_text(wall),
        minutes / 60,
        minutes % 60
    )
}

impl Typed {
    /// What `TYPEOF` answers.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Date(_) => "DATE",
            Self::Time(_) => "TIME",
            Self::Ntz(_) => "TIMESTAMP_NTZ",
            Self::Ltz(..) => "TIMESTAMP_LTZ",
            Self::Tz(..) => "TIMESTAMP_TZ",
            Self::Binary(_) => "BINARY",
        }
    }

    /// The value as a cast to `VARCHAR` gives it.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Date(days) => civil::date_text(*days),
            Self::Time(nanos) => as_text::time(i128::from(*nanos)),
            Self::Ntz(wall) => as_text::timestamp(i128::from(*wall)),
            Self::Ltz(instant, offset) => {
                let east = i128::from(*offset) * SECOND;
                ltz::format_ltz(i128::from(*instant) + east, east)
            }
            Self::Tz(instant, offset) => {
                ltz::format_ltz(at(*instant, *offset), i128::from(*offset) * 60 * SECOND)
            }
            Self::Binary(bytes) => civil::hex_text(bytes),
        }
    }

    /// The word that stands for the value in the engine's text.
    pub(super) fn stored(&self) -> String {
        match self {
            Self::Date(days) => format!("@d{days}"),
            Self::Time(nanos) => format!("@t{nanos}"),
            Self::Ntz(wall) => format!("@n{wall}"),
            Self::Ltz(instant, offset) => format!("@l{instant}/{offset}"),
            Self::Tz(instant, offset) => format!("@z{instant}/{offset}"),
            Self::Binary(bytes) => format!("@b{}", civil::hex_text(bytes)),
        }
    }

    /// The value of a word that [`Self::stored`] wrote.
    pub(super) fn read(word: &str) -> Option<Self> {
        let rest = word.strip_prefix('@')?;
        let (kind, rest) = rest.split_at_checked(1)?;
        let parts = rest.split_once('/');
        Some(match kind {
            "d" => Self::Date(rest.parse().ok()?),
            "t" => Self::Time(rest.parse().ok()?),
            "n" => Self::Ntz(rest.parse().ok()?),
            "l" => parts
                .and_then(|(at, east)| Some(Self::Ltz(at.parse().ok()?, east.parse().ok()?)))?,
            "z" => {
                parts.and_then(|(at, east)| Some(Self::Tz(at.parse().ok()?, east.parse().ok()?)))?
            }
            "b" => {
                let digits = rest.as_bytes().chunks(2);
                let byte = |pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok();
                Self::Binary(digits.map(byte).collect::<Option<_>>()?)
            }
            _ => return None,
        })
    }

    /// The value as text for a cast to `target`, which the engine then reads.
    /// `None` where Snowflake doesn't cast the one type to the other: only the
    /// timestamps are cast to each other.
    pub(super) fn cast(&self, target: &str, zone: Tz) -> Option<String> {
        Some(match (target, self) {
            ("DATE", Self::Date(_)) | ("BINARY", Self::Binary(_)) => self.text(),
            ("TIME", Self::Time(nanos)) => civil::time_text(*nanos),
            ("TIMESTAMP_NTZ", Self::Ntz(wall)) => civil::timestamp_text(i128::from(*wall)),
            ("TIMESTAMP_NTZ", Self::Tz(instant, offset)) => {
                civil::timestamp_text(at(*instant, *offset))
            }
            ("TIMESTAMP_NTZ", Self::Ltz(instant, _)) => {
                civil::timestamp_text(local(*instant, Some(&zone))?)
            }
            ("TIMESTAMP_LTZ" | "TIMESTAMP_TZ", Self::Ntz(wall)) => {
                let instant = i64::try_from(instant(i128::from(*wall), Some(&zone))?).ok()?;
                return Self::Ltz(instant, 0).cast(target, zone);
            }
            ("TIMESTAMP_LTZ", Self::Ltz(instant, _) | Self::Tz(instant, _)) => {
                zoned(i128::from(*instant), 0)
            }
            ("TIMESTAMP_TZ", Self::Tz(instant, offset)) => zoned(at(*instant, *offset), *offset),
            ("TIMESTAMP_TZ", Self::Ltz(instant, _)) => {
                // A `TIMESTAMP_TZ` has whole minutes.
                let offset = i16::try_from(offset(*instant, zone)? / 60).ok()?;
                zoned(at(*instant, offset), offset)
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn words_read_back() {
        for value in [
            Typed::Date(-719_162),
            Typed::Time(3_723_123_456_789),
            Typed::Ntz(-1),
            Typed::Ltz(1_709_168_523_500_000_000, -28_800),
            Typed::Tz(1_709_168_523_500_000_000, 330),
            Typed::Binary(vec![0, 255]),
            Typed::Binary(Vec::new()),
        ] {
            assert_eq!(Typed::read(&value.stored()), Some(value));
        }
        for bad in ["", "@", "@x1", "@d", "@z1", "@b0G", "d1"] {
            assert_eq!(Typed::read(bad), None, "{bad}");
        }
    }
}
