//! The types that `INFER_SCHEMA` gives the columns of CSV and JSON files. All
//! rules are recorded on Snowflake (2026-12-27, `docs/internals/stages.md`). A
//! value whose type isn't recorded is refused (`SNOWMOCK-0001`) rather than
//! guessed.

use std::fmt;

use snowmock_core::{SfError, SfResult};

use super::{CsvError, CsvFormat, JsonFormat};
use crate::variant::json::{self, Json, Number};

/// The type of a column, as far as `INFER_SCHEMA` tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `NUMBER`, with the digits before and after the point.
    Number {
        /// Digits before the point, at least one.
        integer: u8,
        /// Digits after it.
        scale: u8,
    },
    /// `REAL`.
    Real,
    /// `BOOLEAN`.
    Boolean,
    /// `DATE`.
    Date,
    /// `TIME`.
    Time,
    /// `TIMESTAMP_NTZ`.
    Timestamp,
    /// `OBJECT`.
    Object,
    /// `ARRAY`.
    Array,
    /// `TEXT`.
    Text,
}

/// The digits of a `NUMBER`.
const PRECISION: u8 = 38;

impl Kind {
    /// The type of a column that two files give the types `self` and `other`.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for numbers that need more than 38 digits together.
    pub fn of_two_files(self, other: Self) -> SfResult<Self> {
        match (self, other) {
            (
                Self::Number { integer, scale },
                Self::Number {
                    integer: i,
                    scale: s,
                },
            ) => number(integer.max(i), scale.max(s)),
            _ if self == other => Ok(self),
            _ => Ok(Self::Text),
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Number { integer, scale } => {
                return write!(f, "NUMBER({}, {scale})", integer.saturating_add(*scale));
            }
            Self::Real => "REAL",
            Self::Boolean => "BOOLEAN",
            Self::Date => "DATE",
            Self::Time => "TIME",
            Self::Timestamp => "TIMESTAMP_NTZ",
            Self::Object => "OBJECT",
            Self::Array => "ARRAY",
            Self::Text => "TEXT",
        };
        f.write_str(name)
    }
}

/// A column of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileColumn {
    /// Its name.
    pub name: String,
    /// Its type; `None` when it has no value.
    pub kind: Option<Kind>,
    /// Snowflake's `ORDER_ID`.
    pub order: usize,
}

fn number(integer: u8, scale: u8) -> SfResult<Kind> {
    if integer.saturating_add(scale) > PRECISION {
        return Err(SfError::not_supported(
            "INFER_SCHEMA of numbers that need more than 38 digits together",
        ));
    }
    Ok(Kind::Number { integer, scale })
}

fn unrecorded(value: &str) -> SfError {
    let shown: String = value.chars().take(40).collect();
    SfError::not_supported(format!(
        "INFER_SCHEMA of a value like '{shown}', whose type isn't recorded"
    ))
}

/// What one value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// A value of a type; `bit` is `0` or `1` as written, which a column of
    /// booleans takes too.
    Of { kind: Kind, bit: bool },
    /// A value whose type isn't recorded.
    Unrecorded,
}

const fn of(kind: Kind) -> Read {
    Read::Of { kind, bit: false }
}

/// The type of a column whose earlier values gave it `column`, after `value`.
/// The first value decides, and a later one that the type doesn't take makes
/// it `TEXT`. In a CSV file (`lenient`) a `REAL` takes numbers and a
/// `BOOLEAN` takes `0` and `1`; in a JSON file they don't.
fn add(column: Option<Kind>, value: Read, written: &str, lenient: bool) -> SfResult<Kind> {
    if column == Some(Kind::Text) {
        return Ok(Kind::Text);
    }
    let Read::Of { kind, bit } = value else {
        return Err(unrecorded(written));
    };
    let Some(column) = column else {
        return Ok(kind);
    };
    Ok(match (column, kind) {
        (
            Kind::Number { integer, scale },
            Kind::Number {
                integer: i,
                scale: s,
            },
        ) => number(integer.max(i), scale.max(s))?,
        (Kind::Real, Kind::Number { .. }) if lenient => Kind::Real,
        (Kind::Boolean, Kind::Number { .. }) if lenient && bit => Kind::Boolean,
        (Kind::Date, Kind::Timestamp) => Kind::Date,
        _ if column == kind => column,
        _ => Kind::Text,
    })
}

