//! The wire format that official Snowflake drivers speak.
//!
//! Snowflake does not document this protocol. Everything here was derived from
//! the open-source drivers (the Node.js driver first) and will be checked
//! against traffic recorded from a real account (`fixtures/protocol/`, issue #15).
//!
//! Every endpoint answers with the same [`envelope::Envelope`]:
//! `{"data": …, "code": …, "message": …, "success": …}`. Request bodies arrive
//! gzip-compressed (`Content-Encoding: gzip`); decompression is the server's job.
//!
//! | Endpoint                          | Request                    | Response data                |
//! |-----------------------------------|----------------------------|------------------------------|
//! | `POST /session/v1/login-request`  | [`login::LoginRequest`]    | [`login::LoginResponseData`] |
//! | `POST /queries/v1/query-request`  | [`query::QueryRequest`]    | [`query::QueryResponseData`] |
//! | `POST /session/heartbeat`         | empty                      | none                         |
//! | `POST /session?delete=true`       | empty                      | none                         |
//!
//! Result values travel as a JSON `rowset` of strings; [`encode`] turns typed
//! values into exactly the strings the drivers decode, and [`rowtype`] describes
//! the columns.

pub mod encode;
pub mod envelope;
pub mod login;
pub mod query;
pub mod rowtype;

pub use envelope::{Envelope, ErrorData};
pub use rowtype::{ColumnMeta, SfTypeName};

/// A `{"name": …, "value": …}` pair, used for session parameters in login and
/// query responses.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NameValue {
    /// Parameter name, for example `TIMEZONE`.
    pub name: String,
    /// Parameter value; Snowflake sends strings, numbers and booleans.
    pub value: serde_json::Value,
}

impl NameValue {
    /// Builds a parameter entry.
    pub fn new(name: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}
