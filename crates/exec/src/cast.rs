//! Cast failures as Snowflake reports them.
//!
//! The engine fails a cast with Arrow's error text; this module reads that
//! text back into Snowflake's code, SQLSTATE and message. A string that isn't
//! a number, date, time, timestamp or boolean is "not recognized"; a number
//! that doesn't fit `NUMBER(p,s)` is "out of representable range".
//!
//! Snowflake's range message names the value's storage width (`FIXED[SB4]`,
//! the 1, 2, 4, 8 or 16 bytes the scaled value needs) and whether the source
//! is nullable. Here the width is the one the scaled value needs, or the
//! target precision's for a FLOAT source, and the source counts as `not null`
//! when the engine folded a constant and `nullable` otherwise.

use snowmock_core::SfError;

/// The Snowflake error for a failed cast, if `text` (an engine error) is one.
pub(crate) fn error(text: &str) -> Option<SfError> {
    if let Some(value) = between(text, "Cannot cast value '", "' to value of Boolean") {
        return Some(not_recognized("100037", "Boolean value", value));
    }
    if let Some(value) = between(text, "Error parsing timestamp from '", "'") {
        return Some(not_recognized("100035", "Timestamp", value));
    }
    if let Some(value) = between(text, "Cannot cast string '", "' to value of ") {
        let target = text.split("' to value of ").last().unwrap_or_default();
        return Some(
            if target.starts_with("Decimal") && target.contains("value does not fit") {
                SfError::new(
                    "100039",
                    "22003",
                    format!("Numeric value '{value}' is out of range"),
                )
            } else if target.starts_with("Date") {
                not_recognized("100040", "Date", value)
            } else if target.starts_with("Time64") || target.starts_with("Time32") {
                not_recognized("100108", "Time", value)
            } else if target.starts_with("Timestamp") {
                not_recognized("100035", "Timestamp", value)
            } else {
                numeric_not_recognized(value)
            },
        );
    }
    out_of_range(text)
}

/// `100038`: a string that is not a number.
pub(crate) fn numeric_not_recognized(value: &str) -> SfError {
    not_recognized("100038", "Numeric value", value)
}

/// The error for a string that isn't a value of the type `what`.
pub(crate) fn not_recognized(code: &str, what: &str, value: &str) -> SfError {
    let state = if what == "Date" || what == "Time" || what == "Timestamp" {
        "22007"
    } else {
        "22018"
    };
    SfError::new(code, state, format!("{what} '{value}' is not recognized"))
}

/// `NUMBER(p,s)` overflow: Arrow reports the value scaled to the target
/// (`12345.67 is too large to store in a Decimal128 of precision 5. Max is
/// 999.99`), or, when scaling itself overflows, the multiplication.
fn out_of_range(text: &str) -> Option<SfError> {
    let shown: String;
    let (value, precision, scale) = if let Some((head, tail)) = text
        .split_once(" is too large to store in a Decimal128")
        .or_else(|| text.split_once(" is too small to store in a Decimal128"))
    {
        let value = trim_zeros(head.rsplit([' ', '\n']).next()?);
        let bound = tail
            .split_once("Max is ")
            .or_else(|| tail.split_once("Min is -"))?;
        let max: String = bound
            .1
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let scale = max.split_once('.').map_or(0, |(_, f)| f.len());
        (value, max.matches('9').count(), scale)
    } else if let Some(rest) = text.split_once("Cannot cast to Decimal128(").map(|p| p.1) {
        // `Cannot cast to Decimal128(38, 1). Overflowing on <raw source value>`:
        // the value is the source's unscaled integer.
        let (p, s) = rest.split_once(')')?.0.split_once(", ")?;
        let token = rest.split_once("Overflowing on ")?.1;
        let raw: String = token
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        // Only a whole integer is the unscaled value: a float (`1e40`) or a
        // longer decimal is left to the generic error.
        let whole = token[raw.len()..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace);
        if raw.trim_start_matches('-').is_empty() || !whole {
            return None;
        }
        // A decimal source has its own scale; an integer source has none.
        let from_scale = match text.split_once(" from ") {
            Some((_, f)) if f.starts_with("Decimal128(") => f
                .split_once(", ")
                .and_then(|(_, s)| s.split_once(')'))
                .and_then(|(s, _)| s.parse::<usize>().ok())?,
            Some((_, f)) if f.starts_with("Int") || f.starts_with("UInt") => 0,
            _ => return None,
        };
        shown = decimal_text(&raw, from_scale);
        (shown.as_str(), p.parse().ok()?, s.parse().ok()?)
    } else if text.contains("Failed to cast field") {
        let value = between(text, "Overflow happened on: ", " * ")?;
        let (p, s) = between(text, " to Decimal128(", ")")?.split_once(", ")?;
        (value, p.parse().ok()?, s.parse().ok()?)
    } else {
        return None;
    };
    let from_float =
        between(text, " from ", " to Decimal128").is_some_and(|from| from.starts_with("Float"));
    let width = if from_float {
        width_of_precision(precision)
    } else {
        width_of_scaled(value, scale)
    };
    let null = if text.contains("field 'lit'") {
        "not null"
    } else {
        "nullable"
    };
    Some(SfError::new(
        "100046",
        "22003",
        format!(
            "Number out of representable range: type FIXED[SB{width}]({precision},{scale}){{{null}}}, value {value}"
        ),
    ))
}