/// What a field of a CSV file is.
fn field(value: &str) -> Read {
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true" | "false" | "yes" | "no" | "t" | "f" | "y" | "n" | "on" | "off"
    ) {
        return of(Kind::Boolean);
    }
    let unsigned = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
    if matches!(unsigned, "nan" | "inf" | "infinity") {
        return of(Kind::Real);
    }
    // Snowflake calls `0x1A` a `REAL`, which snowmock doesn't read as one.
    if unsigned
        .strip_prefix("0x")
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Read::Unrecorded;
    }
    // Snowflake calls a lone point a `NUMBER`, which no cast reads here.
    if value == "." {
        return Read::Unrecorded;
    }
    if let Some(read) = decimal(value) {
        return read;
    }
    temporal(value).unwrap_or(of(Kind::Text))
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// A number as written: `[+-] digits [. digits] [e [+-] digits]`.
fn decimal(value: &str) -> Option<Read> {
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let part = |p: &str| p.is_empty() || digits(p);
    if !part(whole) || !part(fraction) || (whole.is_empty() && fraction.is_empty()) {
        return None;
    }
    let real = || {
        // One that no double holds is text.
        let finite = value.parse::<f64>().is_ok_and(f64::is_finite);
        of(if finite { Kind::Real } else { Kind::Text })
    };
    if let Some(exponent) = exponent {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        return digits(exponent).then(real);
    }
    let significant = whole.trim_start_matches('0').len();
    let zero = significant == 0 && fraction.bytes().all(|b| b == b'0');
    // A zero has no digits after the point, however many are written.
    let scale = if zero { 0 } else { fraction.len() };
    let integer = significant.max(1);
    let fits = u8::try_from(integer + scale)
        .ok()
        .filter(|precision| *precision <= PRECISION);
    let Some(precision) = fits else {
        return Some(real());
    };
    let scale = u8::try_from(scale).unwrap_or_default();
    Some(Read::Of {
        kind: Kind::Number {
            integer: precision - scale,
            scale,
        },
        bit: matches!(value, "0" | "1"),
    })
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// The words that can be part of a date, a time or a timestamp.
fn is_date_word(word: &str) -> bool {
    const WORDS: [&str; 22] = [
        "january",
        "february",
        "march",
        "april",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
        "mon",
        "tue",
        "wed",
        "thu",
        "fri",
        "sat",
        "sun",
        "am",
        "pm",
        "t",
        "z",
    ];
    let word = word.to_ascii_lowercase();
    MONTHS.contains(&word.as_str())
        || WORDS.contains(&word.as_str())
        || word.ends_with("day")
        || matches!(word.as_str(), "utc" | "gmt")
}

/// What a text is if it is, or could be, a date, a time or a timestamp;
/// `None` if it is none.
fn temporal(value: &str) -> Option<Read> {
    // White space around a value or a control character makes it text.
    if value.trim() != value || value.chars().any(char::is_control) {
        return None;
    }
    if !value.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut words = value
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .peekable();
    let lettered = words.peek().is_some();
    if !words.all(is_date_word) {
        return None;
    }
    if let Some(read) = dated(value) {
        return Some(read);
    }
    if let Some((time, rest)) = clock(value, 2) {
        let afternoon = matches!(rest, " AM" | " PM");
        if afternoon && !(1..=12).contains(&time.hour) {
            return Some(Read::Unrecorded);
        }
        // An offset is recorded behind seconds alone.
        if rest.is_empty() || afternoon || (time.parts == 3 && offset(rest, true)) {
            return Some(if time.in_range() {
                of(Kind::Time)
            } else {
                of(Kind::Text)
            });
        }
        return Some(Read::Unrecorded);
    }
    // `T12:00:00` is text.
    if let Some((_, "")) = value.strip_prefix('T').and_then(|v| clock(v, 2)) {
        return Some(of(Kind::Text));
    }
    // A year of 0, or of five digits, is a date there and has no recording.
    let parts: Vec<&str> = value
        .strip_prefix('-')
        .unwrap_or(value)
        .split('-')
        .collect();
    let year_first = parts.len() == 3 && parts.iter().all(|p| digits(p)) && parts[0].len() >= 4;
    // What is left with a letter or a colon may be a form that Snowflake
    // reads; digits with other marks are not.
    (year_first || lettered || value.contains(':')).then_some(Read::Unrecorded)
}

/// The number that `text` starts with, of `least` to `most` digits, and the rest.
fn leading(text: &str, least: usize, most: usize) -> Option<(u32, usize, &str)> {
    let length = text.bytes().take_while(u8::is_ascii_digit).count();
    if !(least..=most).contains(&length) {
        return None;
    }
    let number = text.get(..length)?.parse().ok()?;
    Some((number, length, text.get(length..)?))
}

/// How a date is written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `2026-01-02`
    Iso,
    /// `01/02/2026`
    Slashed,
    /// `02-Jan-2026`
    Named,
}

