//! The requests that run, so that one can be cancelled from another request.
//!
//! A request is here from [`Service::admit`] until its [`Admitted`] is dropped, however
//! it ends. None of this waits for a session, which the running statement holds.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use snowmock_core::{Cancel, SfError, SfResult, Timestamp, stack};

use crate::{QueryError, Service, new_query_id};

/// The longest statement that is read for a cancel of its own session before its turn.
const LONGEST_CANCEL: usize = 4096;

#[derive(Debug)]
struct Request {
    user: String,
    session: u64,
    /// The client's own name for it.
    client_name: Option<String>,
    cancel: Cancel,
    /// Whether its client didn't wait for its answer.
    detached: bool,
}

/// What a statement cancelled of its own session before it got the session: it
/// would have waited for what it is to cancel.
#[derive(Debug, Default, Clone)]
pub(crate) struct Ahead {
    queries: Vec<String>,
    /// How many statements of which session.
    session: Option<(u64, usize)>,
}

impl Ahead {
    pub(crate) fn query(&self, query_id: &str) -> bool {
        self.queries.iter().any(|q| q == query_id)
    }

    pub(crate) fn session(&self, id: u64) -> Option<usize> {
        self.session.filter(|s| s.0 == id).map(|s| s.1)
    }
}

/// The requests that run, by query id.
#[derive(Debug, Default, Clone)]
pub(crate) struct Running(Arc<Mutex<HashMap<String, Request>>>);

impl Running {
    /// Stops the statements that are past their deadline at `now`.
    fn expire(&self, now: Timestamp) {
        self.requests().values().for_each(|r| r.cancel.expire(now));
    }

    /// Cancels the statement with this query id. `false` when none runs.
    pub(crate) fn cancel_query(&self, query_id: &str) -> bool {
        let requests = self.requests();
        let request = requests.get(query_id);
        request.inspect(|r| r.cancel.cancel());
        request.is_some()
    }

    /// Whether this query id is a statement of `session` that runs or waits.
    fn is_in(&self, query_id: &str, session: u64) -> bool {
        self.requests()
            .get(query_id)
            .is_some_and(|r| r.session == session)
    }

    /// Whether a statement of `session` runs whose client didn't wait for it.
    fn detached(&self, session: u64) -> bool {
        let requests = self.requests();
        requests
            .values()
            .any(|r| r.session == session && r.detached)
    }

    /// Whether the statement with this query id is one of `user` that runs or waits.
    pub(crate) fn is_of(&self, query_id: &str, user: &str) -> bool {
        self.requests()
            .get(query_id)
            .is_some_and(|r| r.user == user)
    }

    /// Whether a request of this session runs or waits.
    pub(crate) fn has(&self, session: u64) -> bool {
        self.requests().values().any(|r| r.session == session)
    }

    /// Cancels the requests of a session, also those that wait, but not the one that asks,
    /// and says how many they were.
    pub(crate) fn cancel_session(&self, session: u64, asking: &Cancel) -> usize {
        let requests = self.requests();
        let others = requests
            .values()
            .filter(|r| r.session == session && !r.cancel.is(asking));
        others.inspect(|r| r.cancel.cancel()).count()
    }

    fn requests(&self) -> MutexGuard<'_, HashMap<String, Request>> {
        // One insert or removal at a time, so never half changed.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A request that may run, and can be cancelled until this is dropped.
#[derive(Debug)]
pub struct Admitted {
    pub(crate) query_id: String,
    user: String,
    pub(crate) cancel: Cancel,
    pub(crate) ahead: Ahead,
    running: Running,
}

impl Admitted {
    /// The query id that the request's statement gets.
    #[must_use]
    pub fn query_id(&self) -> &str {
        &self.query_id
    }

    /// The user whose session sent it.
    #[must_use]
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Notes that the client doesn't wait for the statement's answer.
    pub fn detach(&self) {
        if let Some(request) = self.running.requests().get_mut(&self.query_id) {
            request.detached = true;
        }
    }