/// The bytes a fixed-point column of `precision` digits is stored in.
pub(crate) fn width_of_precision(precision: usize) -> u8 {
    match precision {
        0..=2 => 1,
        3..=4 => 2,
        5..=9 => 4,
        10..=18 => 8,
        _ => 16,
    }
}

/// The bytes `value`, scaled to `scale` digits after the point, needs.
fn width_of_scaled(value: &str, scale: usize) -> u8 {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let digits = format!("{whole}{fraction}");
    let scaled = digits.parse::<i128>().ok().and_then(|v| {
        let shift = u32::try_from(scale.checked_sub(fraction.len())?).ok()?;
        v.checked_mul(10_i128.checked_pow(shift)?)
    });
    match scaled {
        Some(v) if i8::try_from(v).is_ok() => 1,
        Some(v) if i16::try_from(v).is_ok() => 2,
        Some(v) if i32::try_from(v).is_ok() => 4,
        Some(v) if i64::try_from(v).is_ok() => 8,
        _ => 16,
    }
}

/// `raw` (an unscaled integer) with `scale` digits after the point, as written.
fn decimal_text(raw: &str, scale: usize) -> String {
    let (sign, digits) = raw.strip_prefix('-').map_or(("", raw), |d| ("-", d));
    if scale == 0 {
        return raw.to_string();
    }
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    trim_zeros(&format!("{sign}{whole}.{fraction}")).to_string()
}

/// `123456.0` as `123456`: Arrow shows the value at the target scale, where
/// Snowflake shows it as written.
fn trim_zeros(value: &str) -> &str {
    if value.contains('.') {
        value.trim_end_matches('0').trim_end_matches('.')
    } else {
        value
    }
}

