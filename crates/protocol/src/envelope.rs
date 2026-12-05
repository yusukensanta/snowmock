//! The response envelope shared by every endpoint.
//!
//! Drivers check `success` first. When it is `false` they build an error from
//! `code`, `message` and `data.sqlState`, so an error response must carry all
//! three (the Node.js driver reads exactly these fields).

use serde::{Deserialize, Serialize};
use snowmock_core::SfError;

/// `{"data": …, "code": …, "message": …, "success": …}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope<T> {
    /// Endpoint-specific payload; error details when `success` is `false`.
    pub data: Option<T>,
    /// Snowflake error code (`"002003"`) or a progress code such as `"333333"`.
    pub code: Option<String>,
    /// Human-readable message.
    pub message: Option<String>,
    /// Whether the operation succeeded.
    pub success: bool,
}

impl<T> Envelope<T> {
    /// A successful response carrying `data`.
    pub fn ok(data: T) -> Self {
        Self {
            data: Some(data),
            code: None,
            message: None,
            success: true,
        }
    }
}

impl Envelope<()> {
    /// A successful response with no payload (heartbeat, session close).
    #[must_use]
    pub fn empty_ok() -> Self {
        Self {
            data: None,
            code: None,
            message: None,
            success: true,
        }
    }
}

/// Error details sent in `data` when `success` is `false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorData {
    /// Whether the failure is Snowflake's fault rather than the user's.
    pub internal_error: bool,
    /// Same value as the envelope's `code`.
    pub error_code: String,
    /// Always 0 in snowmock; Snowflake uses it for retried requests.
    pub age: u32,
    /// Five-character SQLSTATE; drivers expose it as `sqlState`.
    pub sql_state: String,
    /// Query id when the error belongs to a query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    /// Line of the error in the SQL text, or -1 when unknown.
    pub line: i32,
    /// Column of the error in the SQL text, or -1 when unknown.
    pub pos: i32,
}

impl Envelope<ErrorData> {
    /// A failed response built from a Snowflake-style error.
    #[must_use]
    pub fn error(err: &SfError, query_id: Option<String>) -> Self {
        Self {
            data: Some(ErrorData {
                internal_error: err.code.starts_with("SNOWMOCK-05"),
                error_code: err.code.clone(),
                age: 0,
                sql_state: err.sqlstate.clone(),
                query_id,
                line: -1,
                pos: -1,
            }),
            code: Some(err.code.clone()),
            message: Some(err.message.clone()),
            success: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_envelope_matches_driver_expectations() {
        let err = SfError::new(
            "002003",
            "42S02",
            "SQL compilation error:\nObject 'T' does not exist or not authorized.",
        );
        let env = Envelope::error(&err, Some("01b0-0000".into()));
        insta::assert_json_snapshot!(env);
    }

    #[test]
    fn empty_ok_has_null_data() {
        insta::assert_json_snapshot!(Envelope::empty_ok(), @r#"
        {
          "data": null,
          "code": null,
          "message": null,
          "success": true
        }
        "#);
    }
}
