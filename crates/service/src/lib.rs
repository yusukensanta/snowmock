//! Sessions and the query lifecycle.
//!
//! The service is transport-agnostic: the HTTP server (and later the in-process
//! Node addon) turns requests into calls on [`Service`], and maps the results
//! to the wire format. Nothing here knows about HTTP or JSON.
//!
//! Like Snowflake's cloud services layer, the service runs metadata-only work
//! itself; queries that need data will be handed to a warehouse from M2 on.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use snowmock_core::{Clock, Ident, SfError, SfResult, SfType, Timestamp, Value};
use snowmock_sql::{Compiled, ConstExpr, ContextFunction};

/// Length Snowflake reports for a VARCHAR with no declared length.
const MAX_VARCHAR: u32 = 16_777_216;

/// Who is logging in. snowmock accepts any password: it is a test tool, not a
/// security boundary (see SECURITY.md).
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    /// Account identifier sent by the client.
    pub account: Option<String>,
    /// User name.
    pub user: Option<String>,
}

/// Context the client asked for at login (all optional).
#[derive(Debug, Clone, Default)]
pub struct RequestedContext {
    /// Role to use.
    pub role: Option<String>,
    /// Warehouse to use.
    pub warehouse: Option<String>,
    /// Database to use.
    pub database: Option<String>,
    /// Schema to use.
    pub schema: Option<String>,
}

/// The current role, warehouse, database and schema of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    /// Current role; never empty (defaults to PUBLIC).
    pub role: String,
    /// Current warehouse, if any.
    pub warehouse: Option<String>,
    /// Current database, if any.
    pub database: Option<String>,
    /// Current schema, if any.
    pub schema: Option<String>,
}

#[derive(Debug)]
struct Session {
    id: u64,
    account: String,
    user: String,
    master_token: String,
    context: SessionContext,
    last_seen: Timestamp,
}

/// Result of a successful login.
#[derive(Debug, Clone)]
pub struct LoginOutcome {
    /// Token the client sends with every request.
    pub session_token: String,
    /// Token used to renew the session token.
    pub master_token: String,
    /// Numeric session id (`CURRENT_SESSION()`).
    pub session_id: u64,
    /// Canonical user name.
    pub user: String,
    /// Context after login.
    pub context: SessionContext,
}

/// One result column.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// Name as the client sees it.
    pub name: String,
    /// Type of the column.
    pub ty: SfType,
    /// Whether the column may contain NULL.
    pub nullable: bool,
}

/// What kind of statement ran; clients use it to tell queries from DML/DDL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    /// A row-returning query.
    Select,
}

/// Result of a successful statement.
#[derive(Debug, Clone)]
pub struct QueryOutcome {
    /// Query id, as it will appear in query history.
    pub query_id: String,
    /// Kind of statement.
    pub kind: StatementKind,
    /// Result columns.
    pub columns: Vec<Column>,
    /// Result rows.
    pub rows: Vec<Vec<Value>>,
    /// Session context after the statement.
    pub context: SessionContext,
    /// When the result was ready.
    pub finished_at: Timestamp,
}

/// A failed statement: the error plus the query id, which clients show to users.
#[derive(Debug, Clone)]
pub struct QueryError {
    /// What went wrong.
    pub error: SfError,
    /// Id of the failed query, when one was assigned.
    pub query_id: Option<String>,
}

impl From<SfError> for QueryError {
    fn from(error: SfError) -> Self {
        Self {
            error,
            query_id: None,
        }
    }
}

/// The session for a token that does not exist (never issued, or closed).
fn gone_session() -> SfError {
    SfError::new(
        "390111",
        "08003",
        "Session no longer exists.  New login required to access the service.",
    )
}

/// The snowmock service: sessions and statement execution.
#[derive(Debug)]
pub struct Service {
    clock: Arc<dyn Clock>,
    sessions: RwLock<HashMap<String, Arc<Mutex<Session>>>>,
    next_session_id: AtomicU64,
}

