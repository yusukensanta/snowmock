//! Typed values to the strings of a JSON `rowset`.
//!
//! In the JSON result format every non-NULL value is a string, and each driver
//! decodes it according to the column's `rowtype`. The encodings below match the
//! decoders in the Node.js driver (`connection/result/column.js`):
//!
//! | Type            | Encoding                                         | Example                  |
//! |-----------------|--------------------------------------------------|--------------------------|
//! | NUMBER(p, s)    | decimal with exactly `s` fractional digits       | `"12.50"`                |
//! | FLOAT           | shortest round-trip decimal; `NaN`, `inf`, `-inf`| `"0.1"`                  |
//! | BOOLEAN         | `"1"` or `"0"`                                   | `"1"`                    |
//! | DATE            | days since 1970-01-01                            | `"19700"`                |
//! | TIME(s)         | seconds since midnight with `s` digits           | `"3600.500"`             |
//! | `TIMESTAMP_NTZ/LTZ` | seconds since the epoch with `s` digits      | `"1700000000.123"`       |
//! | `TIMESTAMP_TZ`  | as above, a space, then offset minutes + 1440    | `"1700000000.000 1980"`  |
//! | BINARY          | upper-case hex                                   | `"CAFE"`                 |
//! | TEXT, VARIANT…  | the text itself (JSON text for semi-structured)  | `"{\"a\":1}"`            |

use std::fmt::Write as _;

/// NUMBER(p, s): `unscaled` is the integer value times 10^scale.
///
/// `fixed(1250, 2)` is `"12.50"`; `fixed(-5, 3)` is `"-0.005"`.
#[must_use]
pub fn fixed(unscaled: i128, scale: u8) -> String {
    if scale == 0 {
        return unscaled.to_string();
    }
    let digits = unscaled.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (int_part, frac_part) = padded.split_at(padded.len() - scale);
    let sign = if unscaled < 0 { "-" } else { "" };
    format!("{sign}{int_part}.{frac_part}")
}

/// FLOAT, using Snowflake's spellings for the special values.
#[must_use]
pub fn real(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_string()
    } else if value.is_infinite() {
        if value > 0.0 { "inf" } else { "-inf" }.to_string()
    } else {
        // Rust's Display is the shortest representation that round-trips.
        format!("{value}")
    }
}

/// BOOLEAN.
#[must_use]
pub fn boolean(value: bool) -> String {
    if value { "1" } else { "0" }.to_string()
}

/// DATE as days since 1970-01-01 (negative before the epoch).
#[must_use]
pub fn date(days_since_epoch: i32) -> String {
    days_since_epoch.to_string()
}

/// Seconds-and-fraction form shared by TIME and the timestamps.
///
/// `nanos` is the sub-second part (0..1e9) of a value whose whole seconds are
/// `seconds`; for negative instants Snowflake still uses a non-negative fraction
/// that is added to `seconds` (floor division), which this function expects.
fn seconds_with_fraction(seconds: i64, nanos: u32, scale: u8) -> String {
    let scale = scale.min(9);
    let mut out = seconds.to_string();
    if scale > 0 {
        let frac = nanos / 10u32.pow(9 - u32::from(scale));
        let _ = write!(out, ".{frac:0>width$}", width = usize::from(scale));
    }
    out
}

/// TIME(scale): `nanos_since_midnight` in `0..86_400 * 10^9`.
#[must_use]
pub fn time(nanos_since_midnight: i64, scale: u8) -> String {
    let secs = nanos_since_midnight.div_euclid(1_000_000_000);
    // rem_euclid of a positive modulus is always in 0..1e9, so the cast is lossless.
    let nanos = u32::try_from(nanos_since_midnight.rem_euclid(1_000_000_000)).unwrap_or(0);
    seconds_with_fraction(secs, nanos, scale)
}

/// `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ`: nanoseconds since the Unix epoch (UTC).
#[must_use]
pub fn timestamp(nanos_since_epoch: i128, scale: u8) -> String {
    let secs = nanos_since_epoch.div_euclid(1_000_000_000);
    let nanos = u32::try_from(nanos_since_epoch.rem_euclid(1_000_000_000)).unwrap_or(0);
    seconds_with_fraction(i64::try_from(secs).unwrap_or(i64::MAX), nanos, scale)
}

