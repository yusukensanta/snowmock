//! How a string without a format is read as a `DATE`, a `TIME` or a timestamp.
//!
//! Snowflake reads a fixed set of formats, one of which must fit the whole text. The sets here were worked out from some 270 texts recorded on Snowflake
//! 10.44 on 2026-12-25 (#428), and the tests hold those recordings.
//!
//! - A whole number counts from 1970: seconds below 31536000000 in size, then
//!   milliseconds, microseconds and nanoseconds, each up to 1000 times more.
//! - A `DATE` is read from everything a timestamp is read from, and drops the
//!   time and the offset. It may also have a year of more than four digits, or
//!   before the year 0.
//! - A two-digit year is a year of the first century: `12/25/26` is in 0026.

use std::sync::{Arc, LazyLock};

use arrow::array::{ArrayRef, AsArray, StringArray};
use arrow::compute::cast;
use arrow::datatypes::{DataType, TimeUnit};
use datafusion::error::{DataFusionError, Result};
use snowmock_core::SfError;

use crate::cast::not_recognized;
use crate::date_trunc::{civil_from_days, days_from_civil};
use crate::formats::{Format, Moment};
use crate::instants::{LAST_DAY, fits, is_ltz, is_ntz_or_ltz};
use crate::session_formats::OWN_TEXT;

const DAY: i128 = 86_400_000_000_000;
const SECOND: i128 = 1_000_000_000;

/// Formats to try in turn.
struct Formats(LazyLock<Vec<Format>>);

macro_rules! formats {
    ($($format:literal),+ $(,)?) => {
        Formats(LazyLock::new(|| vec![$(Format::new($format)),+]))
    };
}

impl Formats {
    fn read(&self, text: &str) -> Option<Moment> {
        self.0.iter().find_map(|format| format.parse(text))
    }

    /// The same for offsets that must have a sign or be `Z`.
    fn read_signed(&self, text: &str) -> Option<Moment> {
        let mut read = self.0.iter().filter_map(|format| format.parse(text));
        read.find(|moment| !moment.bare)
    }
}

static DAY_ONLY: Formats = formats!["YYYY-MM-DD"];
static SPACED: Formats = formats![
    "YYYY-MM-DD HH24:MI:SS.FF",
    "YYYY-MM-DD HH24:MI",
    "YYYY-MM-DD HH24",
];
static SPACED_OFFSET: Formats = formats![
    "YYYY-MM-DD HH24:MI:SS.FF TZH:TZM",
    "YYYY-MM-DD HH24:MI:SS.FF TZHTZM",
];
static SPACED_SIGNED: Formats =
    formats!["YYYY-MM-DD HH24:MI:SS.FF TZH", "YYYY-MM-DD HH24:MI TZH:TZM",];
static WITH_T: Formats = formats![
    "YYYY-MM-DDTHH24:MI:SS.FF",
    "YYYY-MM-DDTHH24:MI",
    "YYYY-MM-DDTHH24",
];
static WITH_T_SIGNED: Formats = formats![
    "YYYY-MM-DDTHH24:MI:SS.FF TZH:TZM",
    "YYYY-MM-DDTHH24:MI TZH:TZM",
];
static SLASHES: Formats = formats!["MM/DD/YYYY", "MM/DD/YYYY HH24:MI:SS"];
static MONTH_NAME: Formats = formats!["DD-MON-YYYY"];
static DAY_NAME: Formats = formats![
    "DY, DD MON YYYY HH24:MI:SS.FF",
    "DY, DD MON YYYY HH24:MI:SS.FF TZHTZM",
    "DY, DD MON YYYY HH12:MI:SS.FF AM",
    "DY, DD MON YYYY HH12:MI:SS.FF AM TZHTZM",
    "DY MON DD HH24:MI:SS TZHTZM YYYY",
];
static TIMES: Formats = formats!["HH24:MI:SS.FF", "HH24:MI", "HH12:MI:SS.FF AM", "HH12:MI AM",];
static TIMES_SIGNED: Formats = formats!["HH24:MI:SS.FF TZH:TZM"];

