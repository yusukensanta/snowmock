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
//! It waits on the thread that brought it, of which the server has 512: when large statements
//! wait on all of them, short ones wait too.
//!
//! A plan can take long to evaluate, but it is small, and the engine's threads share the
//! work. So a turn ends early when the engine has evaluated the plan for a while: a few slow
//! queries must not stop all other large ones.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// The large statements that are planned at once, beside the two of the engine's threads.
/// More of them are faster, but take more memory where the tables have many columns.
const LARGE: u64 = 2;

/// Gives a number of statements their turn at once, in the order in which they came.
#[derive(Debug)]
pub(crate) struct Lane {
    width: u64,
    count: Mutex<Count>,
    left: Condvar,
}

impl Default for Lane {
    fn default() -> Self {
        Self::new(LARGE)
    }
}

/// How many statements came and how many of them left again.
#[derive(Debug, Default)]
struct Count {
    came: u64,
    left: u64,
}

impl Lane {
    fn new(width: u64) -> Self {
        Self {
            width,
            count: Mutex::default(),
            left: Condvar::new(),
        }
    }

    /// Waits until a statement may be planned.
    ///
    /// The caller may hold its session's lock, which no running statement waits for, and
    /// nothing else: one that waits while it holds what a running one needs stops both.
    pub(crate) fn enter(&self) -> Turn<'_> {
        let mut count = self.count();
        let before = count.came;
        count.came += 1;
        while before >= count.left + self.width {
            count = self
                .left
                .wait(count)
                .unwrap_or_else(PoisonError::into_inner);
        }
        Turn(self)
    }

    /// The statements that wait or have their turn.
    #[cfg(test)]
    pub(crate) fn present(&self) -> u64 {
        let count = self.count();
        count.came - count.left
    }

    fn count(&self) -> MutexGuard<'_, Count> {
        self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A statement's place in its lane, until this is dropped.
#[derive(Debug)]
pub(crate) struct Turn<'a>(&'a Lane);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.count().left += 1;
        self.0.left.notify_all();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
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
                            let _turn = lane.enter();
                            let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_micros(20));
                            inside.fetch_sub(1, Ordering::SeqCst);
                        }
                    });
                }
            });
            assert_eq!(most.into_inner(), width);
            assert_eq!(lane.present(), 0);
        }
    }

    #[test]
    fn statements_run_in_the_order_in_which_they_came() {
        let lane = Lane::new(1);
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let first = lane.enter();
            for i in 0..10 {
                let (lane, order) = (&lane, &order);
                scope.spawn(move || {
                    let _turn = lane.enter();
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
                let _turn = lane.enter();
                panic!("a statement");
            });
            std::panic::catch_unwind(run).unwrap_err();
        }
        let _turn = lane.enter();
        assert_eq!(lane.present(), 1);
    }
}
