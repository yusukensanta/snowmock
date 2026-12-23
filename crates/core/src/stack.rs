//! A stack large enough for deep statements.
//!
//! The parser, the engine and the trees they build recurse once or more for each
//! level of a statement, also to copy, print and drop them. Threads of the usual 2
//! to 8 MB overflow at a few hundred levels, which stops the whole process, so
//! statements run on a thread of their own with a larger stack. The limits on what
//! a statement can be (the `limits` module of `snowmock-sql`) keep what fits in it.

use std::cell::Cell;

use crate::{SfError, SfResult};

thread_local! {
    /// Whether this thread is one of [`on_deep_stack`].
    static DEEP: Cell<bool> = const { Cell::new(false) };
}

/// The stack of a statement's thread. An address range: only the part that is used
/// takes memory, and the thread's end gives it back.
pub const STATEMENT: usize = 256 << 20;

/// The stack of the threads that evaluate a planned query. They recurse too, but
/// need less for each level than planning does.
pub const WORKER: usize = 64 << 20;

/// Runs `job` on a new thread with a stack of [`STATEMENT`] bytes, or on this one if it
/// is such a thread.
///
/// # Errors
/// `SNOWMOCK-0500` when the thread can't be started.
pub fn on_deep_stack<T: Send>(job: impl FnOnce() -> T + Send) -> SfResult<T> {
    if DEEP.get() {
        return Ok(job());
    }
    let job = || {
        DEEP.set(true);
        job()
    };
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("snowmock-statement".into())
            .stack_size(STATEMENT)
            .spawn_scoped(scope, job)
            .map_err(|e| SfError::internal(format!("statement thread: {e}")))?;
        match thread.join() {
            Ok(result) => Ok(result),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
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
    fn a_deep_stack_starts_no_other() {
        let id = || std::thread::current().id();
        let inside = on_deep_stack(|| (id(), on_deep_stack(id))).unwrap();
        assert_eq!(inside.1, Ok(inside.0));
        assert_ne!(inside.0, id());
    }
}
