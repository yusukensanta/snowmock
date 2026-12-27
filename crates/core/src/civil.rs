//! Calendar text for date and time values: the forms `SHOW VARIABLES` and
//! `GETVARIABLE` give them, and the forms the engine reads back.

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_DAY: i128 = 86_400 * NANOS_PER_SECOND;

/// The `(year, month, day)` of a day count since 1970-01-01 (proleptic
/// Gregorian calendar).
#[must_use]
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// What the text of a date, time or timestamp begins with that snowmock wrote
/// for itself, so that no format of a session reads it.
pub const OWN_TEXT: char = '\u{1}';

/// A DATE as `YYYY-MM-DD`.
#[must_use]
pub fn date_text(days: i32) -> String {
    let (y, m, d) = civil_from_days(i64::from(days));
    format!("{y:04}-{m:02}-{d:02}")
}

/// A TIME as `HH:MM:SS.fffffffff` (nine fractional digits).
#[must_use]
pub fn time_text(nanos: i64) -> String {
    let nanos = i128::from(nanos).rem_euclid(NANOS_PER_DAY);
    let secs = nanos / NANOS_PER_SECOND;
    let frac = nanos % NANOS_PER_SECOND;
    format!(
        "{:02}:{:02}:{:02}.{frac:09}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Nanoseconds since the epoch as `YYYY-MM-DD HH:MM:SS.fffffffff`.
#[must_use]
pub fn timestamp_text(nanos: i128) -> String {
    let days = nanos.div_euclid(NANOS_PER_DAY);
    let (y, m, d) = civil_from_days(i64::try_from(days).unwrap_or(0));
    let time = time_text(i64::try_from(nanos.rem_euclid(NANOS_PER_DAY)).unwrap_or(0));
    format!("{y:04}-{m:02}-{d:02} {time}")
}

/// Bytes as upper-case hexadecimal.
#[must_use]
pub fn hex_text(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02X}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_times_print_in_full() {
        assert_eq!(date_text(0), "1970-01-01");
        assert_eq!(date_text(20_805), "2026-12-18");
        assert_eq!(date_text(-683_306), "0099-03-04");
        assert_eq!(date_text(-719_162), "0001-01-01");
        assert_eq!(time_text(3_723_000_000_000), "01:02:03.000000000");
        assert_eq!(time_text(1), "00:00:00.000000001");
        assert_eq!(
            timestamp_text(1_577_934_245_123_000_000),
            "2020-01-02 03:04:05.123000000"
        );
        assert_eq!(timestamp_text(-1), "1969-12-31 23:59:59.999999999");
        assert_eq!(hex_text(&[0x41, 0xab, 0x00]), "41AB00");
    }
}
