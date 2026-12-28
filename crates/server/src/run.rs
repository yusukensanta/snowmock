//! Runs a statement: waits for it without a thread, then on one (#389).

use std::collections::BTreeMap;
use std::future::{Future as _, poll_fn};
use std::sync::Arc;
use std::task::Poll;

use snowmock_core::{SfError, stack};
use snowmock_service::{Bind, QueryError, QueryOutcome, Queued, Service};
use tokio::sync::oneshot;

use crate::open::Statement;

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
    request: Request,
) -> Result<QueryOutcome, QueryError> {
    let large =
        service.is_large_request(&request.sql, &request.binds, request.staged_at.as_deref());
    let queue = Arc::clone(&service).queue(request.token.clone(), request.bytes, large);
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

/// Runs a statement that has waited: a large one on a thread of its own, so that it never
/// waits for one of the threads that the others share, which can be waiting for it.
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
    let thread = std::thread::Builder::new()
        .name("snowmock-large".into())
        .stack_size(stack::ORDINARY);
    thread
        .spawn(move || {
            stack::this_is_ordinary();
            let _ = result.send(job());
        })
        .map_err(failed)?;
    done.await.unwrap_or_else(|e| Err(failed(e).into()))
}