/// The text between `start` and the last `end` after it.
fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let rest = text.split_once(start)?.1;
    Some(&rest[..rest.rfind(end)?])
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sf(text: &str) -> (String, String, String) {
        let e = error(text).unwrap();
        (e.code, e.sqlstate, e.message)
    }

    #[test]
    fn unparsable_strings_are_not_recognized() {
        let folded = |target: &str, rest: &str| {
            format!(
                "Optimizer rule 'simplify_expressions' failed\ncaused by\nFailed to cast field \
                 'lit' from Utf8 to {target}\ncaused by\nArrow error: Cast error: {rest}"
            )
        };
        let cases = [
            (
                folded("Decimal128(38, 0)", "Cannot cast string 'abc' to value of Decimal128(38, 0) type: invalid decimal format"),
                ("100038", "22018", "Numeric value 'abc' is not recognized"),
            ),
            (
                folded("Float64", "Cannot cast string 'x' to value of Float64 type"),
                ("100038", "22018", "Numeric value 'x' is not recognized"),
            ),
            (
                folded("Decimal128(3, 0)", "Cannot cast string '123456' to value of Decimal128(3, 0) type: value does not fit"),
                ("100039", "22003", "Numeric value '123456' is out of range"),
            ),
            (
                folded("Date32", "Cannot cast string 'nope' to value of Date32 type"),
                ("100040", "22007", "Date 'nope' is not recognized"),
            ),
            (
                folded("Time64(ns)", "Cannot cast string 'nope' to value of Time64(ns) type"),
                ("100108", "22007", "Time 'nope' is not recognized"),
            ),
            (
                "Arrow error: Parser error: Error parsing timestamp from 'nope': timestamp must contain at least 10 characters".to_string(),
                ("100035", "22007", "Timestamp 'nope' is not recognized"),
            ),
            (
                folded("Boolean", "Cannot cast value 'x' to value of Boolean type"),
                ("100037", "22018", "Boolean value 'x' is not recognized"),
            ),
            (
                folded("Utf8", "Cannot cast string 'it's' to value of Float64 type"),
                ("100038", "22018", "Numeric value 'it's' is not recognized"),
            ),
        ];
        for (text, (code, state, message)) in cases {
            assert_eq!(
                sf(&text),
                (code.into(), state.into(), message.into()),
                "{text}"
            );
        }
    }

    #[test]
    fn numbers_out_of_range_name_width_and_value() {
        let cases = [
            (
                "Optimizer rule 'simplify_expressions' failed\ncaused by\nFailed to cast field 'lit' from Int64 to Decimal128(3, 0)\ncaused by\nArrow error: Invalid argument error: 123456 is too large to store in a Decimal128 of precision 3. Max is 999",
                "FIXED[SB4](3,0){not null}, value 123456",
            ),
            (
                "Failed to cast field 'N' from Decimal128(10, 2) to Decimal128(5, 2)\ncaused by\nArrow error: Invalid argument error: 12345.67 is too large to store in a Decimal128 of precision 5. Max is 999.99",
                "FIXED[SB4](5,2){nullable}, value 12345.67",
            ),
            (
                "Failed to cast field 'A' from Decimal128(38, 0) to Decimal128(5, 1)\ncaused by\nArrow error: Invalid argument error: 123456.0 is too large to store in a Decimal128 of precision 5. Max is 9999.9",
                "FIXED[SB4](5,1){nullable}, value 123456",
            ),
            (
                "Failed to cast field 'F' from Float64 to Decimal128(3, 0)\ncaused by\nArrow error: Invalid argument error: 10000000000 is too large to store in a Decimal128 of precision 3. Max is 999",
                "FIXED[SB2](3,0){nullable}, value 10000000000",
            ),
            (
                "Optimizer rule 'simplify_expressions' failed\ncaused by\nFailed to cast field 'lit' from Int64 to Decimal128(38, 37)\ncaused by\nArrow error: Arithmetic overflow: Overflow happened on: 100 * 10000000000000000000000000000000000000",
                "FIXED[SB16](38,37){not null}, value 100",
            ),
            (
                "Failed to cast field 'N' from Decimal128(10, 2) to Decimal128(2, 2)\ncaused by\nArrow error: Invalid argument error: 1.25 is too large to store in a Decimal128 of precision 2. Max is 0.99",
                "FIXED[SB1](2,2){nullable}, value 1.25",
            ),
            (
                "Failed to cast field 'A' from Decimal128(38, 0) to Decimal128(3, 0)\ncaused by\nArrow error: Invalid argument error: -123456 is too small to store in a Decimal128 of precision 3. Min is -999",
                "FIXED[SB4](3,0){nullable}, value -123456",
            ),
            (
                "Optimizer rule 'simplify_expressions' failed\ncaused by\nFailed to cast field 'lit' from Decimal128(38, 0) to Decimal128(38, 1)\ncaused by\nArrow error: Cast error: Cannot cast to Decimal128(38, 1). Overflowing on 99999999999999999999999999999999999999",
                "FIXED[SB16](38,1){not null}, value 99999999999999999999999999999999999999",
            ),
            (
                "Failed to cast field 'N' from Decimal128(10, 2) to Decimal128(10, 9)\ncaused by\nArrow error: Cast error: Cannot cast to Decimal128(10, 9). Overflowing on 1234567890",
                "FIXED[SB8](10,9){nullable}, value 12345678.9",
            ),
            (
                "Failed to cast field 'A' from Decimal128(38, 0) to Decimal128(2, 0)\ncaused by\nArrow error: Invalid argument error: -128 is too small to store in a Decimal128 of precision 2. Min is -99",
                "FIXED[SB1](2,0){nullable}, value -128",
            ),
        ];
        for (text, detail) in cases {
            assert_eq!(
                sf(text),
                (
                    "100046".into(),
                    "22003".into(),
                    format!("Number out of representable range: type {detail}")
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn other_errors_are_left_alone() {
        assert!(error("Invalid function 'iff'").is_none());
        // A float or an unknown source has no unscaled integer to show.
        assert!(
            error("Failed to cast field 'A' from Float64 to Decimal128(38, 1)\ncaused by\nArrow error: Cast error: Cannot cast to Decimal128(38, 1). Overflowing on 1e40")
                .is_none()
        );
        assert!(error("Arithmetic overflow: Overflow happened on: 1 + 2").is_none());
    }
}