/// How many days the month has; none for a month that doesn't exist.
const fn days_in(year: u32, month: u32) -> u32 {
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

/// The date that `value` starts with: its form, its year, whether there is such a day,
/// whether the year has two digits, and what follows.
fn date(value: &str) -> Option<(Form, u32, bool, bool, &str)> {
    // The year of the last two forms, and how many digits it has.
    fn year(text: &str) -> Option<(u32, usize, &str)> {
        leading(text, 2, 4).filter(|(_, length, _)| *length != 3)
    }
    let (first, length, rest) = leading(value, 1, 4)?;
    let (form, y, month, day, short, rest) = if length == 4 {
        let (month, _, rest) = leading(rest.strip_prefix('-')?, 1, 2)?;
        let (day, _, rest) = leading(rest.strip_prefix('-')?, 1, 2)?;
        (Form::Iso, first, month, day, false, rest)
    } else if length > 2 {
        return None;
    } else if let Some(rest) = rest.strip_prefix('/') {
        let (day, _, rest) = leading(rest, 1, 2)?;
        let (y, length, rest) = year(rest.strip_prefix('/')?)?;
        (Form::Slashed, y, first, day, length == 2, rest)
    } else {
        let rest = rest.strip_prefix('-')?;
        let name = rest.get(..3)?.to_ascii_lowercase();
        let month = u32::try_from(MONTHS.iter().position(|m| *m == name)? + 1).ok()?;
        let (y, length, rest) = year(rest.get(3..)?.strip_prefix('-')?)?;
        (Form::Named, y, month, first, length == 2, rest)
    };
    let y = if short { 2000 + y } else { y };
    let real = day >= 1 && day <= days_in(y, month);
    Some((form, y, real, short, rest))
}

/// What a text that starts with a date is.
fn dated(value: &str) -> Option<Read> {
    let (form, year, real, short, rest) = date(value)?;
    // There is no recording of a year 0.
    if year == 0 {
        return Some(Read::Unrecorded);
    }
    if rest.is_empty() {
        return Some(of(if real { Kind::Date } else { Kind::Text }));
    }
    let after = rest.strip_prefix(['T', ' '])?;
    let t = rest.starts_with('T');
    // An hour alone is a time of day here.
    let Some((time, zone)) = clock(after, 1) else {
        return Some(Read::Unrecorded);
    };
    let found = match form {
        // Recorded as text: `02-Jan-2026 12:34:56`, and a `PM` after a date.
        Form::Named => of(Kind::Text),
        Form::Iso if matches!(zone, " AM" | " PM") => of(Kind::Text),
        _ if !real || !time.in_range() => Read::Unrecorded,
        // Recorded with seconds and without a fraction or an offset.
        Form::Slashed if !t && !short && zone.is_empty() && time.parts == 3 && !time.fraction => {
            of(Kind::Timestamp)
        }
        // A `Z` or an offset is recorded behind seconds alone.
        Form::Iso if !zone.is_empty() && time.parts < 3 => Read::Unrecorded,
        Form::Iso if zone.is_empty() || zone == "Z" => of(Kind::Timestamp),
        Form::Iso if t && (zone == " Z" || offset(zone, true)) => of(Kind::Timestamp),
        // `+09` and `-0800` right after the time of the `T` form are text.
        Form::Iso if t && offset(zone, false) => of(Kind::Text),
        Form::Iso
            if !t
                && zone
                    .strip_prefix(' ')
                    .is_some_and(|z| offset(z, true) || offset(z, false)) =>
        {
            of(Kind::Timestamp)
        }
        Form::Slashed | Form::Iso => Read::Unrecorded,
    };
    Some(found)
}

/// Whether `zone` is an offset: `+09:00` with a colon, else `+09` or `+0900`.
fn offset(zone: &str, colon: bool) -> bool {
    let Some(rest) = zone.strip_prefix(['+', '-']) else {
        return false;
    };
    if colon {
        rest.split_once(':')
            .is_some_and(|(h, m)| h.len() == 2 && m.len() == 2 && digits(h) && digits(m))
    } else {
        matches!(rest.len(), 2 | 4) && digits(rest)
    }
}

/// A time of day as written.
struct Clock {
    hour: u32,
    minute: u32,
    second: u32,
    /// How many of them are written.
    parts: usize,
    /// Whether the seconds have a fraction.
    fraction: bool,
}

impl Clock {
    const fn in_range(&self) -> bool {
        self.hour < 24 && self.minute < 60 && self.second < 60
    }
}

/// The time of day that `text` starts with, of at least `least` parts (`H`,
/// `H:M`, `H:M:S[.f]`), and what follows.
fn clock(text: &str, least: usize) -> Option<(Clock, &str)> {
    let (hour, _, mut rest) = leading(text, 1, 2)?;
    let mut time = Clock {
        hour,
        minute: 0,
        second: 0,
        parts: 1,
        fraction: false,
    };
    if let Some((minute, _, after)) = rest.strip_prefix(':').and_then(|r| leading(r, 1, 2)) {
        (time.minute, time.parts, rest) = (minute, 2, after);
        if let Some((second, _, after)) = rest.strip_prefix(':').and_then(|r| leading(r, 1, 2)) {
            (time.second, time.parts, rest) = (second, 3, after);
            if let Some(fraction) = rest.strip_prefix('.') {
                let length = fraction.bytes().take_while(u8::is_ascii_digit).count();
                if length > 0 {
                    (time.fraction, rest) = (true, fraction.get(length..)?);
                }
            }
        }
    }
    (time.parts >= least).then_some((time, rest))
}

/// The columns of a CSV file: named by its header with `PARSE_HEADER`, else
/// `c1`, `c2`, …
///
/// # Errors
/// `SNOWMOCK-0001` for a header or records that Snowflake refuses or that
/// aren't recorded, and for a value whose type isn't recorded.
pub fn csv(text: &str, format: &CsvFormat) -> SfResult<Vec<FileColumn>> {
    let parsed = super::csv(text, format, 0).map_err(|e| match e {
        CsvError::Problem(p) => SfError::not_supported(format!(
            "INFER_SCHEMA from a CSV file that can't be read ({})",
            p.message
        )),
        CsvError::Other(e) => e,
    })?;
    let names = if let Some(names) = parsed.header {
        let mut seen = std::collections::BTreeSet::new();
        if names.iter().any(|n| n.is_empty() || !seen.insert(n)) {
            return Err(SfError::not_supported(
                "INFER_SCHEMA from a CSV header with an empty name or one name twice",
            ));
        }
        // A header alone has no columns.
        if parsed.records.is_empty() {
            return Ok(Vec::new());
        }
        names
    } else {
        let count = parsed.records.first().map_or(0, |r| r.fields.len());
        (1..=count).map(|n| format!("c{n}")).collect()
    };
    let mut kinds: Vec<Option<Kind>> = vec![None; names.len()];
    for record in &parsed.records {
        if record.fields.len() != names.len() {
            return Err(SfError::not_supported(
                "INFER_SCHEMA from a CSV file whose records have different numbers of fields",
            ));
        }
        for (kind, value) in kinds.iter_mut().zip(&record.fields) {
            if let Some(value) = value {
                *kind = Some(add(*kind, field(value), value, true)?);
            }
        }
    }
    Ok(names
        .into_iter()
        .zip(kinds)
        .enumerate()
        .map(|(order, (name, kind))| FileColumn { name, kind, order })
        .collect())
}

/// What a value of a JSON record is; `None` for `null`.
fn member(value: &Json) -> Option<(Read, &str)> {
    let read = match value {
        Json::Null => return None,
        Json::Bool(_) => of(Kind::Boolean),
        Json::Number(Number::Double(_)) => of(Kind::Real),
        Json::Number(Number::Fixed { unscaled, scale }) => {
            let length = unscaled.unsigned_abs().to_string().len();
            let scale = *scale;
            let integer = u8::try_from(length)
                .unwrap_or(u8::MAX)
                .saturating_sub(scale)
                .max(1);
            if integer.saturating_add(scale) > PRECISION {
                Read::Unrecorded
            } else {
                of(Kind::Number { integer, scale })
            }
        }
        Json::String(text) => temporal(text).unwrap_or(of(Kind::Text)),
        Json::Object(_) => of(Kind::Object),
        Json::Array(_) => of(Kind::Array),
        Json::Undefined | Json::Typed(_) => Read::Unrecorded,
    };
    let shown = match value {
        Json::String(text) => text,
        _ => "a number",
    };
    Some((read, shown))
}

/// The columns of a JSON file: the attributes of its records, which have to be
/// objects. Snowflake's `ORDER_ID` of one is its place among the sorted names
/// of the first record that has it.
///
/// # Errors
/// `SNOWMOCK-0001` for a file that Snowflake refuses, and for a value whose
/// type isn't recorded.
pub fn json(text: &str, format: JsonFormat) -> SfResult<Vec<FileColumn>> {
    if format.strip_null_values {
        return Err(SfError::not_supported(
            "INFER_SCHEMA with STRIP_NULL_VALUES = TRUE",
        ));
    }
    let records = json::records_as_written(text, format.duplicates(), format.strip_outer_array)
        .map_err(|e| {
            SfError::not_supported(format!(
                "INFER_SCHEMA from a file that can't be read as JSON ({})",
                e.broken.reason
            ))
        })?;
    let mut columns: Vec<FileColumn> = Vec::new();
    let mut places = std::collections::HashMap::new();
    for record in &records {
        let Json::Object(pairs) = record else {
            return Err(SfError::not_supported(
                "INFER_SCHEMA from JSON records that are not objects",
            ));
        };
        for (order, (name, value)) in pairs.iter().enumerate() {
            let at = *places.entry(name.as_str()).or_insert_with(|| {
                columns.push(FileColumn {
                    name: name.clone(),
                    kind: None,
                    order,
                });
                columns.len() - 1
            });
            let column = &mut columns[at];
            if let Some((read, shown)) = member(value) {
                column.kind = Some(add(column.kind, read, shown, false)?);
            }
        }
    }
    Ok(columns)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
