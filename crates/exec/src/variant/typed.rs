//! The values in a `VARIANT` that JSON has no form for: dates, times,
//! timestamps, binary and `UUID`s.
//!
//! Such a value keeps its type: `TYPEOF` names it, and a cast to another type
//! mostly fails (recorded 2026-12-25). In JSON it is printed as a string. The
//! text that the engine holds writes it as a word that starts with `@`, which
//! only [`super::json::read`] knows ([`Typed::stored`]).

use arrow::array::timezone::Tz;
use snowmock_core::civil;
use uuid::Uuid;

use crate::date_trunc::{instant, local};
use crate::{as_text, ltz};

const SECOND: i128 = 1_000_000_000;

/// The digits of the fraction that a time or timestamp was declared with, which
/// `FF` in an output format writes. It is no part of the value: two that differ
/// only in it are equal, as on Snowflake (recorded 2026-12-26, #579).
#[derive(Debug, Clone, Copy)]
pub struct Scale(pub u8);

impl Scale {
    /// The scale of a value that says nothing else.
    pub const FULL: Self = Self(9);
}

impl PartialEq for Scale {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for Scale {}

/// A value of a type that JSON doesn't have. Times are in nanoseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// A `DATE`: days since 1970.
    Date(i32),
    /// A `TIME`: since midnight.
    Time(i64, Scale),
    /// A `TIMESTAMP_NTZ`: the wall clock since 1970.
    Ntz(i128, Scale),
    /// A `TIMESTAMP_LTZ`: the instant, and the seconds east of UTC of the
    /// session that made the value, which is how it is printed. Some time zones
    /// had an offset with seconds before 1972.
    Ltz(i128, i32, Scale),
    /// A `TIMESTAMP_TZ`: the instant and its minutes east of UTC.
    Tz(i128, i16, Scale),
    /// A `BINARY`.
    Binary(Vec<u8>),
    /// A `UUID` (ADR 0019).
    Uuid([u8; 16]),
}

/// The wall clock of an instant at an offset in minutes.
fn at(instant: i128, offset: i16) -> i128 {
    instant + i128::from(offset) * 60 * SECOND
}

