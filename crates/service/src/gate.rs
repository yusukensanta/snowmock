//! How many large statements are read and planned at once.
//!
//! Reading and planning a statement takes memory for its trees, many times its text. The
//! engine plans ordinary statements on its two threads, so never more than two at once,
//! whatever they read: a short text can have a large plan. A large statement would hold them
//! up there, and can need a larger stack. It would also leave them much memory: an allocator
//! keeps what a thread frees for that thread. So it is read and planned on a thread of its
//! own, which ends with it, and it waits here for its turn, as long as it takes. While it
//! waits it is only its text.
//!
//! A statement that is known to be large before it starts waits without a thread
//! ([`crate::queue`]). One that is only found to be large while it runs waits on its own.
//!
//! A plan can take long to evaluate, but it is small, and the engine's threads share the
//! work. So a turn ends early when the engine has evaluated the plan for a while: a few slow
//! queries must not stop all other large ones.

use std::future::{Future as _, poll_fn};
use std::marker::PhantomData;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use snowmock_core::{SfResult, cancel, engine_locks};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The large statements that are planned at once, beside the two of the engine's threads.
/// More of them are faster, but take more memory where the tables have many columns.
const LARGE: usize = 3;

/// Gives a number of statements their turn at once, in the order in which they came.
#[derive(Debug)]
pub(crate) struct Lane {
    turns: Arc<Semaphore>,
    /// Those that have a turn or wait for one.
    present: Arc<AtomicU64>,
}

impl Default for Lane {
    fn default() -> Self {
        Self::new(LARGE)
    }
}

impl Lane {
    fn new(width: usize) -> Self {
        Self {
            turns: Arc::new(Semaphore::new(width)),
            present: Arc::default(),
        }
    }

    /// Waits, without a thread, until a statement may be planned. A statement that stops
    /// waiting leaves its place to the next one.
    ///
    /// The caller may hold its session's lock, which no running statement waits for, and
    /// nothing else: one that waits while it holds what a running one needs stops both.
    pub(crate) fn wait<'a>(&self) -> impl Future<Output = Turn<'a>> + use<'a> {
        engine_locks::assert_none_held();
        let turns = Arc::clone(&self.turns);
        let count = Arc::clone(&self.present);
        async move {
            let mut turn = pin!(turns.acquire_owned());
            let mut present = None;
            let permit = poll_fn(|context| {
                let turn = turn.as_mut().poll(context);
                // Counted only once it has its place in line, so that whoever sees the
                // count knows that a later one comes after it.
                present.get_or_insert_with(|| Present::new(Arc::clone(&count)));
                turn
            })
            .await;
            Turn {
                // It fails only for a semaphore that is closed, which this one never is.
                _permit: permit.ok(),
                _present: present,
                lane: PhantomData,
            }
        }
    }

    /// [`Self::wait`] on the thread of a statement that already runs.
    ///
    /// # Errors
    /// `000604` when the statement is cancelled while it waits.
    pub(crate) fn enter<'a>(&self) -> SfResult<Turn<'a>> {
        crate::queue::unless_cancelled(&cancel::current(), self.wait())
    }

    /// Whether a statement would have to wait for its turn now.
    pub(crate) fn is_full(&self) -> bool {
        self.turns.available_permits() == 0
    }

    /// The statements that wait or have their turn.
    #[cfg(test)]
    pub(crate) fn present(&self) -> u64 {
        self.present.load(Ordering::SeqCst)
    }
}

/// One statement that has a turn or waits for one.
#[derive(Debug)]
struct Present(Arc<AtomicU64>);

impl Present {
    fn new(count: Arc<AtomicU64>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Present {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A statement's place in its lane, until this is dropped.
#[derive(Debug)]
pub(crate) struct Turn<'a> {
    _permit: Option<OwnedSemaphorePermit>,
    _present: Option<Present>,
    lane: PhantomData<&'a ()>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_lane_is_never_fuller_than_its_width() {
        for width in [1, 2, 5] {
            let lane = Lane::new(width);
            let inside = AtomicU64::new(0);
            let most = AtomicU64::new(0);
            std::thread::scope(|scope| {
                for _ in 0..20 {
                    scope.spawn(|| {
                        for _ in 0..50 {
                            let _turn = lane.enter().unwrap();
                            let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_micros(20));
                            inside.fetch_sub(1, Ordering::SeqCst);
                        }
                    });
                }
            });
            assert_eq!(most.into_inner(), width as u64);
            assert_eq!(lane.present(), 0);
        }
    }

    #[test]
    fn statements_run_in_the_order_in_which_they_came() {
        let lane = Lane::new(1);
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let first = lane.enter().unwrap();
            for i in 0..10 {
                let (lane, order) = (&lane, &order);
                scope.spawn(move || {
                    let _turn = lane.enter().unwrap();
                    order.lock().unwrap().push(i);
                });
                while lane.present() < i + 2 {
                    std::thread::yield_now();
                }
            }
            drop(first);
        });
        assert_eq!(order.into_inner().unwrap(), Vec::from_iter(0..10));
    }

    #[test]
    fn a_panic_gives_the_place_back() {
        let lane = Lane::new(1);
        for _ in 0..3 {
            let run = std::panic::AssertUnwindSafe(|| {
                let _turn = lane.enter().unwrap();
                panic!("a statement");
            });
            std::panic::catch_unwind(run).unwrap_err();
        }
        let _turn = lane.enter().unwrap();
        assert_eq!(lane.present(), 1);
    }

    #[test]
    fn one_that_is_cancelled_leaves_the_queue() {
        let lane = Lane::new(1);
        let first = lane.enter().unwrap();
        let token = snowmock_core::Cancel::default();
        std::thread::scope(|scope| {
            let cancelled = scope.spawn(|| {
                let _current = token.enter();
                lane.enter().map(drop)
            });
            while lane.present() < 2 {
                std::thread::yield_now();
            }
            let next = scope.spawn(|| lane.enter().map(drop));
            while lane.present() < 3 {
                std::thread::yield_now();
            }
            token.cancel();
            assert_eq!(cancelled.join().unwrap().unwrap_err().code, "000604");
            assert_eq!(lane.present(), 2);
            drop(first);
            next.join().unwrap().unwrap();
        });
        assert_eq!(lane.present(), 0);
    }
}
