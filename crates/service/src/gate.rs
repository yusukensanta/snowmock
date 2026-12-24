//! How many statements are planned at once.
//!
//! Reading and planning a statement takes memory for its trees, many times its text, and a
//! stack. If every session's statement were planned as it arrives, a few clients could take
//! more than the machine or the container has. So a statement waits here for its turn, as
//! long as it takes, and while it waits it is only its text.
//!
//! A plan can take long to evaluate, but it is small, and the engine's threads share the
//! work. So a turn ends early when the engine has evaluated the plan for a while: a few slow
//! queries must not stop all others.
//!
//! Large statements have a lane of their own. They take most of the memory and the time,
//! and short ones don't wait for them.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// The large statements that are planned at once.
const LARGE: u64 = 3;

/// The short statements that are planned at once.
const SHORT: u64 = 8;

/// The turns of all statements.
#[derive(Debug)]
pub(crate) struct Gate {
    pub(crate) short: Lane,
    pub(crate) large: Lane,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            short: Lane::new(SHORT),
            large: Lane::new(LARGE),
        }
    }
}

impl Gate {
    /// Waits until a statement may be planned, which is `large` or not.
    ///
    /// The caller may hold its session's lock, which no running statement waits for, and
    /// nothing else: one that waits while it holds what a running one needs stops both.
    pub(crate) fn enter(&self, large: bool) -> Turn<'_> {
        if large {
            self.large.enter()
        } else {
            self.short.enter()
        }
    }
}

/// Gives a number of statements their turn at once, in the order in which they came.
#[derive(Debug)]
pub(crate) struct Lane {
    width: u64,
    count: Mutex<Count>,
    left: Condvar,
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