/// The seconds east of UTC of `zone` at an instant.
pub(crate) fn offset(instant: i128, zone: Tz) -> Option<i32> {
    let east = local(instant, Some(&zone))? - instant;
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
            Self::Time(..) => "TIME",
            Self::Ntz(..) => "TIMESTAMP_NTZ",
            Self::Ltz(..) => "TIMESTAMP_LTZ",
            Self::Tz(..) => "TIMESTAMP_TZ",
            Self::Binary(_) => "BINARY",
            Self::Uuid(_) => "UUID",
        }
    }

    /// The scale that `FF` writes.
    pub(crate) const fn scale(&self) -> u8 {
        match self {
            Self::Time(_, scale)
            | Self::Ntz(_, scale)
            | Self::Ltz(_, _, scale)
            | Self::Tz(_, _, scale) => scale.0,
            Self::Date(_) | Self::Binary(_) | Self::Uuid(_) => 0,
        }
    }

    /// The value as a cast to `VARCHAR` gives it.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Date(days) => civil::date_text(*days),
            Self::Time(nanos, _) => as_text::time(i128::from(*nanos)),
            Self::Ntz(wall, _) => as_text::timestamp(*wall),
            Self::Ltz(instant, offset, _) => {
                let east = i128::from(*offset) * SECOND;
                ltz::format_ltz(*instant + east, east)
            }
            Self::Tz(instant, offset, _) => {
                ltz::format_ltz(at(*instant, *offset), i128::from(*offset) * 60 * SECOND)
            }
            Self::Binary(bytes) => civil::hex_text(bytes),
            Self::Uuid(bytes) => Uuid::from_bytes(*bytes).hyphenated().to_string(),
        }
    }

    /// The word that stands for the value in the engine's text. A scale under
    /// 9 ends it, so words that were stored without one read as before.
    pub(super) fn stored(&self) -> String {
        let (mut word, scale) = match self {
            Self::Date(days) => (format!("@d{days}"), Scale::FULL),
            Self::Time(nanos, scale) => (format!("@t{nanos}"), *scale),
            Self::Ntz(wall, scale) => (format!("@n{wall}"), *scale),
            Self::Ltz(instant, offset, scale) => (format!("@l{instant}/{offset}"), *scale),
            Self::Tz(instant, offset, scale) => (format!("@z{instant}/{offset}"), *scale),
            Self::Binary(bytes) => (format!("@b{}", civil::hex_text(bytes)), Scale::FULL),
            Self::Uuid(bytes) => (
                format!("@u{}", Uuid::from_bytes(*bytes).simple()),
                Scale::FULL,
            ),
        };
        if scale.0 < 9 {
            word.push('~');
            word.push_str(&scale.0.to_string());
        }
        word
    }

    /// The value of a word that [`Self::stored`] wrote.
    pub(super) fn read(word: &str) -> Option<Self> {
        let rest = word.strip_prefix('@')?;
        let (kind, rest) = rest.split_at_checked(1)?;
        let (rest, scale) = match rest.split_once('~') {
            Some((rest, scale)) => (rest, Scale(scale.parse().ok()?)),
            None => (rest, Scale::FULL),
        };
        let parts = rest.split_once('/');
        Some(match kind {
            "d" => Self::Date(rest.parse().ok()?),
            "t" => Self::Time(rest.parse().ok()?, scale),
            "n" => Self::Ntz(rest.parse().ok()?, scale),
            "l" => parts.and_then(|(at, east)| {
                Some(Self::Ltz(at.parse().ok()?, east.parse().ok()?, scale))
            })?,
            "z" => parts.and_then(|(at, east)| {
                Some(Self::Tz(at.parse().ok()?, east.parse().ok()?, scale))
            })?,
            "b" => {
                let digits = rest.as_bytes().chunks(2);
                let byte = |pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok();
                Self::Binary(digits.map(byte).collect::<Option<_>>()?)
            }
            // Only the 32 digits that [`Self::stored`] writes.
            "u" if rest.len() == 32 => Self::Uuid(Uuid::try_parse(rest).ok()?.into_bytes()),
            _ => return None,
        })
    }

    /// The value as text for a cast to `target`, which the engine then reads.
    /// `None` where Snowflake doesn't cast the one type to the other: only the
    /// timestamps are cast to each other.
    pub(super) fn cast(&self, target: &str, zone: Tz) -> Option<String> {
        Some(match (target, self) {
            ("DATE", Self::Date(_)) | ("BINARY", Self::Binary(_)) => self.text(),
            ("TIME", Self::Time(nanos, _)) => civil::time_text(*nanos),
            ("TIMESTAMP_NTZ", Self::Ntz(wall, _)) => civil::timestamp_text(*wall),
            ("TIMESTAMP_NTZ", Self::Tz(instant, offset, _)) => {
                civil::timestamp_text(at(*instant, *offset))
            }
            ("TIMESTAMP_NTZ", Self::Ltz(instant, ..)) => {
                civil::timestamp_text(local(*instant, Some(&zone))?)
            }
            ("TIMESTAMP_LTZ" | "TIMESTAMP_TZ", Self::Ntz(wall, _)) => {
                let instant = instant(*wall, Some(&zone))?;
                return Self::Ltz(instant, 0, Scale::FULL).cast(target, zone);
            }
            ("TIMESTAMP_LTZ", Self::Ltz(instant, ..) | Self::Tz(instant, ..)) => zoned(*instant, 0),
            ("TIMESTAMP_TZ", Self::Tz(instant, offset, _)) => zoned(at(*instant, *offset), *offset),
            ("TIMESTAMP_TZ", Self::Ltz(instant, ..)) => {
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
            Typed::Time(3_723_123_456_789, Scale::FULL),
            Typed::Ntz(-1, Scale(3)),
            Typed::Ltz(1_709_168_523_500_000_000, -28_800, Scale(0)),
            Typed::Tz(1_709_168_523_500_000_000, 330, Scale::FULL),
            Typed::Ntz(253_402_214_400_000_000_001, Scale::FULL),
            Typed::Ltz(-62_135_596_800_000_000_000, 0, Scale(3)),
            Typed::Tz(253_402_214_400_000_000_000, -480, Scale::FULL),
            Typed::Binary(vec![0, 255]),
            Typed::Binary(Vec::new()),
            Typed::Uuid([0xF0; 16]),
        ] {
            assert_eq!(Typed::read(&value.stored()), Some(value));
        }
        for bad in [
            "",
            "@",
            "@x1",
            "@d",
            "@z1",
            "@b0G",
            "d1",
            "@u",
            "@u0190f3c2",
        ] {
            assert_eq!(Typed::read(bad), None, "{bad}");
        }
    }
}
