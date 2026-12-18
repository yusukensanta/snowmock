//! Single values, for results computed outside the engine (constants,
//! context functions) and for bind variables.

use crate::types::SfType;

/// One Snowflake value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// A NUMBER, stored exactly: `unscaled / 10^scale`.
    Number {
        /// The value times 10^scale.
        unscaled: i128,
        /// Digits after the decimal point.
        scale: u8,
    },
    /// A FLOAT.
    Float(f64),
    /// A VARCHAR.
    Text(String),
    /// A BOOLEAN.
    Boolean(bool),
    /// A `TIMESTAMP_LTZ` instant, in nanoseconds since the Unix epoch (UTC).
    TimestampLtz(i128),
    /// A `TIMESTAMP_NTZ` wall-clock time, in nanoseconds since 1970-01-01 00:00.
    TimestampNtz(i128),
    /// A `TIMESTAMP_TZ`: the UTC instant in nanoseconds since the Unix epoch and
    /// the offset from UTC the value was written with, in minutes.
    TimestampTz {
        /// The instant, in nanoseconds since the Unix epoch (UTC).
        nanos: i128,
        /// The value's offset from UTC, in minutes (`+01:00` is `60`).
        offset_minutes: i16,
    },
    /// A DATE, in days since 1970-01-01.
    Date(i32),
    /// A TIME, in nanoseconds since midnight.
    Time(i64),
    /// A BINARY value.
    Binary(Vec<u8>),
}

impl Value {
    /// Parses a numeric literal from SQL text the way Snowflake types it: an
    /// exact NUMBER by value, exponent form included, with trailing fractional
    /// zeros dropped (`-2.50` is `-2.5`, `1.5e3` is `1500`, `1.5e-3` is `0.0015`).
    ///
    /// A value that needs more than 38 digits as a NUMBER is a FLOAT, infinite
    /// when it overflows one (`1e400`). `None` when the text is not a number.
    #[must_use]
    pub fn numeric_literal(text: &str) -> Option<Self> {
        let (negative, body) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (mantissa, exponent) = match body.find(['e', 'E']) {
            Some(at) => (&body[..at], Some(&body[at + 1..])),
            None => (body, None),
        };
        let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if int_part.len() + frac_part.len() == 0 || !all_digits(int_part) || !all_digits(frac_part)
        {
            return None;
        }
        if let Some(exp) = exponent {
            let unsigned = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            if unsigned.is_empty() || !all_digits(unsigned) {
                return None;
            }
        }
        let float = || {
            let v: f64 = body.parse().ok()?;
            Some(Self::Float(if negative { -v } else { v }))
        };

        // The value is `digits * 10^power`, with `digits` free of leading and
        // trailing zeros.
        let digits = format!("{int_part}{frac_part}");
        let digits = digits.trim_start_matches('0');
        let significant = digits.trim_end_matches('0');
        if significant.is_empty() {
            return Some(Self::Number {
                unscaled: 0,
                scale: 0,
            });
        }
        let Some(power) = exponent
            .map_or(Some(0), |e| e.parse::<i64>().ok())
            .and_then(|e| {
                let frac = i64::try_from(frac_part.len()).ok()?;
                let zeros = i64::try_from(digits.len() - significant.len()).ok()?;
                e.checked_sub(frac)?.checked_add(zeros)
            })
        else {
            return float();
        };
        let len = i64::try_from(significant.len()).ok()?;
        let max = i64::from(crate::types::MAX_NUMBER_PRECISION);
        let (unscaled, scale) = if power >= 0 {
            // A whole number: `len + power` integer digits.
            if power > max - len {
                return float();
            }
            let zeros = usize::try_from(power).ok()?;
            (format!("{significant}{}", "0".repeat(zeros)), 0)
        } else {
            // Scale is the fractional digits; at least one integer digit counts.
            if power < -max || len.max(1 - power) > max {
                return float();
            }
            let scale = -power;
            (significant.to_string(), u8::try_from(scale).ok()?)
        };
        let unscaled: i128 = unscaled.parse().ok()?;
        Some(Self::Number {
            unscaled: if negative { -unscaled } else { unscaled },
            scale,
        })
    }

