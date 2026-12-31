//! Runs a statement: waits for it without a thread, then on one (#389).

use std::collections::BTreeMap;
use std::future::{Future as _, poll_fn};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use snowmock_core::{SfError, stack};
use snowmock_service::{Admitted, Bind, QueryError, QueryOutcome, Queued, Service};
use tokio::sync::oneshot;

use crate::open::Statement;

/// How often, and how long apart, a thread that can't start is tried again.
const RETRIES: u32 = 500;
const RETRY_AFTER: Duration = Duration::from_millis(20);

/// What a request asks to have run.
pub(crate) struct Request {
    pub(crate) token: String,
    pub(crate) sql: String,
    pub(crate) binds: BTreeMap<usize, Bind>,
    pub(crate) staged_at: Option<String>,
    pub(crate) describe_only: bool,
    pub(crate) parameters: Vec<(String, String)>,
    /// The bytes of the request's body, which it takes while it waits.
    pub(crate) bytes: usize,
}

/// Runs `request` after the earlier ones of its session, and counts it as `open` until it
/// has ended.
///
/// A client that gives the request up doesn't stop it: it runs all the same, as on
/// Snowflake, so it is a task of its own.
pub(crate) async fn statement(
    service: Arc<Service>,
    open: Statement,
    admitted: Admitted,
    request: Request,
) -> Result<QueryOutcome, QueryError> {
    let large =
        service.is_large_request(&request.sql, &request.binds, request.staged_at.as_deref());
    let places = service
        .places_for(&request.sql)
        .filter(|_| !request.describe_only);
    let token = request.token.clone();
    let bytes = request.bytes;
    let parameters = places.map(|kind| (kind, request.parameters.clone()));
    let queueing = Arc::clone(&service);
    let queue = async move {
        queueing
            .queue(
                admitted,
                token,
                bytes,
                large,
                parameters.as_ref().map(|(kind, sent)| (*kind, &sent[..])),
            )
            .await
    };
    let mut queue = Box::pin(tokio::task::unconstrained(queue));
    // Here, not in the task, which may start later than that of a request that came later:
    // the statements of a session run in the order in which they came.
    let first = poll_fn(|cx| Poll::Ready(queue.as_mut().poll(cx))).await;
    let task = tokio::spawn(async move {
        let queued = match first {
            Poll::Ready(queued) => queued,
            Poll::Pending => queue.await,
        }?;
        on_thread(service, open, request, queued).await
    });
    task.await.unwrap_or_else(|e| Err(failed(e).into()))
}

fn failed(error: impl std::fmt::Display) -> SfError {
    SfError::internal(format!("statement task failed: {error}"))
}

/// Runs a statement that has waited: a large one and one that may wait for a table on a thread
/// of their own, so that they neither wait for one of the threads that the others share,
/// which can be waiting for them, nor take one while they wait for a table.
async fn on_thread(
    service: Arc<Service>,
    open: Statement,
    request: Request,
    queued: Queued,
) -> Result<QueryOutcome, QueryError> {
    let own = queued.needs_own_thread();
    let job = move || {
        let _open = open;
        service.execute_queued(
            queued,
            &request.sql,
            &request.binds,
            request.staged_at.as_deref(),
            request.describe_only,
            &request.parameters,
        )
    };
    if !own {
        let done = tokio::task::spawn_blocking(job).await;
        return done.unwrap_or_else(|e| Err(failed(e).into()));
    }
    let (result, done) = oneshot::channel();
    let result = Arc::new(Mutex::new(Some(result)));
    // A thread that can't start drops what it was given, so it takes the job once it runs.
    let job = Arc::new(Mutex::new(Some(job)));
    let start = || {
        let job = Arc::clone(&job);
        let result = Arc::clone(&result);
        std::thread::Builder::new()
            .name("snowmock-own".into())
            .stack_size(stack::ORDINARY)
            .spawn(move || {
                stack::this_is_ordinary();
                let job = job.lock().ok().and_then(|mut job| job.take());
                let result = result.lock().ok().and_then(|mut result| result.take());
                if let (Some(job), Some(result)) = (job, result) {
                    let _ = result.send(std::panic::catch_unwind(AssertUnwindSafe(job)));
                }
            })
    };
    // As for the other threads of statements, wait a while where there is no room for one.
    let mut tries = 0;
    while let Err(e) = start() {
        tries += 1;
        if tries == RETRIES {
            return Err(SfError::internal(format!("statement thread: {e}")).into());
        }
        tokio::time::sleep(RETRY_AFTER).await;
    }
    match done.await {
        Ok(Ok(done)) => done,
        Ok(Err(panic)) => {
            let text = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
            Err(failed(format!("it panicked: {}", text.unwrap_or("?"))).into())
        }
        Err(e) => Err(failed(e).into()),
    }
}