/// A date and time. The start of the text tells which formats can fit, so that
/// a large column isn't tried against all of them.
fn moment(text: &str) -> Option<Moment> {
    let letter = |text: &str| text.starts_with(|c: char| c.is_ascii_alphabetic());
    if letter(text) {
        return DAY_NAME.read(text);
    }
    let (_, rest) = match text.find(['-', '/']) {
        Some(at) if text[at..].starts_with('/') => return SLASHES.read(text),
        Some(at) => text.split_at(at + 1),
        None => return None,
    };
    if letter(rest) {
        return MONTH_NAME.read(text);
    }
    let (_, day) = rest.split_once('-')?;
    let day = day.trim_start();
    let after = day.trim_start_matches(|c: char| c.is_ascii_digit());
    if after.is_empty() {
        DAY_ONLY.read(text)
    } else {
        // Only an offset has these after the date.
        let signed = after.contains(['Z', '+', '-']);
        match (after.starts_with('T'), signed) {
            (true, true) => WITH_T_SIGNED.read_signed(text),
            (true, false) => WITH_T.read(text),
            (false, true) => {
                let read = SPACED_OFFSET.read(text);
                read.or_else(|| SPACED_SIGNED.read_signed(text))
            }
            (false, false) => SPACED.read(text).or_else(|| SPACED_OFFSET.read(text)),
        }
    }
}

/// `text` without the spaces around it and snowmock's own mark.
fn own(text: &str) -> &str {
    text.strip_prefix(OWN_TEXT).unwrap_or(text).trim()
}

/// The nanoseconds since 1970 that a whole number stands for.
fn number(text: &str) -> Option<i128> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: i128 = text.parse().ok()?;
    let unit = match number.unsigned_abs() {
        0..31_536_000_000 => SECOND,
        31_536_000_000..31_536_000_000_000 => 1_000_000,
        31_536_000_000_000..31_536_000_000_000_000 => 1_000,
        _ => 1,
    };
    let nanos = number.checked_mul(unit)?;
    // The seconds have 64 bits.
    i64::try_from(nanos / SECOND).ok().map(|_| nanos)
}

/// The wall clock of a timestamp in nanoseconds since 1970, and the minutes
/// east of UTC if the text names an offset. A number is an instant in UTC.
pub(crate) fn timestamp(text: &str) -> Option<(i128, Option<i32>)> {
    if let Some(read) = text.strip_prefix(OWN_TEXT).and_then(any_year) {
        return Some(read);
    }
    let text = own(text);
    if let Some(nanos) = number(text) {
        return Some((nanos, Some(0)));
    }
    let moment = moment(text)?;
    let nanos = i128::from(moment.days) * DAY + i128::from(moment.nanos);
    Some((nanos, moment.offset))
}

/// Whether a text of a timestamp has a year that only [`any_year`] reads.
pub(crate) fn has_far_year(text: &str) -> bool {
    text.starts_with('-') || text.find('-').is_some_and(|at| at > 4)
}

/// [`timestamp`] of a text that snowmock wrote with a year that isn't one of 0 to 9999, as a
/// result can have. The calendar repeats after 400 years, so it is read in one of 2000 to
/// 2399.
fn any_year(text: &str) -> Option<(i128, Option<i32>)> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (year, rest) = text.split_at(text.len() - digits.len() + digits.find('-')?);
    let year: i64 = year.parse().ok()?;
    // Far more than a timestamp has, and few enough to compute with.
    if (0..=9999).contains(&year) || year.unsigned_abs() > 1_000_000 {
        return None;
    }
    let moment = moment(&format!("{:04}{rest}", 2000 + year.rem_euclid(400)))?;
    let days = moment.days + (year.div_euclid(400) - 5) * 146_097;
    let nanos = i128::from(days) * DAY + i128::from(moment.nanos);
    Some((nanos, moment.offset))
}

