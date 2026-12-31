//! Waiting without a thread.
//!
//! A request waits for up to four things before it runs: its session, which runs one
//! statement at a time; if it changes rows or runs statements, a place among
//! [`WRITER_THREADS`] or `SCRIPT_THREADS`, with a thread of its own; if it is large, a
//! thread of its own among [`LARGE_THREADS`]; and its turn ([`crate::gate`]). The server
//! has a few hundred threads that statements share, so it waits here for all of them and
//! takes a thread only then (#389).
//!
//! A statement that changes rows can wait in the middle for another one that changes the
//! same table ([`crate::table_writes`]), which its thread waits for with it, and so can a
//! block, a call or an `EXECUTE`. On a thread of its own it takes none of the shared ones
//! meanwhile (#1220).
//!
//! The order in which they are taken is the order above, and no running statement waits for
//! a session, a place or a thread. A large statement takes its turn last: one that has a
//! turn has a thread too, so a statement that waits for a turn on its thread, because it was
//! found to be large only while it ran, gets one.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::{Either, select};
use snowmock_core::{Cancel, SfError, SfResult, Timestamp};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use crate::gate::Turn;
use crate::{Admitted, Life, Mode, OpenSession, QueryError, Service, Session, gone_session};

/// The statements that are known to be large and run at once, each on a thread of its own.
const LARGE_THREADS: usize = 256;

/// The statements that change rows and run or wait for their table at once, each on a
/// thread of its own.
pub(crate) const WRITER_THREADS: usize = 256;

/// The blocks, calls and `EXECUTE`s that run at once, each on a thread of its own. They
/// have places apart, so that long ones hold up no change of rows.
const SCRIPT_THREADS: usize = 256;

/// The places that a request which may wait for a table takes one of
/// ([`Service::places_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Places {
    /// For a statement that changes rows.
    Writers,
    /// For a block, a call or an `EXECUTE`, whatever it runs.
    Scripts,
}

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
    writers: Arc<Semaphore>,
    scripts: Arc<Semaphore>,
    /// The requests that wait for one of those [`Places`]. They aren't among those that
    /// [`MOST_WAITING`] bounds: before #1220 none of them was refused.
    for_writer: AtomicUsize,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            count: Arc::default(),
            threads: Arc::new(Semaphore::new(LARGE_THREADS)),
            writers: Arc::new(Semaphore::new(WRITER_THREADS)),
            scripts: Arc::new(Semaphore::new(SCRIPT_THREADS)),
            for_writer: AtomicUsize::new(0),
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

