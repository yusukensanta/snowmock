//! The answers of query requests: for one that takes longer than a request is held, and
//! for a request that is sent again (#1257).
//!
//! Snowflake answers such a request with the code `333333` and a `getResultUrl`, which the
//! driver asks until the statement has ended. A driver that gets no answer at all sends the
//! request again after a while, with the same `requestId` and a mark that it is a retry.
//! Such a request runs nothing: it gets the answer of the first one.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use snowmock_protocol::envelope::Envelope;
use tokio::sync::watch;

/// How long a request is held, unless the server is told otherwise.
pub(crate) const ANSWER_WITHIN: Duration = Duration::from_secs(45);

/// The least that a request for a result is held, so that a driver that is told to ask
/// at once doesn't ask without end.
const LEAST_HELD: Duration = Duration::from_millis(100);

/// The most answers of ended statements that are kept, and bytes that they may have
/// together. The latest one is kept whatever it has.
const MOST_KEPT: usize = 100;
const MOST_KEPT_BYTES: usize = 256 << 20;

/// The most requests whose `requestId` is remembered, the latest ones.
const MOST_REMEMBERED: usize = 10_000;

/// What a request is answered with.
#[derive(Debug)]
pub(crate) struct Answer {
    status: StatusCode,
    body: Bytes,
}

impl Answer {
    pub(crate) async fn of(response: Response) -> Self {
        let status = response.status();
        // What this server makes itself is all there, so reading it can't fail.
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        Self {
            status,
            body: body.unwrap_or_default(),
        }
    }

    fn response(&self) -> Response {
        let json = [(header::CONTENT_TYPE, "application/json")];
        (self.status, json, self.body.clone()).into_response()
    }
}

/// The answer that says that the statement still runs, and where its answer will be.
pub(crate) fn in_progress(query_id: &str) -> Response {
    let data = json!({
        "queryId": query_id,
        "getResultUrl": format!("/queries/{query_id}/result"),
        "queryAbortsAfterSecs": 300,
        "progressDesc": null,
    });
    Json(Envelope {
        data: Some(data),
        code: Some("333333".to_string()),
        message: Some("The statement still runs; ask getResultUrl for its result.".to_string()),
        success: true,
    })
    .into_response()
}

type Done = Option<Arc<Answer>>;

/// A request of a session: its number, and the `requestId` that the client gave it.
pub(crate) type Request = (u64, String);

#[derive(Debug)]
struct Entry {
    /// The only user who may have the answer.
    user: String,
    answer: watch::Receiver<Done>,
    /// Whether the request itself still waits for the answer.
    awaited: bool,
    /// Whether the answer is to be kept although the request has had it: the statement
    /// failed, or somebody else asked for it.
    keep: bool,
    /// The bytes of the answer, once the entry is one of those that are kept.
    kept: usize,
}

#[derive(Debug, Default)]
struct Entries {
    by_id: HashMap<String, Entry>,
    /// Those whose answer is kept, the oldest first.
    ended: VecDeque<String>,
    bytes: usize,
    /// The query id of each remembered request, and the requests, the oldest first.
    seen: HashMap<Request, String>,
    order: VecDeque<Request>,
}

impl Entries {
    /// Keeps the answer of `id` if nobody waits for it any more, and drops the oldest
    /// ones past the most that are kept.
    fn keep(&mut self, id: &str) {
        let Some(entry) = self.by_id.get_mut(id) else {
            return;
        };
        let bytes = entry
            .answer
            .borrow()
            .as_ref()
            .map(|answer| answer.body.len());
        let Some(bytes) = bytes else {
            return;
        };
        if entry.awaited || self.ended.iter().any(|ended| ended == id) {
            return;
        }
        entry.kept = bytes;
        self.ended.push_back(id.to_string());
        self.bytes += bytes;
        while self.ended.len() > 1 && (self.ended.len() > MOST_KEPT || self.bytes > MOST_KEPT_BYTES)
        {
            let Some(oldest) = self.ended.pop_front() else {
                break;
            };
            if let Some(entry) = self.by_id.remove(&oldest) {
                self.bytes -= entry.kept;
            }
        }
    }
}

/// The statements that run, the answers that are kept, and the requests that were sent.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    within: Duration,
    entries: Arc<Mutex<Entries>>,
    /// Whether the server is stopping.
    stopping: Arc<AtomicBool>,
}

impl Held {
    pub(crate) fn new(within: Duration) -> Self {
        Self {
            within,
            entries: Arc::default(),
            stopping: Arc::default(),
        }
    }

