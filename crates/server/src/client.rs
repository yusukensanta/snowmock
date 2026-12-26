//! Which client sent a request, for the few answers that depend on it.
//!
//! Every client gets the same answers, with these exceptions for drivers that
//! can't use what the others can:
//!
//! - **File transfers.** The Python connector before 5 (#480) and the JDBC
//!   driver put `https://` before the `endPoint` of a `PUT` or `GET` answer
//!   when it starts with `http://`. Without an access token they use a URL
//!   for each file instead, as it is.
//! - **Error codes.** A code that isn't a number makes the Python connector
//!   before 5 raise `ValueError` and the Go driver return the error of its
//!   conversion, so the message is lost. The JDBC driver shows it as 0.
//!
//! - **`AUTOCOMMIT`.** The JDBC driver can't log in without it among the
//!   parameters of the answer. The others don't get it: with it, the Python
//!   connector no longer commits an open transaction at the end of a `with`
//!   block, and whether that is what happens on Snowflake isn't recorded.
//!
//! Drivers name themselves in the `User-Agent` of every request, so nothing
//! has to be remembered from the login.

use std::convert::Infallible;
use std::future::{Future, ready};

use axum::extract::FromRequestParts;
use axum::http::header::USER_AGENT;
use axum::http::request::Parts;
use snowmock_core::SfError;

/// The code that the Python connector from 5 on shows for one that isn't a
/// number, so that the other drivers show the same.
const NOT_A_NUMBER: &str = "000013";

/// What the answers to a client depend on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Client {
    /// Transfers files by a URL for each one, not by the endpoint.
    pub(crate) presigned_urls: bool,
    /// Reads error codes as numbers.
    numeric_codes: bool,
    /// The JDBC driver: reads the session's `AUTOCOMMIT` from the answers, and
    /// asks for each upload with the file's whole name in the stage, which
    /// can have directories (`uploadStream`).
    pub(crate) jdbc: bool,
}

impl Client {
    fn from_user_agent(user_agent: &str) -> Self {
        // `PythonConnector/4.8.1 (Linux-…) CPython/3.12.3`
        let (name, rest) = user_agent.split_once('/').unwrap_or_default();
        let major = rest.split('.').next().and_then(|m| m.parse::<u32>().ok());
        let (presigned_urls, numeric_codes) = match (name, major) {
            ("PythonConnector", Some(..5)) | ("JDBC", _) => (true, true),
            ("Go", _) => (false, true),
            _ => (false, false),
        };
        Self {
            presigned_urls,
            numeric_codes,
            jdbc: name == "JDBC",
        }
    }

    /// `err` in a form that this client can show: with a code that is a
    /// number if it needs one, and snowmock's own code in the message.
    pub(crate) fn readable(self, err: &SfError) -> SfError {
        if !self.numeric_codes || err.code.parse::<u32>().is_ok() {
            return err.clone();
        }
        SfError::new(
            NOT_A_NUMBER,
            &err.sqlstate,
            format!("{}: {}", err.code, err.message),
        )
    }
}

impl<S: Sync> FromRequestParts<S> for Client {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, Infallible>> + Send {
        let user_agent = parts.headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
        ready(Ok(Self::from_user_agent(user_agent.unwrap_or_default())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_get_what_they_can_use() {
        for (user_agent, presigned_urls, numeric_codes) in [
            (
                "PythonConnector/4.8.1 (Linux-6.8-x86_64) CPython/3.12.3",
                true,
                true,
            ),
            ("PythonConnector/3.17.0", true, true),
            ("PythonConnector/5.4.0 (Linux) CPython/3.12.3", false, false),
            ("PythonConnector/10.0.0", false, false),
            ("PythonConnector/", false, false),
            ("JDBC/4.4.2 (Linux 6.8) JAVA/21.0.2", true, true),
            ("Go/2.4.1 (linux-amd64)", false, true),
            ("JavaScript/3.5.0 (linux-x64) NodeJS/22.0.0", false, false),
            ("", false, false),
        ] {
            let expected = Client {
                presigned_urls,
                numeric_codes,
                jdbc: user_agent.starts_with("JDBC"),
            };
            assert_eq!(
                Client::from_user_agent(user_agent),
                expected,
                "{user_agent}"
            );
        }
    }
}