impl Service {
    /// Creates a service that reads time from `clock`.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            sessions: RwLock::new(HashMap::new()),
            next_session_id: AtomicU64::new(1),
        }
    }

    /// Opens a session.
    ///
    /// # Errors
    /// `390100` when no user name is given, as Snowflake does for bad credentials.
    pub fn login(
        &self,
        creds: &Credentials,
        requested: &RequestedContext,
    ) -> SfResult<LoginOutcome> {
        let user = creds
            .user
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| {
                SfError::new(
                    "390100",
                    "08004",
                    "Incorrect username or password was specified.",
                )
            })?;
        let canonical = |name: &Option<String>| {
            name.as_deref()
                .filter(|n| !n.is_empty())
                .map(|n| Ident::normalize(n).as_str().to_string())
        };
        let context = SessionContext {
            role: canonical(&requested.role).unwrap_or_else(|| "PUBLIC".to_string()),
            warehouse: canonical(&requested.warehouse),
            database: canonical(&requested.database),
            // A schema only makes sense inside a database.
            schema: canonical(&requested.database).and(canonical(&requested.schema)),
        };
        let session = Session {
            id: self.next_session_id.fetch_add(1, Ordering::Relaxed),
            account: Ident::normalize(creds.account.as_deref().unwrap_or("SNOWMOCK"))
                .as_str()
                .to_string(),
            user: Ident::normalize(user).as_str().to_string(),
            master_token: new_token(),
            context: context.clone(),
            last_seen: self.clock.now(),
        };
        let outcome = LoginOutcome {
            session_token: new_token(),
            master_token: session.master_token.clone(),
            session_id: session.id,
            user: session.user.clone(),
            context,
        };
        self.sessions
            .write()
            .map_err(|_| SfError::internal("session store poisoned"))?
            .insert(outcome.session_token.clone(), Arc::new(Mutex::new(session)));
        Ok(outcome)
    }

    fn session(&self, token: &str) -> SfResult<Arc<Mutex<Session>>> {
        self.sessions
            .read()
            .map_err(|_| SfError::internal("session store poisoned"))?
            .get(token)
            .cloned()
            .ok_or_else(gone_session)
    }

    /// Keeps a session alive.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn heartbeat(&self, token: &str) -> SfResult<()> {
        let session = self.session(token)?;
        let mut s = session
            .lock()
            .map_err(|_| SfError::internal("session poisoned"))?;
        s.last_seen = self.clock.now();
        Ok(())
    }

    /// Closes a session. Closing an unknown session succeeds, as drivers expect.
    ///
    /// # Errors
    /// Only on internal failures.
    pub fn close(&self, token: &str) -> SfResult<()> {
        self.sessions
            .write()
            .map_err(|_| SfError::internal("session store poisoned"))?
            .remove(token);
        Ok(())
    }

    /// Number of open sessions.
    #[must_use]
    pub fn open_sessions(&self) -> usize {
        self.sessions.read().map_or(0, |s| s.len())
    }

    /// Runs one SQL statement in the session identified by `token`.
    ///
    /// # Errors
    /// `390111` for an unknown session; otherwise the compilation or execution
    /// error, with the query id when one was assigned.
    pub fn execute(&self, token: &str, sql: &str) -> Result<QueryOutcome, QueryError> {
        let session = self.session(token)?;
        let mut s = session
            .lock()
            .map_err(|_| SfError::internal("session poisoned"))?;
        s.last_seen = self.clock.now();
        let query_id = new_query_id();
        let compiled = snowmock_sql::compile(sql).map_err(|error| QueryError {
            error,
            query_id: Some(query_id.clone()),
        })?;
        match compiled {
            Compiled::ConstSelect(items) => {
                let mut columns = Vec::with_capacity(items.len());
                let mut row = Vec::with_capacity(items.len());
                for item in items {
                    let value = match item.expr {
                        ConstExpr::Literal(v) => v,
                        ConstExpr::Context(f) => context_value(&s, f),
                    };
                    let ty = value.literal_type().unwrap_or(SfType::Varchar {
                        length: MAX_VARCHAR,
                    });
                    columns.push(Column {
                        name: item.name,
                        ty,
                        nullable: matches!(value, Value::Null),
                    });
                    row.push(value);
                }
                Ok(QueryOutcome {
                    query_id,
                    kind: StatementKind::Select,
                    columns,
                    rows: vec![row],
                    context: s.context.clone(),
                    finished_at: self.clock.now(),
                })
            }
        }
    }
}

