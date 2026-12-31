//! A column of a Parquet file that goes to a typed column is converted as a
//! `VARIANT` value of it is (recorded 2026-12-26). `COPY` gives the column a
//! text, so this makes the text that the column's cast reads as that.

use arrow::array::timezone::Tz;
use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, Field};
use snowmock_core::{SfError, SfResult, SfType, civil};

use super::{Columns, one_type};
use crate::instants::{self, is_ntz_or_ltz, is_temporal, ntz_type};
use crate::session_formats::{OWN_TEXT, SessionFormats};
use crate::sized::Encoding;
use crate::typing::IsBytes;
use crate::variant::json::Json;
use crate::{as_text, detect, format_funcs, ltz, uuid_type};

/// How `COPY` converts the values of a Parquet file.
#[derive(Debug, Clone, Copy)]
pub struct CellFormat<'a> {
    /// The session's input and output formats.
    pub formats: &'a SessionFormats,
    /// The session's time zone.
    pub zone: &'a str,
    /// `USE_LOGICAL_TYPE = TRUE`.
    pub logical_types: bool,
}

/// Before a value that its column has to refuse. Then come the value and the
/// name of the column's type, each closed by U+0002.
const REFUSED: &str = "\u{2}refused\u{2}";

/// `100071` for an error about a text of [`Columns::cells`] that its column
/// had to refuse; any other error as it is. Snowflake converts a column of a
/// Parquet file as a `VARIANT` value (recorded 2026-12-26).
#[must_use]
pub fn refused_cell(error: SfError) -> SfError {
    let Some((_, rest)) = error.message.split_once(REFUSED) else {
        return error;
    };
    let mut parts = rest.split('\u{2}');
    let (Some(shown), Some(to), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return error;
    };
    let message = format!("Failed to cast variant value {shown} to {to}");
    SfError::new("100071", "22000", message)
}

/// The name of a column type in `100071`; `None` for a type that takes text.
fn variant_target(to: SfType) -> Option<&'static str> {
    Some(match to {
        SfType::Boolean => "BOOLEAN",
        SfType::Date => "DATE",
        SfType::Time { .. } => "TIME",
        SfType::TimestampNtz { .. } => "TIMESTAMP_NTZ",
        SfType::TimestampLtz { .. } => "TIMESTAMP_LTZ",
        SfType::TimestampTz { .. } => "TIMESTAMP_TZ",
        SfType::Binary { .. } => "BINARY",
        _ => return None,
    })
}

/// Whether Snowflake converts no `VARIANT` value of the file's type `from`
/// to `to`.
fn never_converts(from: &DataType, to: SfType) -> bool {
    let number = from.is_integer() || from.is_floating() || from.is_decimal();
    let date = matches!(from, DataType::Date32 | DataType::Date64);
    match to {
        SfType::Boolean | SfType::Time { .. } => number,
        SfType::Date => number || is_ntz_or_ltz(from),
        SfType::Binary { .. } => number || matches!(from, DataType::Boolean),
        SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. } => {
            date
        }
        _ => false,
    }
}

/// The largest whole number that is seconds since 1970 as a timestamp for
/// certain; the engine reads a larger one as milliseconds or finer.
const SECONDS: i128 = 31_536_000_000;