    /// From now on no request is answered before its statement has ended: the server
    /// takes no new connection, on which the driver might ask for the result.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// How long a request waits for its statement.
    pub(crate) fn within(&self) -> Duration {
        self.within
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        // Each change is made whole.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that the statement `id` of `user` runs, and remembers its request. The first
    /// of the two is for the task that runs it, the second for the request that waits.
    pub(crate) fn add(
        &self,
        id: &str,
        user: String,
        request: Option<Request>,
    ) -> (Running, Waiter) {
        let (answer, receiver) = watch::channel(None);
        let entry = Entry {
            user,
            answer: receiver.clone(),
            awaited: true,
            keep: false,
            kept: 0,
        };
        let mut entries = self.entries();
        entries.by_id.insert(id.to_string(), entry);
        if let Some(request) = request
            && entries
                .seen
                .insert(request.clone(), id.to_string())
                .is_none()
        {
            entries.order.push_back(request);
            if entries.order.len() > MOST_REMEMBERED
                && let Some(oldest) = entries.order.pop_front()
            {
                entries.seen.remove(&oldest);
            }
        }
        drop(entries);
        let running = Running {
            held: self.clone(),
            id: id.to_string(),
            answer,
        };
        let waiter = Waiter {
            held: self.clone(),
            id: id.to_string(),
            answer: receiver,
        };
        (running, waiter)
    }

    /// The query id of the statement that `request` ran, if it is remembered.
    pub(crate) fn seen(&self, request: &Request) -> Option<String> {
        self.entries().seen.get(request).cloned()
    }

    /// Forgets `request`: what it ran can run again.
    pub(crate) fn forget(&self, request: &Request) {
        let mut entries = self.entries();
        if entries.seen.remove(request).is_some() {
            entries.order.retain(|other| other != request);
        }
    }

    /// Forgets the requests of a session that was closed.
    pub(crate) fn forget_session(&self, session: u64) {
        let mut entries = self.entries();
        entries.seen.retain(|request, _| request.0 != session);
        entries.order.retain(|request| request.0 != session);
    }

    /// The answer of the statement `id`, once it has ended, or the answer that says that
    /// it still runs, after `limit` if there is one. `None` when nothing is held for this
    /// user under that id.
    pub(crate) async fn answer(
        &self,
        id: &str,
        user: &str,
        limit: Option<Duration>,
    ) -> Option<Response> {
        let answer = {
            let mut entries = self.entries();
            let entry = entries
                .by_id
                .get_mut(id)
                .filter(|entry| entry.user == user)?;
            entry.keep = true;
            entry.answer.clone()
        };
        let limit = limit.map(|limit| limit.max(LEAST_HELD));
        match wait(answer, limit).await {
            Ok(answer) => answer,
            Err(Elapsed) => Some(in_progress(id)),
        }
    }
}

/// The statement still runs.
pub(crate) struct Elapsed;

/// The answer, or `None` if the statement's task is gone without one.
async fn wait(
    mut answer: watch::Receiver<Done>,
    limit: Option<Duration>,
) -> Result<Option<Response>, Elapsed> {
    let ended = async {
        let ended = answer.wait_for(Option::is_some).await.ok()?;
        ended.as_ref().map(|answer| answer.response())
    };
    match limit {
        Some(limit) => tokio::time::timeout(limit, ended)
            .await
            .map_err(|_| Elapsed),
        None => Ok(ended.await),
    }
}

/// A statement that runs.
#[derive(Debug)]
pub(crate) struct Running {
    held: Held,
    id: String,
    answer: watch::Sender<Done>,
}

impl Running {
    /// Gives the answer to who waits for it. `failed`: it is to be kept, for a request
    /// that is sent again.
    pub(crate) fn ended(self, answer: Answer, failed: bool) {
        self.answer.send_replace(Some(Arc::new(answer)));
        let mut entries = self.held.entries();
        if let Some(entry) = entries.by_id.get_mut(&self.id) {
            entry.keep |= failed;
        }
        entries.keep(&self.id);
    }
}

impl Drop for Running {
    /// One that ended without an answer isn't held.
    fn drop(&mut self) {
        if self.answer.borrow().is_none() {
            self.held.entries().by_id.remove(&self.id);
        }
    }
}

/// The request that waits for its statement. Dropped without the answer, because it was
/// told that the statement still runs or its client has gone, the answer is kept.
#[derive(Debug)]
pub(crate) struct Waiter {
    held: Held,
    id: String,
    answer: watch::Receiver<Done>,
}

impl Waiter {
    /// The answer, unless it takes longer than `limit`. `None` if the statement's task is
    /// gone without one.
    pub(crate) async fn answer(
        &self,
        limit: Option<Duration>,
    ) -> Result<Option<Response>, Elapsed> {
        wait(self.answer.clone(), limit).await
    }

    /// The request is answered with what its statement gave. A result is found by its id
    /// from here on, so the answer isn't kept unless somebody needs it as it is.
    pub(crate) fn delivered(self) {
        let mut entries = self.held.entries();
        if entries.by_id.get(&self.id).is_some_and(|entry| !entry.keep) {
            entries.by_id.remove(&self.id);
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut entries = self.held.entries();
        if let Some(entry) = entries.by_id.get_mut(&self.id) {
            entry.awaited = false;
        }
        entries.keep(&self.id);
    }
}