fn context_value(s: &Session, f: ContextFunction) -> Value {
    let text = |v: &str| Value::Text(v.to_string());
    let opt = |v: &Option<String>| v.as_deref().map_or(Value::Null, text);
    match f {
        ContextFunction::Version => text(env!("CARGO_PKG_VERSION")),
        ContextFunction::Account => text(&s.account),
        ContextFunction::User => text(&s.user),
        ContextFunction::Role => text(&s.context.role),
        ContextFunction::Warehouse => opt(&s.context.warehouse),
        ContextFunction::Database => opt(&s.context.database),
        ContextFunction::Schema => opt(&s.context.schema),
        ContextFunction::Session => text(&s.id.to_string()),
    }
}

fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_query_id() -> String {
    uuid::Uuid::new_v4().hyphenated().to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use snowmock_core::VirtualClock;

    fn service() -> Service {
        Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            0,
        ))))
    }

    fn login(svc: &Service) -> LoginOutcome {
        svc.login(
            &Credentials {
                account: Some("acme".into()),
                user: Some("alice".into()),
            },
            &RequestedContext {
                database: Some("analytics".into()),
                schema: Some("\"Raw\"".into()),
                ..RequestedContext::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn login_normalises_names_and_defaults_the_role() {
        let svc = service();
        let out = login(&svc);
        assert_eq!(out.user, "ALICE");
        assert_eq!(out.context.role, "PUBLIC");
        assert_eq!(out.context.database.as_deref(), Some("ANALYTICS"));
        assert_eq!(out.context.schema.as_deref(), Some("Raw"));
        assert_ne!(out.session_token, out.master_token);
        assert_eq!(svc.open_sessions(), 1);
    }

    #[test]
    fn login_without_user_fails_like_snowflake() {
        let err = service()
            .login(&Credentials::default(), &RequestedContext::default())
            .unwrap_err();
        assert_eq!(err.code, "390100");
    }

    #[test]
    fn select_one_returns_one_number_column() {
        let svc = service();
        let token = login(&svc).session_token;
        let out = svc.execute(&token, "select 1").unwrap();
        assert_eq!(out.columns[0].name, "1");
        assert_eq!(
            out.columns[0].ty,
            SfType::Number {
                precision: 1,
                scale: 0
            }
        );
        assert!(!out.columns[0].nullable);
        assert_eq!(
            out.rows,
            vec![vec![Value::Number {
                unscaled: 1,
                scale: 0
            }]]
        );
        assert_eq!(out.kind, StatementKind::Select);
    }

    #[test]
    fn context_functions_read_the_session() {
        let svc = service();
        let token = login(&svc).session_token;
        let out = svc
            .execute(
                &token,
                "select current_user(), current_role(), current_warehouse()",
            )
            .unwrap();
        assert_eq!(
            out.rows[0],
            vec![
                Value::Text("ALICE".into()),
                Value::Text("PUBLIC".into()),
                Value::Null
            ]
        );
        assert!(out.columns[2].nullable);
    }

    #[test]
    fn errors_carry_the_query_id() {
        let svc = service();
        let token = login(&svc).session_token;
        let err = svc.execute(&token, "select * from t").unwrap_err();
        assert_eq!(err.error.code, "SNOWMOCK-0001");
        assert!(err.query_id.is_some());
    }

    #[test]
    fn closed_sessions_are_gone() {
        let svc = service();
        let token = login(&svc).session_token;
        svc.heartbeat(&token).unwrap();
        svc.close(&token).unwrap();
        assert_eq!(svc.heartbeat(&token).unwrap_err().code, "390111");
        assert_eq!(
            svc.execute(&token, "select 1").unwrap_err().error.code,
            "390111"
        );
        // Closing twice is fine.
        svc.close(&token).unwrap();
    }
}