    /// Parses decimal text exactly, keeping its scale (`12.50` stays `1250`
    /// scale 2): a NUMBER, or a FLOAT when it has an exponent (`1e3`). Used for
    /// bind values; SQL literals use [`Value::numeric_literal`].
    #[must_use]
    pub fn parse_number(text: &str) -> Option<Self> {
        let (negative, body) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        if body.is_empty()
            || !body
                .chars()
                .all(|c| c.is_ascii_digit() || ".eE+-".contains(c))
        {
            return None;
        }
        if body.contains(['e', 'E']) {
            let v: f64 = body.parse().ok()?;
            return Some(Self::Float(if negative { -v } else { v }));
        }
        let (int_part, frac_part) = body.split_once('.').unwrap_or((body, ""));
        if !(int_part.chars().chain(frac_part.chars())).all(|c| c.is_ascii_digit()) {
            return None;
        }
        let scale = u8::try_from(frac_part.len()).ok()?;
        let digits = format!("{int_part}{frac_part}");
        let unscaled: i128 = if digits.is_empty() {
            0
        } else {
            digits.parse().ok()?
        };
        Some(Self::Number {
            unscaled: if negative { -unscaled } else { unscaled },
            scale,
        })
    }

    /// A VARCHAR value.
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text(s.into())
    }

    /// A VARCHAR value, or NULL when `s` is `None`.
    pub fn opt_text(s: Option<impl Into<String>>) -> Self {
        s.map_or(Self::Null, |s| Self::Text(s.into()))
    }

    /// A `TIMESTAMP_LTZ` value from a [`crate::Timestamp`].
    #[must_use]
    pub fn timestamp_ltz(ts: crate::Timestamp) -> Self {
        Self::TimestampLtz(i128::from(ts.as_micros()) * 1000)
    }

    /// The narrowest type Snowflake gives this value as a literal, or `None` for NULL.
    ///
    /// `1` is `NUMBER(1, 0)`, `-2.5` is `NUMBER(2, 1)`, `0.5` is `NUMBER(2, 1)`,
    /// `'abc'` is `VARCHAR(3)`.
    #[must_use]
    pub fn literal_type(&self) -> Option<SfType> {
        match self {
            Self::Null => None,
            Self::Number { unscaled, scale } => {
                let digits = u8::try_from(unscaled.unsigned_abs().to_string().len()).unwrap_or(38);
                // At least one integer digit counts, even a zero: 0.5 is NUMBER(2, 1).
                let precision = digits.max(scale.saturating_add(1));
                Some(SfType::Number {
                    precision: precision.min(crate::types::MAX_NUMBER_PRECISION),
                    scale: *scale,
                })
            }
            Self::Float(_) => Some(SfType::Float),
            Self::Text(s) => Some(SfType::Varchar {
                length: u32::try_from(s.chars().count()).unwrap_or(u32::MAX).max(1),
            }),
            Self::Boolean(_) => Some(SfType::Boolean),
            Self::TimestampLtz(_) => Some(SfType::TimestampLtz { scale: 9 }),
            Self::TimestampNtz(_) => Some(SfType::TimestampNtz { scale: 9 }),
            Self::TimestampTz { .. } => Some(SfType::TimestampTz { scale: 9 }),
            Self::Date(_) => Some(SfType::Date),
            Self::Time(_) => Some(SfType::Time { scale: 9 }),
            Self::Binary(b) => Some(SfType::Binary {
                length: u32::try_from(b.len()).unwrap_or(u32::MAX).max(1),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(unscaled: i128, scale: u8) -> Value {
        Value::Number { unscaled, scale }
    }

    #[test]
    fn literal_number_precision_and_scale() {
        assert_eq!(
            num(1, 0).literal_type(),
            Some(SfType::Number {
                precision: 1,
                scale: 0
            })
        );
        assert_eq!(
            num(1250, 2).literal_type(),
            Some(SfType::Number {
                precision: 4,
                scale: 2
            })
        );
        // 0.5: the integer part counts as one digit even when it is zero.
        assert_eq!(
            num(5, 1).literal_type(),
            Some(SfType::Number {
                precision: 2,
                scale: 1
            })
        );
        assert_eq!(
            num(15, 4).literal_type(),
            Some(SfType::Number {
                precision: 5,
                scale: 4
            })
        );
        assert_eq!(
            num(-42, 0).literal_type(),
            Some(SfType::Number {
                precision: 2,
                scale: 0
            })
        );
        assert_eq!(
            num(0, 0).literal_type(),
            Some(SfType::Number {
                precision: 1,
                scale: 0
            })
        );
    }

    /// `(literal, unscaled, scale)` for numeric literals recorded from
    /// Snowflake (#93): typed by value, trailing fractional zeros dropped.
    const RECORDED: &[(&str, i128, u8)] = &[
        ("1", 1, 0),
        ("-2.50", -25, 1),
        ("1.5e3", 1500, 0),
        ("0.0", 0, 0),
        ("100.00", 100, 0),
        ("-0.10", -1, 1),
        ("0.5", 5, 1),
        ("1.50", 15, 1),
        ("1.0", 1, 0),
        ("007", 7, 0),
        ("1e3", 1000, 0),
        ("1.5e-3", 15, 4),
        ("1.0e0", 1, 0),
        ("2.5e1", 25, 0),
        ("1e20", 100_000_000_000_000_000_000, 0),
        ("12345678901234567890123", 12_345_678_901_234_567_890_123, 0),
    ];

    #[test]
    fn numeric_literals_are_exact_numbers_typed_by_value() {
        for &(text, unscaled, scale) in RECORDED {
            assert_eq!(
                Value::numeric_literal(text),
                Some(num(unscaled, scale)),
                "{text}"
            );
        }
    }

    #[test]
    fn numeric_literal_types_match_snowflake() {
        let ty = |text: &str| match Value::numeric_literal(text).and_then(|v| v.literal_type()) {
            Some(SfType::Number { precision, scale }) => (precision, scale),
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(ty("1"), (1, 0));
        assert_eq!(ty("-2.50"), (2, 1));
        assert_eq!(ty("1.5e3"), (4, 0));
        assert_eq!(ty("0.0"), (1, 0));
        assert_eq!(ty("100.00"), (3, 0));
        assert_eq!(ty("-0.10"), (2, 1));
        assert_eq!(ty("0.5"), (2, 1));
        assert_eq!(ty("1.50"), (2, 1));
        assert_eq!(ty("1.0"), (1, 0));
        assert_eq!(ty("007"), (1, 0));
        assert_eq!(ty("1e3"), (4, 0));
        assert_eq!(ty("1.5e-3"), (5, 4));
        assert_eq!(ty("1.0e0"), (1, 0));
        assert_eq!(ty("2.5e1"), (2, 0));
        assert_eq!(ty("1e20"), (21, 0));
        assert_eq!(ty("12345678901234567890123"), (23, 0));
    }

    #[test]
    fn numeric_literals_beyond_number_range_are_floats() {
        assert_eq!(Value::numeric_literal("1e38"), Some(Value::Float(1e38)));
        assert_eq!(Value::numeric_literal("-1e-40"), Some(Value::Float(-1e-40)));
        // 38 digits still fit.
        assert_eq!(
            Value::numeric_literal("1e37"),
            Some(num(10_i128.pow(37), 0))
        );
        assert_eq!(Value::numeric_literal("1e-37"), Some(num(1, 37)));
        assert_eq!(Value::numeric_literal("1e-38"), Some(Value::Float(1e-38)));
        // 39 significant digits.
        assert_eq!(
            Value::numeric_literal("1.23456789012345678901234567890123456789"),
            Some(Value::Float(1.234_567_890_123_456_7))
        );
        assert_eq!(
            Value::numeric_literal("99999999999999999999999999999999999999"),
            Some(num(99_999_999_999_999_999_999_999_999_999_999_999_999, 0))
        );
        assert_eq!(
            Value::numeric_literal("1e400"),
            Some(Value::Float(f64::INFINITY))
        );
        assert_eq!(
            Value::numeric_literal("-1e99999999999999999999"),
            Some(Value::Float(f64::NEG_INFINITY))
        );
    }

    #[test]
    fn numeric_literal_rejects_malformed_text() {
        for text in [
            "", "-", ".", "e3", "1e", "1e+", "1.2.3", "1x", "--1", "1e3.5",
        ] {
            assert_eq!(Value::numeric_literal(text), None, "{text:?}");
        }
        assert_eq!(Value::numeric_literal(".5"), Some(num(5, 1)));
        assert_eq!(Value::numeric_literal("5."), Some(num(5, 0)));
        assert_eq!(Value::numeric_literal("-0.0"), Some(num(0, 0)));
        assert_eq!(Value::numeric_literal("1E+2"), Some(num(100, 0)));
    }

    #[test]
    fn literal_text_and_others() {
        assert_eq!(
            Value::Text("abc".into()).literal_type(),
            Some(SfType::Varchar { length: 3 })
        );
        assert_eq!(Value::Boolean(true).literal_type(), Some(SfType::Boolean));
        assert_eq!(Value::Null.literal_type(), None);
    }
}
