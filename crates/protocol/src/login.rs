//! `POST /session/v1/login-request`.
//!
//! The URL query string carries the requested context (`warehouse`,
//! `databaseName`, `schemaName`, `roleName`) plus a `requestId`; the body
//! carries the client identity and credentials under `data`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::NameValue;

/// URL query parameters of a login request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginQuery {
    /// Client-generated request id (absent in some driver test modes).
    pub request_id: Option<String>,
    /// Warehouse to use, if the client asked for one.
    pub warehouse: Option<String>,
    /// Database to use.
    pub database_name: Option<String>,
    /// Schema to use.
    pub schema_name: Option<String>,
    /// Role to use.
    pub role_name: Option<String>,
}

/// Login request body: `{"data": {...}}`.
#[derive(Debug, Clone, Deserialize)]
pub struct LoginRequest {
    /// The login fields.
    pub data: LoginRequestData,
}

/// Fields of a login request. Unknown fields are ignored so newer drivers keep working.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub struct LoginRequestData {
    /// Driver name, for example `JavaScript`.
    pub client_app_id: Option<String>,
    /// Driver version, for example `3.4.1`.
    pub client_app_version: Option<String>,
    /// Account identifier from the connection options.
    pub account_name: Option<String>,
    /// User name.
    pub login_name: Option<String>,
    /// Password for `SNOWFLAKE` (default) authentication. Never logged.
    pub password: Option<String>,
    /// Authenticator; absent means user and password.
    pub authenticator: Option<String>,
    /// Session parameters the client wants set (for example `QUERY_TAG`), in
    /// the order they were sent: when a name appears twice (in any case), the
    /// later one counts.
    #[serde(default, deserialize_with = "entries_in_order")]
    pub session_parameters: Vec<(String, serde_json::Value)>,
    /// Client platform details; kept for logging and `LOGIN_HISTORY`.
    #[serde(default)]
    pub client_environment: serde_json::Value,
}

// Hand-written so the password can never reach a log line.
impl fmt::Debug for LoginRequestData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequestData")
            .field("client_app_id", &self.client_app_id)
            .field("client_app_version", &self.client_app_version)
            .field("account_name", &self.account_name)
            .field("login_name", &self.login_name)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("authenticator", &self.authenticator)
            .field("session_parameters", &self.session_parameters)
            .finish_non_exhaustive()
    }
}

/// A JSON object as its entries in the order they were sent. A map type would
/// sort them (or keep only one per key), losing which came last.
fn entries_in_order<'de, D>(deserializer: D) -> Result<Vec<(String, serde_json::Value)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Entries;
    impl<'de> serde::de::Visitor<'de> for Entries {
        type Value = Vec<(String, serde_json::Value)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object of session parameters")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
            while let Some(entry) = map.next_entry()? {
                entries.push(entry);
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Entries)
}

/// The session context reported back after login.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    /// Current database, if any.
    pub database_name: Option<String>,
    /// Current schema, if any.
    pub schema_name: Option<String>,
    /// Current warehouse, if any.
    pub warehouse_name: Option<String>,
    /// Current role.
    pub role_name: Option<String>,
}

/// `data` of a successful login response.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponseData {
    /// Session token; sent back as `Authorization: Snowflake Token="…"`.
    pub token: String,
    /// Session token lifetime.
    pub validity_in_seconds: u64,
    /// Master token, used to renew the session token.
    pub master_token: String,
    /// Master token lifetime.
    pub master_validity_in_seconds: u64,
    /// Display name of the user.
    pub display_user_name: String,
    /// Server version string.
    pub server_version: String,
    /// Whether this is the user's first login.
    pub first_login: bool,
    /// Not used by snowmock.
    pub rem_me_token: Option<String>,
    /// Not used by snowmock.
    pub rem_me_validity_in_seconds: u64,
    /// Seconds between client health checks.
    pub health_check_interval: u64,
    /// Not used by snowmock.
    pub new_client_for_upgrade: Option<String>,
    /// Numeric session id.
    pub session_id: u64,
    /// Session parameters the client should apply (time zone, formats, …).
    pub parameters: Vec<NameValue>,
    /// Current context after login.
    pub session_info: SessionInfo,
    /// Not used by snowmock (SSO token caching).
    pub id_token: Option<String>,
    /// Not used by snowmock.
    pub id_token_validity_in_seconds: u64,
    /// Not used by snowmock (MFA token caching).
    pub mfa_token: Option<String>,
    /// Not used by snowmock.
    pub mfa_token_validity_in_seconds: u64,
}