impl Waiting {
    /// Counts a request that was counted before and let go, whatever waits now.
    fn again(count: &Arc<Count>, bytes: usize) -> Self {
        count.requests.fetch_add(1, Ordering::SeqCst);
        count.bytes.fetch_add(bytes, Ordering::SeqCst);
        Self {
            count: Arc::clone(count),
            bytes,
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.count.requests.fetch_sub(1, Ordering::SeqCst);
        self.count.bytes.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

/// Counts one request among those that wait for a writer's place, until dropped.
struct ForWriter<'a>(&'a AtomicUsize);

impl<'a> ForWriter<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for ForWriter<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A request that has its session, and what else it waits for before it runs.
#[derive(Debug)]
pub struct Queued {
    admitted: Admitted,
    session: OwnedMutexGuard<Session>,
    turn: Option<Turn<'static>>,
    thread: Option<OwnedSemaphorePermit>,
    writer: Option<OwnedSemaphorePermit>,
    /// How long it waited for a writer's place, in microseconds.
    waited: i64,
}

/// What [`Queued::into_parts`] gives.
pub(crate) struct Parts {
    pub(crate) admitted: Admitted,
    pub(crate) session: OwnedMutexGuard<Session>,
    pub(crate) turn: Option<Turn<'static>>,
    pub(crate) waited: i64,
    /// The places of its thread, which the caller keeps while it uses one.
    pub(crate) places: [Option<OwnedSemaphorePermit>; 2],
}

impl Queued {
    /// Whether it runs on a thread of its own: it has a turn, or a writer's place, so it
    /// must not take one of the threads that the others share.
    #[must_use]
    pub fn needs_own_thread(&self) -> bool {
        self.turn.is_some() || self.writer.is_some()
    }

    pub(crate) fn into_parts(self) -> Parts {
        Parts {
            admitted: self.admitted,
            session: self.session,
            turn: self.turn,
            waited: self.waited,
            places: [self.thread, self.writer],
        }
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
        Either::Right(_) => Err(cancel.error()),
    }
}

impl Service {
    /// Waits for what a request of the session `token` needs before it can run, which
    /// [`Service::execute_queued`] then does. `bytes` is the size of its text and binds,
    /// `large` what [`Service::is_large_request`] says of it, and `writes` is set, to the
    /// parameters of the request, for one that may wait for a table
    /// ([`Service::places_for`]).
    ///
    /// The request takes its place behind the earlier ones of its session when this is
    /// first polled.
    ///
    /// # Errors
    /// `390111` for an unknown session, `SNOWMOCK-0003` when too much waits, `000604` when
    /// it is cancelled while it waits, `000630` when it times out waiting for a writer's
    /// place.
    pub async fn queue(
        self: Arc<Self>,
        admitted: Admitted,
        token: String,
        bytes: usize,
        large: bool,
        writes: Option<(Places, &[(String, String)])>,
    ) -> Result<Queued, QueryError> {
        let cancel = admitted.cancel.clone();
        let got = or_cancelled(&cancel, self.session_place(&token, bytes)).await;
        // Only a cancelled request is a statement that failed, with its id.
        let (mut session, mut waiting) = got.map_err(|error| admitted.failed(error))??;
        let (mut held, mut waited) = (None, 0);
        if let Some((kind, parameters)) = writes {
            let places = match kind {
                Places::Writers => &self.queue.writers,
                Places::Scripts => &self.queue.scripts,
            };
            if let Ok(place) = Arc::clone(places).try_acquire_owned() {
                held = Some(place);
            } else {
                let counted = waiting.take().is_some();
                let since = self.clock.now();
                let timed = self.time_the_wait(&mut session, parameters, &cancel);
                let in_line = ForWriter::new(&self.queue.for_writer);
                let place = Arc::clone(places).acquire_owned();
                match or_cancelled(&cancel, place).await {
                    Ok(place) => {
                        held = Some(place.map_err(|_| SfError::internal("no more threads"))?);
                    }
                    // The statement failed, as one that waits for its table does.
                    Err(error) => {
                        session.next_id = Some(admitted.query_id.clone());
                        return Err(self.failed_early(&mut session, error, Mode::Execute));
                    }
                }
                drop(in_line);
                waited = self.clock.now().as_micros() - since.as_micros();
                // What a large one still waits for doesn't count, as before: its time
                // goes on when it begins.
                if let Some(seconds) = timed {
                    cancel.set_deadline(Timestamp::from_micros(i64::MAX), seconds);
                }
                // One that was counted stays so, and isn't refused for it now.
                if counted && large {
                    waiting = Some(Waiting::again(&self.queue.count, bytes));
                }
            }
        }
        let got = or_cancelled(&cancel, self.large_places(bytes, large, waiting)).await;
        let (turn, thread) = got.map_err(|error| admitted.failed(error))??;
        Ok(Queued {
            admitted,
            session,
            turn,
            thread,
            writer: held,
            waited,
        })
    }

    /// The session, and the count of the request if it had to wait for it.
    async fn session_place(
        &self,
        token: &str,
        bytes: usize,
    ) -> SfResult<(OwnedMutexGuard<Session>, Option<Waiting>)> {
        let open = self.session(token)?;
        // Counted from the first thing that isn't free.
        let mut waiting = None;
        // It doesn't take a place that another one waits for.
        let session = if let Ok(session) = Arc::clone(&open.session).try_lock_owned() {
            usable(session)?
        } else {
            waiting = Some(Waiting::new(&self.queue.count, bytes)?);
            lock(&open).await?
        };
        Ok((session, waiting))
    }

    /// The turn and the thread's place of a large request.
    async fn large_places(
        &self,
        bytes: usize,
        large: bool,
        mut waiting: Option<Waiting>,
    ) -> SfResult<(Option<Turn<'static>>, Option<OwnedSemaphorePermit>)> {
        if !large {
            return Ok((None, None));
        }
        if waiting.is_none()
            && (self.queue.threads.available_permits() == 0 || self.large.is_full())
        {
            waiting = Some(Waiting::new(&self.queue.count, bytes)?);
        }
        let thread = Arc::clone(&self.queue.threads).acquire_owned().await;
        let thread = thread.map_err(|_| SfError::internal("no more threads"))?;
        let turn = self.large.wait().await;
        drop(waiting);
        Ok((Some(turn), Some(thread)))
    }

    /// How many requests wait for one of the [`Places`].
    #[must_use]
    pub fn waiting_for_writer(&self) -> usize {
        self.queue.for_writer.load(Ordering::SeqCst)
    }

    /// How many requests wait.
    #[must_use]
    pub fn waiting_requests(&self) -> usize {
        self.queue.count.requests.load(Ordering::SeqCst)
    }
}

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