    /// The failure of this request before its statement started.
    pub(crate) fn failed(&self, error: SfError) -> QueryError {
        QueryError {
            error,
            query_id: Some(self.query_id.clone()),
            after_others: false,
        }
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        self.running.requests().remove(&self.query_id);
    }
}

impl Service {
    /// Makes a request of the session `token` known, so that it can be cancelled, also
    /// while it waits to run. `request_id` is the client's own name for it.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn admit(&self, token: &str, request_id: Option<&str>) -> SfResult<Admitted> {
        let session = self.session(token)?;
        let query_id = new_query_id();
        let cancel = Cancel::default();
        self.running.requests().insert(
            query_id.clone(),
            Request {
                user: session.user.clone(),
                session: session.id,
                client_name: request_id.map(str::to_string),
                cancel: cancel.clone(),
                detached: false,
            },
        );
        Ok(Admitted {
            query_id,
            user: session.user.clone(),
            cancel,
            ahead: Ahead::default(),
            running: self.running.clone(),
        })
    }

    /// Cancels at once what `sql` is to cancel of its own session, if it is a
    /// `SELECT` of `SYSTEM$CANCEL_QUERY` or `SYSTEM$CANCEL_ALL_QUERIES`: it gets
    /// the session only after the statements that it names. It answers then as if
    /// it had cancelled them itself.
    pub fn cancel_ahead(&self, token: &str, admitted: &mut Admitted, sql: &str) {
        // Nearly no statement, so most aren't compiled twice. A cancel is short, and a
        // long text isn't worth reading on a thread of the server's.
        if sql.len() > LONGEST_CANCEL || !sql.to_ascii_uppercase().contains("SYSTEM$CANCEL") {
            return;
        }
        // On a stack that the statement can be read with, however it nests.
        let items = stack::on_stack(
            snowmock_sql::stack_size(sql),
            || match snowmock_sql::compile(sql) {
                Ok(snowmock_sql::Compiled::ConstSelect(items)) => items,
                _ => Vec::new(),
            },
        );
        let Ok(items) = items else {
            return;
        };
        let Ok((session, _)) = self.identify(token) else {
            return;
        };
        for item in items {
            match item.expr {
                snowmock_sql::ConstExpr::CancelQuery(Some(id)) => {
                    let Ok(id) = uuid::Uuid::parse_str(&id).map(|id| id.to_string()) else {
                        continue;
                    };
                    if self.running.is_in(&id, session) && self.running.cancel_query(&id) {
                        admitted.ahead.queries.push(id);
                    }
                }
                snowmock_sql::ConstExpr::CancelAllQueries(Some(id)) if id == session => {
                    let cancelled = self.running.cancel_session(id, &admitted.cancel);
                    admitted.ahead.session = Some((id, cancelled));
                }
                _ => {}
            }
        }
    }

    /// Whether a statement of the session runs whose client didn't wait for it.
    #[must_use]
    pub fn runs_detached(&self, session: u64) -> bool {
        self.running.detached(session)
    }

    /// The number and the user of the session `token`.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn identify(&self, token: &str) -> SfResult<(u64, String)> {
        let session = self.session(token)?;
        Ok((session.id, session.user.clone()))
    }

    /// Cancels what the session sent with this request id. `false` when none of it runs.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn abort_request(&self, token: &str, request_id: &str) -> SfResult<bool> {
        let session = self.session(token)?.id;
        let requests = self.running.requests();
        let mut found = false;
        for request in requests.values() {
            if request.session == session && request.client_name.as_deref() == Some(request_id) {
                request.cancel.cancel();
                found = true;
            }
        }
        Ok(found)
    }

    /// Cancels a statement of the session's user by its query id. `false` when it
    /// doesn't run.
    ///
    /// # Errors
    /// `390111` when the token belongs to no open session.
    pub fn abort_query(&self, token: &str, query_id: &str) -> SfResult<bool> {
        let user = self.session(token)?.user.clone();
        let requests = self.running.requests();
        let request = requests.get(query_id).filter(|r| r.user == user);
        request.inspect(|r| r.cancel.cancel());
        Ok(request.is_some())
    }

    /// Stops the statements that have run longer than their
    /// `STATEMENT_TIMEOUT_IN_SECONDS`. The server calls this often; nothing else does it,
    /// as the service only reads its clock when it is called.
    pub fn expire_statements(&self) {
        self.running.expire(self.clock.now());
    }

    /// How many requests run or wait to.
    #[must_use]
    pub fn running_requests(&self) -> usize {
        self.running.requests().len()
    }
}