impl Columns {
    /// The values of the column at `at` for a target column of type `to`. A
    /// column that goes to a typed column is converted as a `VARIANT` value of
    /// it is, not as a string (recorded 2026-12-26): a value that has no such
    /// conversion becomes a text that the column refuses ([`refused_cell`]).
    /// A date, time or timestamp of the file isn't text that the input formats
    /// read, and becomes text in the output formats (recorded 2026-12-26).
    ///
    /// # Errors
    /// `SNOWMOCK-0001` for a value that an output format can't write, and for
    /// a number that isn't seconds as a timestamp for certain: a large one, or
    /// one that is no number.
    pub fn cells(
        &self,
        at: usize,
        to: SfType,
        format: CellFormat<'_>,
    ) -> SfResult<Vec<Option<String>>> {
        let CellFormat {
            formats,
            zone,
            logical_types,
        } = format;
        let from = &self.types[at];
        // A decimal of a `VARIANT` has no zeros at its end.
        let trimmed: Vec<Option<String>>;
        let values = if from.is_decimal() {
            trimmed = self.values[at]
                .iter()
                .map(|v| v.as_deref().map(without_zeros))
                .collect();
            &trimmed
        } else {
            &self.values[at]
        };
        let own = |text: &String| format!("{OWN_TEXT}{text}");
        // A boolean is 1 or 0 as a number.
        if matches!(from, DataType::Boolean) && matches!(to, SfType::Number { .. } | SfType::Float)
        {
            let number = |v: &String| u8::from(v == "true").to_string();
            return Ok(values.iter().map(|v| v.as_ref().map(number)).collect());
        }
        if never_converts(from, to)
            && let Some(target) = variant_target(to)
        {
            let texts = refused(from, values, target);
            // Any text is bytes in this format, so no column would refuse one.
            if matches!(formats.binary_input(), Some(Encoding::Utf8))
                && matches!(to, SfType::Binary { .. })
                && let Some(text) = texts.iter().flatten().next()
            {
                let error = SfError::new("100071", "22000", text.clone());
                return Err(refused_cell(error));
            }
            return Ok(texts);
        }
        if to == SfType::Uuid {
            return self.uuids(at, values);
        }
        if let Some(texts) = self.refused_bytes(at, to) {
            return Ok(texts);
        }
        let timestamp = matches!(
            to,
            SfType::TimestampNtz { .. } | SfType::TimestampLtz { .. } | SfType::TimestampTz { .. }
        );
        // Also decimals: whole numbers of a file that Snowflake wrote are those.
        if timestamp && (from.is_integer() || from.is_floating() || from.is_decimal()) {
            let texts = self.seconds(at, values, to, (zone, logical_types))?;
            return Ok(own_texts(texts, formats.reads()));
        }
        // Not as text: in an hour that the clocks skip, a string is another instant than
        // the timestamp that it shows.
        if is_ntz_or_ltz(from) {
            match to {
                SfType::TimestampTz { .. } => return self.zoned(at, zone, ltz::tz_texts),
                SfType::TimestampLtz { .. } => return self.zoned(at, zone, ltz::ltz_texts),
                _ => {}
            }
        }
        if self.bytes[at] && matches!(to, SfType::Binary { .. }) && formats.reads_binary() {
            return Ok(values.iter().map(|v| v.as_ref().map(own)).collect());
        }
        let text = matches!(to, SfType::Varchar { .. });
        if text && from.is_floating() {
            let float = |v: &String| v.parse().map_or_else(|_| v.clone(), as_text::float);
            return Ok(values.iter().map(|v| v.as_ref().map(float)).collect());
        }
        let Some(first) = self.moments[at].first() else {
            return Ok(values.clone());
        };
        let reads = match to {
            SfType::Varchar { .. } => false,
            SfType::Date
            | SfType::Time { .. }
            | SfType::TimestampNtz { .. }
            | SfType::TimestampLtz { .. }
            | SfType::TimestampTz { .. } => formats.reads(),
            _ => return Ok(values.clone()),
        };
        let name = &self.names[at];
        let (typed, in_utc) = one_type("", name, first)?;
        // With the logical types one in UTC is a `TIMESTAMP_LTZ`: any other
        // column gets its time in the session's zone.
        let local = in_utc && logical_types;
        if reads && !local {
            return Ok(own_texts(values.clone(), true));
        }
        if local && matches!(to, SfType::TimestampNtz { .. }) {
            let walls = self.walls(at, zone)?;
            let written = |wall: (i128, i128)| civil::timestamp_text(wall.0);
            let texts = walls.into_iter().map(|w| w.map(written)).collect();
            return Ok(own_texts(texts, reads));
        }
        if !text {
            return Ok(own_texts(values.clone(), reads));
        }
        self.written(at, &typed, local.then_some(zone), (in_utc, values, formats))
    }

    /// The texts that a column of type `to` refuses, if the column at `at` has bytes, read with
    /// `BINARY_AS_TEXT = FALSE` or of the form a `UUID` is unloaded as: their hexadecimal
    /// digits are no number and no time (recorded 2026-12-31).
    fn refused_bytes(&self, at: usize, to: SfType) -> Option<Vec<Option<String>>> {
        let target = match to {
            SfType::Binary { .. } => return None,
            SfType::Number { .. } => "FIXED",
            SfType::Float => "REAL",
            to => variant_target(to)?,
        };
        let text = |v: &Option<String>| v.as_deref().map(|v| refused_text(v, target));
        (self.bytes[at] || self.plain_uuids[at]).then(|| self.values[at].iter().map(text).collect())
    }

    /// `values`, those of the column at `at`, for a `UUID` column (recorded 2026-12-31).
    fn uuids(&self, at: usize, values: &[Option<String>]) -> SfResult<Vec<Option<String>>> {
        let from = &self.types[at];
        if self.bytes[at] {
            // Another size is an internal error on Snowflake.
            let uuid = |hex: &String| {
                uuid_type::of_hex(hex).ok_or_else(|| {
                    SfError::not_supported(format!(
                        "bytes that are not 16 as a UUID, in the Parquet column '{}'",
                        self.names[at]
                    ))
                })
            };
            let uuids = values.iter().map(|v| v.as_ref().map(uuid).transpose());
            return uuids.collect();
        }
        if !(from.is_string() || matches!(from, DataType::Dictionary(..)) || from.is_bytes()) {
            return Ok(refused(from, values, "UUID"));
        }
        let checked = |text: &String| match uuid_type::parse(text) {
            Some(_) => text.clone(),
            None => refused_text(text, "UUID"),
        };
        Ok(values.iter().map(|v| v.as_ref().map(checked)).collect())
    }