/// The days since 1970 of a `DATE`.
pub(crate) fn date(text: &str) -> Option<i64> {
    let text = own(text);
    if let Some(nanos) = number(text) {
        // Cut to seconds toward 1970 first, as recorded.
        return i64::try_from((nanos / SECOND * SECOND).div_euclid(DAY)).ok();
    }
    moment(text)
        .map(|moment| moment.days)
        .or_else(|| far_date(text))
}

/// A date in a year that isn't between 0 and 9999.
fn far_date(text: &str) -> Option<i64> {
    let (before, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (year, month_and_day) = rest.split_once('-')?;
    let far = before || year.len() > 4;
    if !far || year.len() > 7 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // In 2000, a leap year as every fourth of the others.
    let year = year.parse::<i64>().ok()? * if before { -1 } else { 1 };
    let moment = Format::new("YYYY-MM-DD").parse(&format!("2000-{month_and_day}"))?;
    let (_, month, day) = civil_from_days(moment.days);
    let days = days_from_civil(year, month, day);
    (civil_from_days(days) == (year, month, day)).then_some(days)
}

/// The nanoseconds since midnight of a `TIME`.
pub(crate) fn time(text: &str) -> Option<i64> {
    let text = own(text);
    if let Some(nanos) = number(text) {
        return i64::try_from(nanos.rem_euclid(DAY)).ok();
    }
    let read = TIMES.read(text);
    let read = read.or_else(|| TIMES_SIGNED.read_signed(text))?;
    Some(read.nanos)
}

/// Whether a text is read by this module as a value of type `to`.
pub(crate) fn reads(to: &DataType) -> bool {
    matches!(
        to,
        DataType::Date32 | DataType::Time64(TimeUnit::Nanosecond)
    ) || is_ntz_or_ltz(to)
}

/// The timestamps in 64 bits: those of the engine, of a file and of a `VARIANT`.
pub(crate) const RANGE: &str = "outside 1677-09-21 to 2262-04-11";

/// The timestamps that there are ([`crate::instants::LAST_DAY`]).
const YEARS: &str = "more than 246,000 years from 1970";

/// A timestamp that Snowflake has and the engine doesn't. `text` is how it was
/// written, where that is known.
pub(crate) fn far_timestamp(text: Option<&str>) -> SfError {
    SfError::not_supported(match text {
        Some(text) => {
            let text = text.strip_prefix(OWN_TEXT).unwrap_or(text);
            format!("the timestamp '{text}', {YEARS},")
        }
        None => format!("a timestamp {YEARS}"),
    })
}

/// A timestamp that needs more than 64 bits where there are no more.
pub(crate) fn wide_timestamp(place: &str) -> SfError {
    SfError::not_supported(format!("a timestamp {RANGE} {place}"))
}

/// Whether `error` is [`far_timestamp`] or [`wide_timestamp`].
#[must_use]
pub fn is_far_timestamp(error: &SfError) -> bool {
    error.code.starts_with("SNOWMOCK")
        && [YEARS, RANGE]
            .iter()
            .any(|range| error.message.contains(range))
}

/// `texts` in the form in which the engine's casts to `to` read them: a
/// timestamp without a zone keeps its wall clock, and one with a zone is an
/// instant in UTC if the text names an offset. A text that is no such value is
/// NULL if `safe`, and an error otherwise.
pub(crate) fn readable(texts: &ArrayRef, to: &DataType, safe: bool) -> Result<ArrayRef> {
    let utf8 = cast(texts, &DataType::Utf8)?;
    let out = utf8
        .as_string::<i32>()
        .iter()
        .map(|text| match text.map(|text| engine_text(text, to)) {
            Some(Err(_)) if safe => Ok(None),
            read => read.transpose(),
        })
        .collect::<Result<StringArray, SfError>>()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(cast(&(Arc::new(out) as ArrayRef), texts.data_type())?)
}

fn engine_text(text: &str, to: &DataType) -> Result<String, SfError> {
    let clock = |nanos: i128| {
        let seconds = nanos / SECOND;
        let (hours, minutes) = (seconds / 3_600, seconds / 60 % 60);
        let (seconds, nanos) = (seconds % 60, nanos % SECOND);
        format!("{hours:02}:{minutes:02}:{seconds:02}.{nanos:09}")
    };
    let day = |days: i64| {
        let (year, month, day) = civil_from_days(days);
        // The sign that ISO 8601 asks for there.
        let sign = match year {
            ..0 => "-",
            0..=9999 => "",
            _ => "+",
        };
        format!("{sign}{:04}-{month:02}-{day:02}", year.abs())
    };
    match to {
        DataType::Date32 => {
            let days = date(text).ok_or_else(|| not_recognized("100040", "Date", text))?;
            if !(-LAST_DAY..=LAST_DAY).contains(&days) {
                return Err(SfError::not_supported("a date this far from 1970"));
            }
            Ok(day(days))
        }
        DataType::Time64(_) => time(text)
            .map(|nanos| clock(nanos.into()))
            .ok_or_else(|| not_recognized("100108", "Time", text)),
        _ => {
            let (wall, offset) =
                timestamp(text).ok_or_else(|| not_recognized("100035", "Timestamp", text))?;
            let zoned = is_ltz(to);
            let (nanos, zone) = match offset {
                Some(minutes) if zoned => (wall - i128::from(minutes) * 60 * SECOND, "Z"),
                _ => (wall, ""),
            };
            if !fits(nanos) {
                return Err(far_timestamp(Some(text)));
            }
            let days = i64::try_from(nanos.div_euclid(DAY)).unwrap_or(0);
            Ok(format!(
                "{} {}{zone}",
                day(days),
                clock(nanos.rem_euclid(DAY))
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// What a text is as a `DATE`, a `TIMESTAMP_TZ` and a `TIME`, recorded on
    /// Snowflake 10.44 on 2026-12-25 (#428); `-` where it is none. A timestamp
    /// that names no offset is shown without one.
    const RECORDED: &str = include_str!("detect_recorded.txt");

    fn day(days: i64) -> String {
        let (year, month, day) = civil_from_days(days);
        if year < 0 {
            return format!("{year}-{month:02}-{day:02}");
        }
        format!("{year:04}-{month:02}-{day:02}")
    }

    fn clock(nanos: i128) -> String {
        let seconds = nanos / SECOND;
        let text = format!(
            "{:02}:{:02}:{:02}.{:09}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60,
            nanos % SECOND
        );
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }

    #[test]
    fn texts_are_read_as_recorded() {
        let mut wrong = Vec::new();
        let mut cases = 0;
        for line in RECORDED.lines().filter(|line| !line.starts_with('#')) {
            let (text, want) = line.split_once(" => ").unwrap();
            let text = text.strip_prefix('\'').unwrap().strip_suffix('\'').unwrap();
            let text = text.replace("\\t", "\t").replace("\\n", "\n");
            let none = || "-".to_string();
            let stamp = timestamp(&text).map_or_else(none, |(nanos, offset)| {
                let days = i64::try_from(nanos.div_euclid(DAY)).unwrap();
                let time = clock(nanos.rem_euclid(DAY));
                let offset = match offset {
                    None => String::new(),
                    Some(0) => " Z".into(),
                    Some(m) => {
                        let sign = if m < 0 { '-' } else { '+' };
                        format!(" {sign}{:02}{:02}", m.abs() / 60, m.abs() % 60)
                    }
                };
                format!("{} {time}{offset}", day(days))
            });
            let got = [
                date(&text).map_or_else(none, day),
                stamp,
                time(&text).map_or_else(none, |nanos| clock(nanos.into())),
            ]
            .join(" | ");
            cases += 1;
            if got != want {
                wrong.push(format!("{text:?}: {got}, not {want}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        assert!(cases > 200, "{cases}");
    }
}
