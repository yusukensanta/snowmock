//! Which client sent a request, for the few answers that depend on it.
//!
//! Every client gets the same answers, with these exceptions for drivers that
//! can't use what the others can (#480): the Python connector before 5, the
//! JDBC driver and the Go driver. The Node.js driver differs where it
//! is named.
//!
//! - **File transfers.** They put `https://` before the `endPoint` of a `PUT`
//!   or `GET` answer when it starts with `http://`. Without an access token
//!   they use a URL for each file instead, as it is.
//! - **Locations.** The Node.js driver puts the `location` of the answer to a
//!   `PUT` into a URL as it is, where the others escape a `%` in it.
//! - **`GET` with Node.js.** The driver uses the `endPoint`, but reads a URL
//!   for each file from the answer without looking whether there is one. It
//!   also takes an ordinary, empty result for a transfer and fails, so a
//!   `GET` that finds nothing is answered as a transfer of no files.
//! - **Error codes.** A code that isn't a number makes the Python connector
//!   raise `ValueError` and the Go driver return the error of its conversion,
//!   so the message is lost. The JDBC driver shows it as 0.
//! - **`AUTOCOMMIT`.** The JDBC driver can't log in without it among the
//!   parameters of the answer. The others don't get it: with it, the Python
//!   connector no longer commits an open transaction at the end of a `with`
//!   block, and whether that is what happens on Snowflake isn't recorded.
//!
//! Drivers name themselves in the `User-Agent` of every request, so nothing
//! has to be remembered from the login.

use std::convert::Infallible;
use std::future::{Future, ready};
use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::extract::FromRequestParts;
use axum::http::header::USER_AGENT;
use axum::http::request::Parts;
use snowmock_core::SfError;

/// The code that the Python connector from 5 on shows for one that isn't a
/// number, so that the other drivers show the same.
const NOT_A_NUMBER: &str = "000013";

/// The drivers whose answers differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Client {
    /// The Python connector, in a version before 5.
    OldPython,
    /// The JDBC driver.
    Jdbc,
    /// The Go driver, which the Terraform provider uses too.
    Go {
        /// Paths have backslashes there, which are escapes elsewhere.
        windows: bool,
    },
    /// The Node.js driver.
    Node,
    /// Any other client.
    Other,
}

impl Client {
    fn from_user_agent(user_agent: &str) -> Self {
        // `PythonConnector/4.8.1 (Linux-…) CPython/3.12.3`
        let (name, rest) = user_agent.split_once('/').unwrap_or_default();
        let major = rest.split('.').next().and_then(|m| m.parse::<u32>().ok());
        match (name, major) {
            ("PythonConnector", Some(..5)) => Self::OldPython,
            ("JDBC", _) => Self::Jdbc,
            ("Go", _) => Self::Go {
                windows: rest.contains("(windows-"),
            },
            ("JavaScript", _) => Self::Node,
            _ => Self::Other,
        }
    }

    /// Whether it transfers files by a URL for each one, not by the endpoint.
    pub(crate) fn presigned_urls(self) -> bool {
        matches!(self, Self::OldPython | Self::Jdbc | Self::Go { .. })
    }

    /// Whether it makes a URL of a location without escaping it.
    pub(crate) fn unescaped_locations(self) -> bool {
        self == Self::Node
    }

    /// Whether the answer to a `GET` has a URL for each file.
    pub(crate) fn download_urls(self) -> bool {
        self.presigned_urls() || self == Self::Node
    }

    /// Whether it takes the answer to the `GET` in `sql` for a transfer, also
    /// when there is no file. The Node.js driver does when the text begins
    /// with the word, so not after a comment.
    pub(crate) fn always_transfers(self, sql: &str) -> bool {
        let word = sql.trim_start().get(..3);
        self == Self::Node && word.is_some_and(|word| word.eq_ignore_ascii_case("GET"))
    }

    /// Whether it reads error codes as numbers.
    fn numeric_codes(self) -> bool {
        self.presigned_urls()
    }

    /// `err` in a form that this client can show: with a code that is a
    /// number if it needs one, and snowmock's own code in the message.
    pub(crate) fn readable(self, err: &SfError) -> SfError {
        if !self.numeric_codes() || err.code.parse::<u32>().is_ok() {
            return err.clone();
        }
        SfError::new(
            NOT_A_NUMBER,
            &err.sqlstate,
            format!("{}: {}", err.code, err.message),
        )
    }
}

/// The address a request came from, when the server knows it.
pub(crate) struct PeerAddress(pub(crate) Option<String>);

impl<S: Sync> FromRequestParts<S> for PeerAddress {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, Infallible>> + Send {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        ready(Ok(Self(
            peer.map(|peer| peer.0.ip().to_canonical().to_string()),
        )))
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
    fn drivers_are_known_by_their_user_agent() {
        for (user_agent, client) in [
            (
                "PythonConnector/4.8.1 (Linux-6.8-x86_64) CPython/3.12.3",
                Client::OldPython,
            ),
            ("PythonConnector/3.17.0", Client::OldPython),
            (
                "PythonConnector/5.4.0 (Linux) CPython/3.12.3",
                Client::Other,
            ),
            ("PythonConnector/10.0.0", Client::Other),
            ("PythonConnector/", Client::Other),
            ("JDBC/4.4.2 (Linux 6.8) JAVA/21.0.2", Client::Jdbc),
            (
                "Go/2.4.1 (linux-amd64) gc/go1.27.5",
                Client::Go { windows: false },
            ),
            (
                "Go/2.4.1 (windows-amd64) gc/go1.27.5",
                Client::Go { windows: true },
            ),
            ("JavaScript/3.5.0 (linux-x64) NodeJS/22.0.0", Client::Node),
            ("", Client::Other),
        ] {
            assert_eq!(Client::from_user_agent(user_agent), client, "{user_agent}");
        }
    }
}
