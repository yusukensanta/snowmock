//! Snowflake-style errors.
//!
//! Every failure a client can see must carry the error code and SQLSTATE that
//! real Snowflake returns, because drivers and user code branch on them.
//! snowmock's own conditions use codes in a private `SNOWMOCK-xxxx` space.

/// Result alias used across snowmock.
pub type SfResult<T> = Result<T, SfError>;

/// An error as a Snowflake client would see it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code} ({sqlstate}): {message}")]
pub struct SfError {
    /// Snowflake error code, for example `002003`, or `SNOWMOCK-0001`.
    pub code: String,
    /// Five-character SQLSTATE, for example `42S02`.
    pub sqlstate: String,
    /// Human-readable message, worded like Snowflake's where one exists.
    pub message: String,
}

impl SfError {
    /// Builds an error from its parts.
    pub fn new(
        code: impl Into<String>,
        sqlstate: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            sqlstate: sqlstate.into(),
            message: message.into(),
        }
    }

    /// A feature that snowmock parses but does not support yet (fidelity level L0).
    pub fn not_supported(feature: impl std::fmt::Display) -> Self {
        Self::new(
            "SNOWMOCK-0001",
            "0A000",
            format!("{feature} is not supported by snowmock yet"),
        )
    }

    /// A failure inside snowmock that is not the user's fault.
    pub fn internal(detail: impl std::fmt::Display) -> Self {
        Self::new(
            "SNOWMOCK-0500",
            "XX000",
            format!("internal snowmock error: {detail}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_includes_code_and_sqlstate() {
        let e = SfError::not_supported("CREATE CORTEX SEARCH SERVICE");
        assert_eq!(
            e.to_string(),
            "SNOWMOCK-0001 (0A000): CREATE CORTEX SEARCH SERVICE is not supported by snowmock yet"
        );
    }
}