impl LoginResponseData {
    /// A response with snowmock's defaults for everything but the identity and tokens.
    #[must_use]
    pub fn new(
        token: String,
        master_token: String,
        session_id: u64,
        user: &str,
        session_info: SessionInfo,
        parameters: Vec<NameValue>,
    ) -> Self {
        Self {
            token,
            validity_in_seconds: 3600,
            master_token,
            master_validity_in_seconds: 14_400,
            display_user_name: user.to_string(),
            server_version: concat!("snowmock-", env!("CARGO_PKG_VERSION")).to_string(),
            first_login: false,
            rem_me_token: None,
            rem_me_validity_in_seconds: 0,
            health_check_interval: 45,
            new_client_for_upgrade: None,
            session_id,
            parameters,
            session_info,
            id_token: None,
            id_token_validity_in_seconds: 0,
            mfa_token: None,
            mfa_token_validity_in_seconds: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Envelope;

    /// Shape of the body the Node.js driver sends (built in its `services/sf.js`).
    const NODE_LOGIN_BODY: &str = r#"{
      "data": {
        "CLIENT_APP_ID": "JavaScript",
        "CLIENT_APP_VERSION": "3.4.1",
        "ACCOUNT_NAME": "snowmock",
        "LOGIN_NAME": "alice",
        "PASSWORD": "not-a-real-secret",
        "CLIENT_ENVIRONMENT": { "OS": "Linux", "NODE_VERSION": "24.0.0" },
        "SESSION_PARAMETERS": { "CLIENT_SESSION_KEEP_ALIVE": false },
        "SOME_FUTURE_FIELD": 1
      }
    }"#;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn parses_node_login_body_and_ignores_unknown_fields() {
        let req: LoginRequest = serde_json::from_str(NODE_LOGIN_BODY).unwrap();
        assert_eq!(req.data.login_name.as_deref(), Some("alice"));
        assert_eq!(req.data.client_app_id.as_deref(), Some("JavaScript"));
        assert_eq!(
            req.data.session_parameters,
            [(
                "CLIENT_SESSION_KEEP_ALIVE".to_string(),
                serde_json::json!(false)
            )]
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn keeps_session_parameters_in_the_order_sent() {
        let body = r#"{"data": {"SESSION_PARAMETERS":
            {"timezone": "Asia/Tokyo", "TIMEZONE": "Europe/Paris", "timezone": "UTC"}}}"#;
        let req: LoginRequest = serde_json::from_str(body).unwrap();
        let names: Vec<&str> = req
            .data
            .session_parameters
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["timezone", "TIMEZONE", "timezone"]);
        assert_eq!(req.data.session_parameters[2].1, serde_json::json!("UTC"));
        let none: LoginRequest = serde_json::from_str(r#"{"data": {}}"#).unwrap();
        assert_eq!(none.data.session_parameters, Vec::new());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn debug_output_redacts_the_password() {
        let req: LoginRequest = serde_json::from_str(NODE_LOGIN_BODY).unwrap();
        let shown = format!("{:?}", req.data);
        assert!(!shown.contains("not-a-real-secret"));
        assert!(shown.contains("<redacted>"));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn parses_login_query_string_fields() {
        let q: LoginQuery = serde_json::from_value(serde_json::json!({
            "requestId": "8a1b", "warehouse": "WH", "databaseName": "DB", "roleName": "SYSADMIN"
        }))
        .unwrap();
        assert_eq!(q.database_name.as_deref(), Some("DB"));
        assert_eq!(q.schema_name, None);
    }

    #[test]
    fn login_response_shape() {
        let data = LoginResponseData::new(
            "session-token".into(),
            "master-token".into(),
            42,
            "ALICE",
            SessionInfo {
                database_name: Some("DB".into()),
                schema_name: Some("PUBLIC".into()),
                warehouse_name: None,
                role_name: Some("PUBLIC".into()),
            },
            vec![NameValue::new("TIMEZONE", "America/Los_Angeles")],
        );
        insta::assert_json_snapshot!(Envelope::ok(data), {
            ".data.serverVersion" => "[version]"
        });
    }
}
