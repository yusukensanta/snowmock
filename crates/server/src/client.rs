//! Which client sent a request, for the few answers that depend on it.
//!
//! Every client gets the same answers, with one exception: versions of the
//! Python connector before 5, which are plain Python, can't use two things
//! that the later ones can (#480):
//!
//! - the `endPoint` of a `PUT` or `GET` answer when it starts with `http://`:
//!   they put `https://` before it. Without an access token they use a URL
//!   for each file instead, as it is.
//! - an error code that isn't a number: they raise `ValueError` for it, and
//!   the message is lost.
//!
//! The connector names itself in the `User-Agent` of every request, so
//! nothing has to be remembered from the login.

use std::convert::Infallible;
use std::future::{Future, ready};

use axum::extract::FromRequestParts;
use axum::http::header::USER_AGENT;
use axum::http::request::Parts;
use snowmock_core::SfError;

/// The code that later versions of the connector show for one that isn't a
/// number, so that both raise the same `errno`.
const NOT_A_NUMBER: &str = "000013";

/// What the answers to a client depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Client {
    /// The Python connector, in a version before 5.
    pub(crate) old_python_connector: bool,
}

impl Client {
    fn from_user_agent(user_agent: &str) -> Self {
        // `PythonConnector/4.8.1 (Linux-…) CPython/3.12.3`
        let major = user_agent
            .strip_prefix("PythonConnector/")
            .and_then(|version| version.split('.').next())
            .and_then(|major| major.parse::<u32>().ok());
        Self {
            old_python_connector: major.is_some_and(|major| major < 5),
        }
    }

    /// `err` in a form that this client can show: with a code that is a
    /// number if it needs one, and snowmock's own code in the message.
    pub(crate) fn readable(self, err: &SfError) -> SfError {
        if !self.old_python_connector || err.code.parse::<u32>().is_ok() {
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
    fn only_python_connectors_before_5_are_old() {
        for (user_agent, old) in [
            (
                "PythonConnector/4.8.1 (Linux-6.8-x86_64) CPython/3.12.3",
                true,
            ),
            ("PythonConnector/3.17.0", true),
            ("PythonConnector/5.4.0 (Linux) CPython/3.12.3", false),
            ("PythonConnector/10.0.0", false),
            ("PythonConnector/", false),
            ("JavaScript/2.3.1 (linux-x64) NodeJS/22.0.0", false),
            ("Go/1.18.0 (linux-amd64)", false),
            ("", false),
        ] {
            let client = Client::from_user_agent(user_agent);
            assert_eq!(client.old_python_connector, old, "{user_agent}");
        }
    }
}
