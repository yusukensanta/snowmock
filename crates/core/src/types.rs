//! Snowflake's logical data types.
//!
//! Only the types that M1 needs are modelled so far; the rest arrive with the
//! storage and SQL milestones. Every crate describes columns with [`SfType`],
//! and the interface layer maps it to whatever the client speaks.

/// The largest precision a Snowflake NUMBER can have.
pub const MAX_NUMBER_PRECISION: u8 = 38;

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
    /// `BOOLEAN`.
    Boolean,
}

impl SfType {
    /// `NUMBER(38, 0)`, the type Snowflake uses for INT, BIGINT and friends.
    pub const INTEGER: Self = Self::Number {
        precision: MAX_NUMBER_PRECISION,
        scale: 0,
    };
}
