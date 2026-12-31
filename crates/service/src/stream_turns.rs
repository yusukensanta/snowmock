//! Statements that consume one stream take their turns (ADR 0020).
//!
//! The second one starts where the first ended, so that no row is given twice. A
//! statement learns which streams it reads while it is planned, and by then it can
//! have others, or the table that it changes ([`crate::table_writes`]). So it takes a
//! stream that is free at once, and never waits for one with anything in its hands:
//! it gives up all that it has, waits for all its streams in one order, and starts
//! over. Nothing is written before that. Two can't wait for each other then.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use snowmock_catalog::StreamId;
use snowmock_core::{SfResult, Timestamp, cancel, engine_locks};

/// A stream: the service it is in, and when it was made, which it keeps when it is
/// renamed. Two that were made at once take turns with each other too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key(usize, Timestamp);

impl Key {
    pub(crate) fn new<T>(service: &T, stream: &StreamId) -> Self {
        let service = std::ptr::from_ref(service).addr();
        Self(service, stream.made)
    }
}

/// The streams that statements are consuming.
static TAKEN: Mutex<BTreeSet<Key>> = Mutex::new(BTreeSet::new());
static DONE: Condvar = Condvar::new();
/// How often a statement that waits looks whether it was cancelled.
const LOOK: Duration = Duration::from_millis(20);

/// A stream that nobody else consumes until this is dropped.
#[derive(Debug)]
pub(crate) struct StreamTurn(Key);

impl StreamTurn {
    /// The stream, if nobody consumes it now.
    pub(crate) fn try_take(key: &Key) -> Option<Self> {
        let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
        taken.insert(*key).then(|| Self(*key))
    }

    /// Waits for each of `keys`, in their order. Call it with no stream, table
    /// or turn of a large statement taken.
    ///
    /// # Errors
    /// `000604` when the statement is cancelled while it waits.
    pub(crate) fn wait_for(keys: BTreeSet<Key>) -> SfResult<Vec<Self>> {
        engine_locks::assert_none_held();
        let mut turns = Vec::with_capacity(keys.len());
        for key in keys {
            let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
            while taken.contains(&key) {
                cancel::check()?;
                taken = DONE
                    .wait_timeout(taken, LOOK)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            taken.insert(key);
            drop(taken);
            turns.push(Self(key));
        }
        Ok(turns)
    }

    pub(crate) const fn key(&self) -> &Key {
        &self.0
    }
}

impl Drop for StreamTurn {
    fn drop(&mut self) {
        let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
        taken.remove(&self.0);
        DONE.notify_all();
    }
}