/// `TIMESTAMP_TZ`: the UTC instant, then the value's offset from UTC in minutes
/// plus 1440 (so the offset is always positive; UTC is `1440`).
#[must_use]
pub fn timestamp_tz(nanos_since_epoch: i128, offset_minutes: i16, scale: u8) -> String {
    let encoded_offset = i32::from(offset_minutes) + 1440;
    format!("{} {encoded_offset}", timestamp(nanos_since_epoch, scale))
}

/// BINARY as upper-case hex.
#[must_use]
pub fn binary(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02X}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn fixed_pads_to_scale() {
        assert_eq!(fixed(1, 0), "1");
        assert_eq!(fixed(1250, 2), "12.50");
        assert_eq!(fixed(5, 3), "0.005");
        assert_eq!(fixed(-5, 3), "-0.005");
        assert_eq!(fixed(-1250, 2), "-12.50");
        assert_eq!(fixed(0, 2), "0.00");
        assert_eq!(
            fixed(99_999_999_999_999_999_999_999_999_999_999_999_999, 0),
            "99999999999999999999999999999999999999"
        );
    }

    #[test]
    fn real_special_values() {
        assert_eq!(real(0.1), "0.1");
        assert_eq!(real(f64::NAN), "NaN");
        assert_eq!(real(f64::INFINITY), "inf");
        assert_eq!(real(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn booleans_and_dates() {
        assert_eq!(boolean(true), "1");
        assert_eq!(boolean(false), "0");
        assert_eq!(date(0), "0");
        assert_eq!(date(-1), "-1");
    }

    #[test]
    fn time_and_timestamps() {
        assert_eq!(time(3_600_500_000_000, 3), "3600.500");
        assert_eq!(time(1, 0), "0");
        // 2023-11-14T22:13:20.123456789Z
        let ts = 1_700_000_000_123_456_789_i128;
        assert_eq!(timestamp(ts, 9), "1700000000.123456789");
        assert_eq!(timestamp(ts, 3), "1700000000.123");
        assert_eq!(timestamp(ts, 0), "1700000000");
        // Half a second before the epoch: floor seconds, positive fraction.
        assert_eq!(timestamp(-500_000_000, 3), "-1.500");
        assert_eq!(timestamp_tz(ts, 540, 3), "1700000000.123 1980"); // +09:00
        assert_eq!(timestamp_tz(0, 0, 0), "0 1440"); // UTC
        assert_eq!(timestamp_tz(0, -480, 0), "0 960"); // -08:00
    }

    #[test]
    fn binary_is_upper_hex() {
        assert_eq!(binary(&[0xca, 0xfe, 0x01]), "CAFE01");
        assert_eq!(binary(&[]), "");
    }

    proptest! {
        /// Decoding the way drivers do (seconds + fraction) gives back the input,
        /// truncated to the column scale.
        #[test]
        fn timestamp_round_trips(nanos in -4_000_000_000_000_000_000_i128..4_000_000_000_000_000_000_i128, scale in 0u8..=9) {
            let s = timestamp(nanos, scale);
            let (secs, frac) = match s.split_once('.') {
                Some((a, b)) => (a.parse::<i128>().unwrap_or(0), b.parse::<i128>().unwrap_or(0)),
                None => (s.parse::<i128>().unwrap_or(0), 0),
            };
            let unit = 10_i128.pow(9 - u32::from(scale));
            let decoded = secs * 1_000_000_000 + frac * unit;
            prop_assert_eq!(decoded, nanos.div_euclid(unit) * unit);
        }

        #[test]
        fn fixed_round_trips(v in any::<i64>(), scale in 0u8..=18) {
            let s = fixed(i128::from(v), scale);
            let digits: String = s.chars().filter(|c| *c != '.').collect();
            prop_assert_eq!(digits.parse::<i128>().ok(), Some(i128::from(v)));
            let frac_len = s.split_once('.').map_or(0, |(_, f)| f.len());
            prop_assert_eq!(frac_len, usize::from(scale));
        }
    }
}