    /// The timestamps at `at` for a `TIMESTAMP_TZ` or `TIMESTAMP_LTZ` column, as `texts`
    /// writes them in `zone` (recorded 2026-12-26 and 2026-12-27). One that is an instant
    /// keeps it, and another is the wall clock that a cast reads. A `TIMESTAMP_TZ` has
    /// the offset of the session's zone.
    fn zoned(
        &self,
        at: usize,
        zone: &str,
        texts: fn(&ArrayRef, Tz) -> datafusion::error::Result<ArrayRef>,
    ) -> SfResult<Vec<Option<String>>> {
        let zone = ltz::zone(zone).map_err(|e| crate::engine_error(&e))?;
        let mut all = Vec::with_capacity(self.values[at].len());
        for array in &self.moments[at] {
            let (typed, _) = one_type("", &self.names[at], array)?;
            let written = texts(&typed, zone).map_err(|e| crate::engine_error(&e))?;
            let written = written.as_string::<i32>().iter();
            all.extend(written.map(|text| text.map(str::to_string)));
        }
        Ok(all)
    }

    /// The values of the dates, times or timestamps at `at` as text for a
    /// `VARCHAR` column. `zone`: the values are of `TIMESTAMP_LTZ` in it.
    fn written(
        &self,
        at: usize,
        typed: &ArrayRef,
        zone: Option<&str>,
        (in_utc, values, formats): (bool, &[Option<String>], &SessionFormats),
    ) -> SfResult<Vec<Option<String>>> {
        let name = &self.names[at];
        // Which of the two types one in UTC has here isn't recorded.
        if in_utc
            && (formats
                .output(&ntz_type())
                .or(formats.output(typed.data_type())))
            .is_some()
        {
            return Err(SfError::not_supported(format!(
                "COPY of the Parquet column '{name}', a timestamp in UTC, as text with \
                 TIMESTAMP_NTZ_OUTPUT_FORMAT or TIMESTAMP_LTZ_OUTPUT_FORMAT"
            )));
        }
        let Some(format) = formats.output(typed.data_type()) else {
            // The default formats of the three types.
            return Ok(match typed.data_type() {
                ty if is_ntz_or_ltz(ty) && zone.is_some() => self
                    .walls(at, zone.unwrap_or_default())?
                    .into_iter()
                    .map(|w| w.map(|(wall, offset)| with_offset(wall, offset)))
                    .collect(),
                ty if is_ntz_or_ltz(ty) => values
                    .iter()
                    .map(|v| v.as_deref().map(milliseconds))
                    .collect(),
                DataType::Time64(_) => values
                    .iter()
                    .map(|v| v.as_deref().map(|t| t.chars().take(8).collect()))
                    .collect(),
                _ => values.to_vec(),
            });
        };
        let utc = ltz::zone("UTC").map_err(|e| crate::engine_error(&e))?;
        let mut texts = Vec::with_capacity(values.len());
        for array in &self.moments[at] {
            let (typed, _) = one_type("", name, array)?;
            let field = Field::new(name, typed.data_type().clone(), true);
            let written = format_funcs::write_column(&typed, &field, utc, format)
                .map_err(|e| crate::engine_error(&e))?;
            texts.extend(
                written
                    .as_string::<i32>()
                    .iter()
                    .map(|t| t.map(str::to_string)),
            );
        }
        Ok(texts)
    }

    /// The instants of the timestamps at `at` as the wall clock in `zone`, each
    /// with its offset.
    fn walls(&self, at: usize, zone: &str) -> SfResult<Vec<Option<(i128, i128)>>> {
        let mut walls = Vec::with_capacity(self.values[at].len());
        for array in &self.moments[at] {
            let (typed, _) = one_type("", &self.names[at], array)?;
            for nanos in instants::values(&typed).map_err(|e| crate::engine_error(&e))? {
                let wall = nanos.map(|nanos| {
                    ltz::offset_at(nanos, zone).map(|offset| (nanos + offset, offset))
                });
                walls.push(wall.transpose()?);
            }
        }
        Ok(walls)
    }

