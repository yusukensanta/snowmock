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
    /// A DATE, in days since 1970-01-01.
    Date(i32),
    /// A TIME, in nanoseconds since midnight.
    Time(i64),
    /// A BINARY value.
    Binary(Vec<u8>),
}

impl Value {
    /// Parses decimal text exactly (`12.50`, `-3`): a NUMBER, or a FLOAT when it
    /// has an exponent (`1e3`), as Snowflake types numeric literals.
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
    /// `1` is `NUMBER(1, 0)`, `12.50` is `NUMBER(4, 2)`, `'abc'` is `VARCHAR(3)`.
    #[must_use]
    pub fn literal_type(&self) -> Option<SfType> {
        match self {
            Self::Null => None,
            Self::Number { unscaled, scale } => {
                let digits = u8::try_from(unscaled.unsigned_abs().to_string().len()).unwrap_or(38);
                // A leading-zero value such as 0.5 has precision equal to its scale.
                let precision = if *unscaled == 0 { 1 } else { digits }.max(*scale).max(1);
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
        assert_eq!(
            num(5, 1).literal_type(),
            Some(SfType::Number {
                precision: 1,
                scale: 1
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
