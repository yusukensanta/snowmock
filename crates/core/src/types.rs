//! Snowflake's logical data types.
//!
//! Every crate describes columns with [`SfType`]; the interface layer maps it
//! to what the client speaks, and `Display` prints it the way `DESCRIBE TABLE`
//! does (`NUMBER(38,0)`, `VARCHAR(16777216)`, `TIMESTAMP_NTZ(9)`).

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Mutex, PoisonError};

/// The largest precision a Snowflake NUMBER can have.
pub const MAX_NUMBER_PRECISION: u8 = 38;
/// Length of a VARCHAR declared without one (16 MiB characters).
pub const MAX_VARCHAR_LENGTH: u32 = 16_777_216;
/// Length of a BINARY declared without one (8 MiB bytes).
pub const MAX_BINARY_LENGTH: u32 = 8_388_608;
/// The longest length that a VARCHAR can be written with.
pub const LONGEST_VARCHAR: u32 = 134_217_728;
/// The longest length that a BINARY can be written with.
pub const LONGEST_BINARY: u32 = 67_108_864;
/// Fractional-second digits when TIME or TIMESTAMP is declared without a scale.
pub const DEFAULT_TIME_SCALE: u8 = 9;

/// A Snowflake column type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SfType {
    /// `NUMBER(precision, scale)`; INT is `NUMBER(38, 0)`.
    Number {
        /// Total number of digits (1..=38).
        precision: u8,
        /// Digits after the decimal point (0..=precision).
        scale: u8,
    },
    /// `FLOAT` (IEEE 754 double).
    Float,
    /// `VARCHAR(length)`; length is in characters.
    Varchar {
        /// Maximum length in characters.
        length: u32,
    },
    /// `BINARY(length)`; length is in bytes.
    Binary {
        /// Maximum length in bytes.
        length: u32,
    },
    /// `BOOLEAN`.
    Boolean,
    /// `DATE`.
    Date,
    /// `TIME(scale)`.
    Time {
        /// Fractional-second digits (0..=9).
        scale: u8,
    },
    /// `TIMESTAMP_NTZ(scale)`: wall-clock time, no time zone.
    TimestampNtz {
        /// Fractional-second digits (0..=9).
        scale: u8,
    },
    /// `TIMESTAMP_LTZ(scale)`: an instant, shown in the session time zone.
    TimestampLtz {
        /// Fractional-second digits (0..=9).
        scale: u8,
    },
    /// `TIMESTAMP_TZ(scale)`: an instant with its own offset.
    TimestampTz {
        /// Fractional-second digits (0..=9).
        scale: u8,
    },
    /// `VARIANT`.
    Variant,
    /// `OBJECT`.
    Object,
    /// `ARRAY`.
    Array,
    /// `UUID`.
    Uuid,
    /// The stored type of a column that this version doesn't know, as it is
    /// written in the catalog ([`SfType::stored`]). It can be listed, but no
    /// value of it can be read or written.
    Unknown(&'static str),
}

impl SfType {
    /// `NUMBER(38, 0)`, the type Snowflake uses for INT, BIGINT and friends.
    pub const INTEGER: Self = Self::Number {
        precision: MAX_NUMBER_PRECISION,
        scale: 0,
    };
    /// `VARCHAR(16777216)`, the type of an unbounded string.
    pub const TEXT: Self = Self::Varchar {
        length: MAX_VARCHAR_LENGTH,
    };

    /// The type that the catalog keeps as `text`: [`SfType::Unknown`] for one
    /// that this version can't read, which a later version wrote.
    #[must_use]
    pub fn stored(text: &str) -> Self {
        text.parse().unwrap_or_else(|_| Self::Unknown(kept(text)))
    }
}

/// `text` for as long as the process runs. Each is kept once, and there are as
/// many as the catalog has unknown types.
fn kept(text: &str) -> &'static str {
    static TEXTS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let mut texts = TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = texts.get(text) {
        return found;
    }
    let text: &'static str = Box::leak(text.into());
    texts.insert(text);
    text
}