    /// Numbers as timestamps of type `to`: seconds since 1970 with their
    /// fraction, which a `TIMESTAMP_NTZ` shows in the session's zone (recorded
    /// 2026-12-26). A `TIMESTAMP_TZ` has the offset of that zone.
    fn seconds(
        &self,
        at: usize,
        values: &[Option<String>],
        to: SfType,
        (zone, logical_types): (&str, bool),
    ) -> SfResult<Vec<Option<String>>> {
        let float = self.types[at].is_floating();
        let written = |value: &String| {
            let nanos = if float {
                float_nanos(value)
            } else {
                decimal_nanos(value)
            };
            let Some(nanos) = nanos.filter(|n| n.abs() < SECONDS * 1_000_000_000) else {
                // A timestamp without a zone, as pandas writes one, has
                // only the newer logical type: without the option it is its number.
                let hint = if logical_types {
                    ""
                } else {
                    " (if the file has it as a timestamp, set USE_LOGICAL_TYPE = TRUE)"
                };
                return Err(SfError::not_supported(format!(
                    "COPY of the number {value} of the Parquet column '{}' into a timestamp \
                     column, as seconds since 1970{hint}",
                    self.names[at]
                )));
            };
            if matches!(to, SfType::TimestampNtz { .. }) {
                let offset = ltz::offset_at(nanos, zone)?;
                return Ok(civil::timestamp_text(nanos + offset));
            }
            if matches!(to, SfType::TimestampTz { .. }) {
                let offset = ltz::offset_at(nanos, zone)?;
                return Ok(with_offset(nanos + offset, offset));
            }
            Ok(format!("{} +00:00", civil::timestamp_text(nanos)))
        };
        let values = values.iter();
        values
            .map(|v| v.as_ref().map(written).transpose())
            .collect()
    }
}

/// Texts that snowmock wrote itself, which an input format of the session
/// doesn't read, so they are marked when there is one (`formats`). So is a timestamp of a
/// year that no text of a file has.
fn own_texts(texts: Vec<Option<String>>, formats: bool) -> Vec<Option<String>> {
    let mark = |text: String| {
        if formats || detect::has_far_year(&text) {
            format!("{OWN_TEXT}{text}")
        } else {
            text
        }
    };
    texts.into_iter().map(|t| t.map(mark)).collect()
}

/// Whether `text` is one of [`Columns::cells`] that its column has to refuse.
#[must_use]
pub fn is_refused(text: &str) -> bool {
    text.starts_with(REFUSED)
}

/// The nanoseconds of seconds that a float holds, rounded.
fn float_nanos(text: &str) -> Option<i128> {
    let seconds: f64 = text.parse().ok()?;
    // Also NaN and the infinities. Any other value this small fits.
    if !seconds.is_finite() || seconds.abs() >= 1e12 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let (whole, part) = (
        seconds.trunc() as i128,
        (seconds.fract() * 1e9).round() as i128,
    );
    Some(whole * 1_000_000_000 + part)
}

/// The nanoseconds of seconds that an integer or a decimal holds; `None` for
/// one with more than nine digits after the point.
fn decimal_nanos(text: &str) -> Option<i128> {
    let (whole, part) = text.split_once('.').unwrap_or((text, ""));
    if part.len() > 9 {
        return None;
    }
    let seconds: i128 = whole.parse().ok()?;
    let part: i128 = format!("{part:0<9}").parse().ok()?;
    let sign = if text.starts_with('-') { -1 } else { 1 };
    seconds.checked_mul(1_000_000_000)?.checked_add(sign * part)
}

/// The texts of values of the type `from` that a column of the type `target`
/// has to refuse.
fn refused(from: &DataType, values: &[Option<String>], target: &str) -> Vec<Option<String>> {
    let shown = |text: &String| {
        let text = match from {
            from if is_ntz_or_ltz(from) => milliseconds(text),
            _ => text.clone(),
        };
        let quote = if is_temporal(from) { "\"" } else { "" };
        format!("{REFUSED}{quote}{text}{quote}\u{2}{target}\u{2}")
    };
    values.iter().map(|v| v.as_ref().map(shown)).collect()
}

/// As [`refused`], for a string.
fn refused_text(text: &str, target: &str) -> String {
    let shown = Json::String(text.to_string()).compact();
    format!("{REFUSED}{shown}\u{2}{target}\u{2}")
}

/// A decimal's text without the zeros at its end.
fn without_zeros(text: &str) -> String {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text.to_string()
    }
}

/// A timestamp's text with three digits of a second, as Snowflake writes it by
/// default.
fn milliseconds(text: &str) -> String {
    match text.split_once('.') {
        Some((seconds, fraction)) => format!("{seconds}.{fraction:.3}"),
        None => format!("{text}.000"),
    }
}

/// A `TIMESTAMP_LTZ` in its default format.
fn with_offset(wall: i128, offset: i128) -> String {
    let minutes = offset.abs() / 60_000_000_000;
    let offset = match offset.signum() {
        0 => "Z".to_string(),
        sign => format!(
            "{}{:02}{:02}",
            if sign < 0 { '-' } else { '+' },
            minutes / 60,
            minutes % 60
        ),
    };
    format!("{} {offset}", milliseconds(&civil::timestamp_text(wall)))
}
