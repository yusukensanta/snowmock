//! A stack large enough for deep statements.
//!
//! The parser, the engine and the trees they build recurse once or more for each
//! level of a statement, also to copy, print and drop them. A thread that runs out of
//! stack stops the whole process. So a statement runs on a thread whose stack is as
//! large as its text can need (`stack_size` in `snowmock-sql`), and the limits on what a
//! statement can be (the `limits` module there) keep that within [`STATEMENT`].
//!
//! A stack is an address range: only the part that is used takes memory. But the ranges
//! of all threads add up, which matters where the address space is limited.

use std::cell::Cell;
use std::sync::Mutex;
use std::time::Duration;

use crate::{SfError, SfResult};

thread_local! {
    /// The stack that this thread is known to have.
    static SIZE: Cell<usize> = const { Cell::new(0) };
    /// Whether [`on_own_stack`] made this thread.
    static OWN: Cell<bool> = const { Cell::new(false) };
}

/// The stack of the threads that run ordinary statements. A debug build needs more.
pub const ORDINARY: usize = if cfg!(debug_assertions) {
    8 << 20
} else {
    4 << 20
};

/// The largest stack of a statement's thread.
pub const STATEMENT: usize = 256 << 20;

/// The stack of the engine's threads. They plan ordinary statements, and evaluate the plans
/// of all: that recurses too, but needs less for each level than planning does.
pub const WORKER: usize = 64 << 20;

/// How often to try again when there is no room for a stack, as other statements give
/// theirs back: for 10 s in all.
const RETRIES: u32 = 500;
const RETRY_AFTER: Duration = Duration::from_millis(20);

/// Says that this thread has a stack of [`ORDINARY`] bytes, so that [`on_stack`] needs no
/// other thread for ordinary statements. For the threads of a runtime that is built with
/// that size.
pub fn this_is_ordinary() {
    SIZE.set(ORDINARY);
}

/// Runs `job` with a stack of at least `size` bytes, at most [`STATEMENT`]: on this
/// thread if it is known to have that, or on a new one.
///
/// # Errors
/// `SNOWMOCK-0500` when the thread can't be started.
pub fn on_stack<T: Send>(size: usize, job: impl FnOnce() -> T + Send) -> SfResult<T> {
    if SIZE.get() >= size.clamp(ORDINARY, STATEMENT) {
        return Ok(job());
    }
    on_own_stack(size, job)
}

/// Runs `job` on a thread that [`on_own_stack`] made: on this one if it is one and has
/// `enough` bytes, or on a new one with `size` bytes. Never on another, whatever its stack.
///
/// # Errors
/// As [`on_stack`].
pub fn on_statement_thread<T: Send>(
    enough: usize,
    size: usize,
    job: impl FnOnce() -> T + Send,
) -> SfResult<T> {
    if OWN.get() && SIZE.get() >= enough.min(STATEMENT) {
        return Ok(job());
    }
    on_own_stack(size, job)
}

/// [`on_stack`], but always on a new thread. An allocator keeps much of what a thread
/// frees for its next allocations, so work that takes much memory is better done by a few
/// threads, one after another, than by some that stay.
///
/// # Errors
/// As [`on_stack`].
pub fn on_own_stack<T: Send>(size: usize, job: impl FnOnce() -> T + Send) -> SfResult<T> {
    let size = size.clamp(ORDINARY, STATEMENT);
    // A thread that can't start drops what it was given, so it takes the job once it runs.
    let job = Mutex::new(Some(job));
    // The new thread runs the same statement, so it can be cancelled like this one.
    let cancel = crate::cancel::current();
    // This one waits for it, so a wait there is one under this one's locks.
    let held = crate::engine_locks::held();
    let run = || {
        let _current = cancel.enter();
        crate::engine_locks::carry(held);
        SIZE.set(size);
        OWN.set(true);
        let job = job.lock().ok().and_then(|mut job| job.take());
        job.map(|job| job())
            .ok_or_else(|| SfError::internal("statement thread without a job"))
    };
    std::thread::scope(|scope| {
        let start = || {
            std::thread::Builder::new()
                .name("snowmock-statement".into())
                .stack_size(size)
                .spawn_scoped(scope, run)
        };
        let mut thread = start();
        for _ in 0..RETRIES {
            if thread.is_ok() {
                break;
            }
            std::thread::sleep(RETRY_AFTER);
            thread = start();
        }
        let thread = thread.map_err(|e| SfError::internal(format!("statement thread: {e}")))?;
        match thread.join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// [`on_stack`] with the largest stack.
///
/// # Errors
/// As [`on_stack`].
pub fn on_deep_stack<T: Send>(job: impl FnOnce() -> T + Send) -> SfResult<T> {
    on_stack(STATEMENT, job)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_deep_stack_holds_a_deep_recursion() {
        fn depth(levels: usize) -> usize {
            let frame = std::hint::black_box([0_u8; 1024]);
            if levels == 0 {
                usize::from(frame[0])
            } else {
                1 + depth(levels - 1)
            }
        }
        assert_eq!(on_deep_stack(|| depth(100_000)), Ok(100_000));
    }

    #[test]
    fn a_thread_is_started_only_for_a_larger_stack() {
        let id = || std::thread::current().id();
        // This thread's stack isn't known.
        assert_ne!(on_stack(0, id).unwrap(), id());
        on_stack(ORDINARY, || {
            assert_eq!(on_stack(0, id).unwrap(), id());
            assert_eq!(on_stack(ORDINARY, id).unwrap(), id());
            assert_ne!(on_stack(ORDINARY + 1, id).unwrap(), id());
            assert_ne!(on_deep_stack(id).unwrap(), id());
            assert_eq!(on_statement_thread(0, STATEMENT, id).unwrap(), id());
            assert_ne!(
                on_statement_thread(ORDINARY + 1, STATEMENT, id).unwrap(),
                id()
            );
        })
        .unwrap();
        on_stack(usize::MAX, || {
            assert_eq!(on_deep_stack(id).unwrap(), id());
            assert_ne!(on_own_stack(0, id).unwrap(), id());
        })
        .unwrap();
        std::thread::spawn(move || {
            this_is_ordinary();
            assert_eq!(on_stack(ORDINARY, id).unwrap(), id());
            // It has the stack, but isn't a thread for a statement.
            assert_ne!(on_statement_thread(0, 0, id).unwrap(), id());
        })
        .join()
        .unwrap();
    }
}
