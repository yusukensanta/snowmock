//! Waiting without a thread.
//!
//! A request waits for three things before it runs: its session, which runs one statement
//! at a time; if it is large, a thread of its own among [`LARGE_THREADS`]; and its turn
//! ([`crate::gate`]). The server has a few hundred threads for statements, so it waits here
//! for all three and takes a thread only then (#389).
//!
//! The order in which they are taken is the order above, and no running statement waits for
//! a session or a thread. A large statement takes its turn last: one that has a turn has a
//! thread too, so a statement that waits for a turn on its thread, because it was found to
//! be large only while it ran, gets one.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::{Either, select};
use snowmock_core::{Cancel, SfError, SfResult};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use crate::gate::Turn;
use crate::{Admitted, Life, OpenSession, QueryError, Service, Session, gone_session};

/// The statements that are known to be large and run at once, each on a thread of its own.
const LARGE_THREADS: usize = 256;

/// The most requests that wait at once, and the most bytes that their texts and binds may
/// have together. Only one that has to wait is counted, so nothing else is refused. A client that gives a request up doesn't take it out of the queue, since
/// its statement still runs, so this is what bounds the queue.
const MOST_WAITING: usize = 10_000;
const MOST_WAITING_BYTES: usize = 1 << 30;

/// How much waits.
#[derive(Debug, Default)]
struct Count {
    requests: AtomicUsize,
    bytes: AtomicUsize,
}

/// What waits for its session, a thread and a turn.
#[derive(Debug)]
pub(crate) struct Queue {
    count: Arc<Count>,
    threads: Arc<Semaphore>,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            count: Arc::default(),
            threads: Arc::new(Semaphore::new(LARGE_THREADS)),
        }
    }
}

/// One request's share of what waits, until this is dropped.
#[derive(Debug)]
struct Waiting {
    count: Arc<Count>,
    bytes: usize,
}

impl Waiting {
    fn new(count: &Arc<Count>, bytes: usize) -> SfResult<Self> {
        let waiting = Self {
            count: Arc::clone(count),
            bytes,
        };
        let requests = count.requests.fetch_add(1, Ordering::SeqCst);
        let held = count.bytes.fetch_add(bytes, Ordering::SeqCst);
        // Dropped, it gives its share back.
        if requests >= MOST_WAITING || (held > 0 && held + bytes > MOST_WAITING_BYTES) {
            return Err(SfError::new(
                "SNOWMOCK-0003",
                "53000",
                format!(
                    "too many statements wait to run: snowmock keeps at most {MOST_WAITING} \
                     of them, with {} MB of text and binds",
                    MOST_WAITING_BYTES >> 20
                ),
            ));
        }
        Ok(waiting)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.count.requests.fetch_sub(1, Ordering::SeqCst);
        self.count.bytes.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

/// A request that has its session, and if it is large its thread and its turn.
#[derive(Debug)]
pub struct Queued {
    admitted: Admitted,
    session: OwnedMutexGuard<Session>,
    turn: Option<Turn<'static>>,
    thread: Option<OwnedSemaphorePermit>,
}

impl Queued {
    /// Whether it runs on a thread of its own: it has a turn, so it must not wait for one
    /// of the threads that the others share.
    #[must_use]
    pub fn needs_own_thread(&self) -> bool {
        self.turn.is_some()
    }

    /// The request, its session, its turn and the thread's place, which the caller keeps
    /// while it uses a thread.
    pub(crate) fn into_parts(
        self,
    ) -> (
        Admitted,
        OwnedMutexGuard<Session>,
        Option<Turn<'static>>,
        Option<OwnedSemaphorePermit>,
    ) {
        (self.admitted, self.session, self.turn, self.thread)
    }
}

/// What `wait` gives, unless the request is cancelled first.
///
/// # Errors
/// `000604` when it is.
pub(crate) fn unless_cancelled<T>(cancel: &Cancel, wait: impl Future<Output = T>) -> SfResult<T> {
    futures::executor::block_on(tokio::task::unconstrained(or_cancelled(cancel, wait)))
}

/// [`unless_cancelled`] without a thread. `wait` is polled first, so that it takes its
/// place at once.
async fn or_cancelled<T>(cancel: &Cancel, wait: impl Future<Output = T>) -> SfResult<T> {
    match select(pin!(wait), pin!(cancel.asked())).await {
        Either::Left((done, _)) => Ok(done),
        Either::Right(_) => Err(snowmock_core::cancel::cancelled()),
    }
}

impl Service {
    /// Waits for what a request of the session `token` needs before it can run, which
    /// [`Service::execute_queued`] then does. `bytes` is the size of its text and binds, and
    /// `large` what [`Service::is_large_request`] says of it.
    ///
    /// The request takes its place behind the earlier ones of its session when this is
    /// first polled.
    ///
    /// # Errors
    /// `390111` for an unknown session, `SNOWMOCK-0003` when too much waits, `000604` when
    /// it is cancelled while it waits.
    pub async fn queue(
        self: Arc<Self>,
        admitted: Admitted,
        token: String,
        bytes: usize,
        large: bool,
    ) -> Result<Queued, QueryError> {
        let cancel = admitted.cancel.clone();
        let got = or_cancelled(&cancel, self.places(&token, bytes, large)).await;
        // Only a cancelled request is a statement that failed, with its id.
        let (session, turn, thread) = got.map_err(|error| admitted.failed(error))??;
        Ok(Queued {
            admitted,
            session,
            turn,
            thread,
        })
    }

    async fn places(&self, token: &str, bytes: usize, large: bool) -> SfResult<Places> {
        let open = self.session(token)?;
        let count = &self.queue.count;
        // Counted from the first thing that isn't free.
        let mut waiting = None;
        // Neither takes a place that another one waits for.
        let session = if let Ok(session) = Arc::clone(&open.session).try_lock_owned() {
            usable(session)?
        } else {
            waiting = Some(Waiting::new(count, bytes)?);
            lock(&open).await?
        };
        let (thread, turn) = if large {
            if waiting.is_none()
                && (self.queue.threads.available_permits() == 0 || self.large.is_full())
            {
                waiting = Some(Waiting::new(count, bytes)?);
            }
            let thread = Arc::clone(&self.queue.threads).acquire_owned().await;
            let thread = thread.map_err(|_| SfError::internal("no more threads"))?;
            (Some(thread), Some(self.large.wait().await))
        } else {
            (None, None)
        };
        drop(waiting);
        Ok((session, turn, thread))
    }

    /// How many requests wait.
    #[must_use]
    pub fn waiting_requests(&self) -> usize {
        self.queue.count.requests.load(Ordering::SeqCst)
    }
}

/// The session, a large request's turn and its thread's place.
type Places = (
    OwnedMutexGuard<Session>,
    Option<Turn<'static>>,
    Option<OwnedSemaphorePermit>,
);

/// The session, once the statements before have ended.
pub(crate) async fn lock(open: &OpenSession) -> SfResult<OwnedMutexGuard<Session>> {
    usable(Arc::clone(&open.session).lock_owned().await)
}

/// A session that a statement left half way, because of a panic, runs no more.
pub(crate) fn usable(session: OwnedMutexGuard<Session>) -> SfResult<OwnedMutexGuard<Session>> {
    match session.life {
        Life::Open => Ok(session),
        Life::Closed => Err(gone_session()),
        Life::Broken => Err(SfError::internal("session poisoned")),
    }
}