impl fmt::Display for SfType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number { precision, scale } => write!(f, "NUMBER({precision},{scale})"),
            Self::Float => f.write_str("FLOAT"),
            Self::Varchar { length } => write!(f, "VARCHAR({length})"),
            Self::Binary { length } => write!(f, "BINARY({length})"),
            Self::Boolean => f.write_str("BOOLEAN"),
            Self::Date => f.write_str("DATE"),
            Self::Time { scale } => write!(f, "TIME({scale})"),
            Self::TimestampNtz { scale } => write!(f, "TIMESTAMP_NTZ({scale})"),
            Self::TimestampLtz { scale } => write!(f, "TIMESTAMP_LTZ({scale})"),
            Self::TimestampTz { scale } => write!(f, "TIMESTAMP_TZ({scale})"),
            Self::Variant => f.write_str("VARIANT"),
            Self::Object => f.write_str("OBJECT"),
            Self::Array => f.write_str("ARRAY"),
            Self::Uuid => f.write_str("UUID"),
            Self::Unknown(text) => f.write_str(text),
        }
    }
}

impl std::str::FromStr for SfType {
    type Err = String;

    /// Parses the form produced by `Display` (used to persist column types).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (name, args) = match s.split_once('(') {
            Some((n, rest)) => (
                n,
                rest.strip_suffix(')')
                    .ok_or_else(|| format!("bad type {s}"))?,
            ),
            None => (s, ""),
        };
        let nums: Vec<u32> = if args.is_empty() {
            Vec::new()
        } else {
            args.split(',')
                .map(|a| {
                    a.trim()
                        .parse::<u32>()
                        .map_err(|e| format!("bad type {s}: {e}"))
                })
                .collect::<Result<_, _>>()?
        };
        let small = |i: usize| -> Result<u8, String> {
            nums.get(i)
                .and_then(|n| u8::try_from(*n).ok())
                .ok_or_else(|| format!("bad type {s}"))
        };
        let big = |i: usize| nums.get(i).copied().ok_or_else(|| format!("bad type {s}"));
        Ok(match name {
            "NUMBER" => Self::Number {
                precision: small(0)?,
                scale: small(1)?,
            },
            "FLOAT" => Self::Float,
            "VARCHAR" => Self::Varchar { length: big(0)? },
            "BINARY" => Self::Binary { length: big(0)? },
            "BOOLEAN" => Self::Boolean,
            "DATE" => Self::Date,
            "TIME" => Self::Time { scale: small(0)? },
            "TIMESTAMP_NTZ" => Self::TimestampNtz { scale: small(0)? },
            "TIMESTAMP_LTZ" => Self::TimestampLtz { scale: small(0)? },
            "TIMESTAMP_TZ" => Self::TimestampTz { scale: small(0)? },
            "VARIANT" => Self::Variant,
            "OBJECT" => Self::Object,
            "ARRAY" => Self::Array,
            "UUID" => Self::Uuid,
            _ => return Err(format!("unknown type {s}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn parses_what_it_displays() {
        for t in [
            SfType::INTEGER,
            SfType::Number {
                precision: 10,
                scale: 2,
            },
            SfType::Float,
            SfType::TEXT,
            SfType::Binary { length: 16 },
            SfType::Boolean,
            SfType::Date,
            SfType::Time { scale: 3 },
            SfType::TimestampNtz { scale: 9 },
            SfType::TimestampLtz { scale: 6 },
            SfType::TimestampTz { scale: 0 },
            SfType::Variant,
            SfType::Object,
            SfType::Array,
            SfType::Uuid,
        ] {
            assert_eq!(t.to_string().parse::<SfType>().unwrap(), t);
        }
        assert!("NOPE".parse::<SfType>().is_err());
    }

    #[test]
    fn an_unknown_stored_type_stays_as_it_is_written() {
        assert_eq!(SfType::stored("DATE"), SfType::Date);
        for text in ["HOLOGRAM", "HOLOGRAM(7)", "NUMBER(many)"] {
            let ty = SfType::stored(text);
            assert_eq!(ty, SfType::Unknown(text));
            assert_eq!(ty.to_string(), text);
            assert!(text.parse::<SfType>().is_err());
        }
    }

    #[test]
    fn displays_like_describe_table() {
        assert_eq!(SfType::INTEGER.to_string(), "NUMBER(38,0)");
        assert_eq!(SfType::TEXT.to_string(), "VARCHAR(16777216)");
        assert_eq!(
            SfType::TimestampNtz { scale: 9 }.to_string(),
            "TIMESTAMP_NTZ(9)"
        );
        assert_eq!(SfType::Variant.to_string(), "VARIANT");
    }
}
