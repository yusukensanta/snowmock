//! The locks that the engine's threads take, so that a debug build notices who
//! waits for those threads while holding one (#1629). Which locks, and why, is
//! written in `docs/internals/statement-limits.md`.
//!
//! A release build keeps no count and checks nothing.

use std::marker::PhantomData;

#[cfg(debug_assertions)]
thread_local! {
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Kept beside the guard of such a lock. It stays on the thread that took it.
#[derive(Debug)]
pub struct Held(PhantomData<*const ()>);

impl Held {
    /// Counts one more lock of this thread.
    #[must_use]
    #[allow(clippy::new_without_default)] // taking one counts
    pub fn new() -> Self {
        #[cfg(debug_assertions)]
        HELD.set(HELD.get() + 1);
        Self(PhantomData)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        HELD.set(HELD.get() - 1);
    }
}

/// How many of the locks this thread holds: for a thread that does a part of its
/// work, which this one waits for, to count them too ([`carry`]).
#[must_use]
pub fn held() -> usize {
    #[cfg(debug_assertions)]
    return HELD.get();
    #[cfg(not(debug_assertions))]
    0
}

/// Gives a new thread the count of the one that waits for it.
pub fn carry(held: usize) {
    #[cfg(debug_assertions)]
    HELD.set(held);
    #[cfg(not(debug_assertions))]
    let _ = held;
}

/// The message of the panic.
const BROKEN: &str = "a wait under a lock that the engine's threads take";

/// Whether `panic` is that of [`assert_none_held`], which whoever turns panics
/// into errors passes on.
#[must_use]
pub fn is_broken_rule(panic: &(dyn std::any::Any + Send)) -> bool {
    panic
        .downcast_ref::<String>()
        .is_some_and(|message| message.contains(BROKEN))
}

/// Call before a wait for the engine's threads, for a turn, a table or a stream.
///
/// # Panics
/// In a debug build, when this thread holds a lock that those threads take.
pub fn assert_none_held() {
    #[cfg(debug_assertions)]
    assert_eq!(HELD.get(), 0, "{BROKEN}");
}
