//! Stopping a statement that a client has given up.
//!
//! A [`Cancel`] belongs to one request. Whoever wants the statement gone calls
//! [`Cancel::cancel`]; the thread that runs it asks [`check`] where it can stop, and
//! [`commit`] before its first change. After a commit nothing stops it any more, so a
//! cancelled statement has changed nothing, and one that has changed something ends as if
//! nobody had asked. The thread knows its statement's token from [`Cancel::enter`], so
//! that it doesn't have to be passed through every call.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use crate::{SfError, SfResult};

const ASKED: u8 = 1;
const COMMITTED: u8 = 2;
/// For tests: the cancel arrives at the first commit, just before or just after it.
const AT_COMMIT: u8 = 4;
const AFTER_COMMIT: u8 = 8;

thread_local! {
    static CURRENT: RefCell<Option<Cancel>> = const { RefCell::new(None) };
}

/// The error of a statement that was cancelled, as recorded.
#[must_use]
pub fn cancelled() -> SfError {
    SfError::new("000604", "57014", "SQL execution canceled")
}

/// Whether one statement is to stop.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<State>);

#[derive(Debug, Default)]
struct State {
    flags: AtomicU8,
    /// Who waits to hear that it was asked to stop.
    waiting: Mutex<Vec<Waker>>,
}

impl Cancel {
    /// Whether this is the token of the same request.
    #[must_use]
    pub fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Asks the statement to stop.
    pub fn cancel(&self) {
        self.0.flags.fetch_or(ASKED, Ordering::SeqCst);
        let waiting = std::mem::take(&mut *self.waiting());
        waiting.into_iter().for_each(Waker::wake);
    }

    fn waiting(&self) -> MutexGuard<'_, Vec<Waker>> {
        // One push or take at a time, so never half changed.
        self.0
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends when the statement is [`Self::stopped`], for one that waits for something
    /// else meanwhile.
    pub fn asked(&self) -> impl Future<Output = ()> + use<> {
        let token = self.clone();
        poll_fn(move |context| {
            let mut waiting = token.waiting();
            // With the lock held, so that a cancel in between isn't missed.
            if token.stopped() {
                return Poll::Ready(());
            }
            if !waiting.iter().any(|w| w.will_wake(context.waker())) {
                waiting.push(context.waker().clone());
            }
            Poll::Pending
        })
    }

    /// Whether it was asked to stop, and still can.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.0.flags.load(Ordering::SeqCst) & (ASKED | COMMITTED) == ASKED
    }

    /// # Errors
    /// `000604` when the statement is [`Self::stopped`].
    pub fn check(&self) -> SfResult<()> {
        if self.stopped() {
            return Err(cancelled());
        }
        Ok(())
    }

    /// The statement is about to change something, so from now on it can't be stopped.
    ///
    /// # Errors
    /// `000604` when it was asked to stop before.
    pub fn commit(&self) -> SfResult<()> {
        let mut state = self.0.flags.load(Ordering::SeqCst);
        loop {
            let asked = state & (ASKED | AT_COMMIT) != 0;
            if asked && state & COMMITTED == 0 {
                self.cancel();
                return Err(cancelled());
            }
            let mut committed = state | COMMITTED;
            if state & AFTER_COMMIT != 0 {
                committed |= ASKED;
            }
            match self.0.flags.compare_exchange(
                state,
                committed,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => state = now,
            }
        }
    }

    /// For tests: makes a cancel arrive just before the statement's first change, or just
    /// after it.
    #[doc(hidden)]
    pub fn cancel_at_commit(&self, after: bool) {
        let moment = if after { AFTER_COMMIT } else { AT_COMMIT };
        self.0.flags.fetch_or(moment, Ordering::SeqCst);
    }

    /// Another statement of the same request begins, as in a block of Snowflake
    /// Scripting: what the ones before it changed stays, and it can be stopped.
    pub fn next_statement(&self) {
        self.0.flags.fetch_and(!COMMITTED, Ordering::SeqCst);
    }

    /// Makes this the token of the statement on this thread, until the result is dropped.
    #[must_use]
    pub fn enter(&self) -> Current {
        Current(CURRENT.replace(Some(self.clone())))
    }
}

/// Puts back the token that the thread had before [`Cancel::enter`].
#[derive(Debug)]
pub struct Current(Option<Cancel>);

impl Drop for Current {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

/// The token of the statement on this thread. A thread without one has a token that
/// nobody can cancel.
#[must_use]
pub fn current() -> Cancel {
    CURRENT.with_borrow(Clone::clone).unwrap_or_default()
}

/// [`Cancel::check`] of the statement on this thread.
///
/// # Errors
/// As there.
pub fn check() -> SfResult<()> {
    current().check()
}

/// [`Cancel::commit`] of the statement on this thread.
///
/// # Errors
/// As there.
pub fn commit() -> SfResult<()> {
    current().commit()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_stops_only_before_it_changes_something() {
        let early = Cancel::default();
        early.cancel();
        assert_eq!(early.commit().unwrap_err().code, "000604");
        assert!(early.stopped());

        let late = Cancel::default();
        late.commit().unwrap();
        late.cancel();
        late.check().unwrap();
        late.commit().unwrap();
        late.next_statement();
        assert_eq!(late.check().unwrap_err().sqlstate, "57014");
    }

    #[test]
    fn a_thread_has_the_token_that_it_entered() {
        let token = Cancel::default();
        token.cancel();
        check().unwrap();
        {
            let _current = token.enter();
            assert!(check().is_err());
        }
        check().unwrap();
    }
}
