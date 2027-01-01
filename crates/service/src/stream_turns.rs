//! Statements that consume one stream take their turns (ADR 0020).
//!
//! The second one starts where the first ended, so that no row is given twice. A
//! statement learns which streams it reads while it is planned, and by then it can
//! have others, or the table that it changes ([`crate::table_writes`]). So it takes a
//! stream that is free at once, and never waits for one with anything in its hands:
//! it gives up all that it has, waits for all its streams in one order, and starts
//! over. Nothing is written before that. Two can't wait for each other then.
//!
//! A transaction keeps the streams that it has consumed until it ends. Nobody waits for
//! that, which can take for ever: a statement that would consume one is refused.

use std::collections::{BTreeMap, BTreeSet};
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

/// Who consumes a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holder {
    Statement,
    /// One that has consumed it and is open.
    Transaction,
}

/// The streams that are consumed now.
static TAKEN: Mutex<BTreeMap<Key, Holder>> = Mutex::new(BTreeMap::new());
static DONE: Condvar = Condvar::new();
/// How often a statement that waits looks whether it was cancelled.
const LOOK: Duration = Duration::from_millis(20);

/// A stream that nobody else consumes until this is dropped.
#[derive(Debug)]
pub(crate) struct StreamTurn(Key);

impl StreamTurn {
    /// The stream, or who consumes it now.
    pub(crate) fn try_take(key: &Key) -> Result<Self, Holder> {
        let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(holder) = taken.get(key) {
            return Err(*holder);
        }
        taken.insert(*key, Holder::Statement);
        Ok(Self(*key))
    }

    /// Keeps the stream for the open transaction that has consumed it.
    pub(crate) fn keep(&self) {
        let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
        taken.insert(self.0, Holder::Transaction);
    }

    /// Waits for each of `keys`, in their order, but for those of an open
    /// transaction: the statement finds them when it starts over. Call it with no stream, table
    /// or turn of a large statement taken.
    ///
    /// # Errors
    /// `000604` when the statement is cancelled while it waits.
    pub(crate) fn wait_for(keys: BTreeSet<Key>) -> SfResult<Vec<Self>> {
        engine_locks::assert_none_held();
        let mut turns = Vec::with_capacity(keys.len());
        for key in keys {
            let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
            while taken.get(&key) == Some(&Holder::Statement) {
                cancel::check()?;
                taken = DONE
                    .wait_timeout(taken, LOOK)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            if taken.contains_key(&key) {
                continue;
            }
            taken.insert(key, Holder::Statement);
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
