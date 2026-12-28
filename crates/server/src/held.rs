//! Statements that take longer than a request is held (#1257).
//!
//! Snowflake answers such a request with the code `333333` and a `getResultUrl`, which the
//! driver asks until the statement has ended. A driver that gets no answer at all sends the
//! request again after a while, and the statement would run once more.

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

#[derive(Debug)]
struct Entry {
    /// The only user who may have the answer.
    user: String,
    answer: watch::Receiver<Done>,
}

#[derive(Debug, Default)]
struct Entries {
    by_id: HashMap<String, Entry>,
    /// Those that have ended, the oldest first, with the bytes of each.
    ended: VecDeque<(String, usize)>,
    bytes: usize,
}

/// The statements whose requests were answered before they ended.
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

    /// Notes that the statement `id` of `user` still runs.
    pub(crate) fn add(&self, id: String, user: String) -> Running {
        let (answer, receiver) = watch::channel(None);
        let entry = Entry {
            user,
            answer: receiver,
        };
        self.entries().by_id.insert(id.clone(), entry);
        Running {
            held: self.clone(),
            id,
            answer,
        }
    }

    /// The answer of the statement `id`, once it has ended, or the answer that says that
    /// it still runs. `None` when nothing is held for this user under that id.
    pub(crate) async fn answer(&self, id: &str, user: &str) -> Option<Response> {
        let mut answer = {
            let entries = self.entries();
            let entry = entries.by_id.get(id).filter(|entry| entry.user == user)?;
            entry.answer.clone()
        };
        let ended = answer.wait_for(Option::is_some);
        match tokio::time::timeout(self.within.max(LEAST_HELD), ended).await {
            // `None`: the statement's task is gone without an answer.
            Ok(ended) => ended.ok()?.as_ref().map(|answer| answer.response()),
            Err(_) => Some(in_progress(id)),
        }
    }
}

/// A statement that is held and runs.
#[derive(Debug)]
pub(crate) struct Running {
    held: Held,
    id: String,
    answer: watch::Sender<Done>,
}

impl Running {
    /// Keeps the answer, and drops the oldest ones past the most that are kept.
    pub(crate) fn ended(self, answer: Answer) {
        let bytes = answer.body.len();
        self.answer.send_replace(Some(Arc::new(answer)));
        let mut entries = self.held.entries();
        entries.ended.push_back((self.id.clone(), bytes));
        entries.bytes += bytes;
        while entries.ended.len() > 1
            && (entries.ended.len() > MOST_KEPT || entries.bytes > MOST_KEPT_BYTES)
        {
            let Some((oldest, bytes)) = entries.ended.pop_front() else {
                break;
            };
            entries.bytes -= bytes;
            entries.by_id.remove(&oldest);
        }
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
