//! Statements that change the rows of one table take their turns (#573).
//!
//! A statement that rewrites partitions writes only if they are still those
//! that it read, and else starts again. Two that run at once would undo each
//! other's work again and again, so the second one waits, as on Snowflake.
//! `INSERT` and `COPY` only add rows and don't wait.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use snowmock_core::{SfResult, Timestamp, cancel, engine_locks};

/// A table: the service it is in, and the time it was made, which it keeps
/// when it is renamed.
type Key = (usize, Timestamp);

/// The tables that a statement is changing.
static BUSY: Mutex<BTreeSet<Key>> = Mutex::new(BTreeSet::new());
static DONE: Condvar = Condvar::new();
/// How often a statement that waits looks whether it was cancelled.
const LOOK: Duration = Duration::from_millis(20);

/// A table that this statement may change until this is dropped.
pub(crate) struct TableWrites(Key);

impl TableWrites {
    /// Waits for the table of `service` that was made at `created_on`. True
    /// when it had to: then what the statement has read of the table is out of
    /// date.
    ///
    /// # Errors
    /// `000604` when the statement is cancelled while it waits.
    pub(crate) fn hold<T>(service: &T, created_on: Timestamp) -> SfResult<(Self, bool)> {
        engine_locks::assert_none_held();
        let key = (std::ptr::from_ref(service).addr(), created_on);
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        let mut waited = false;
        while busy.contains(&key) {
            waited = true;
            cancel::check()?;
            busy = DONE
                .wait_timeout(busy, LOOK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        busy.insert(key);
        Ok((Self(key), waited))
    }
}

impl Drop for TableWrites {
    fn drop(&mut self) {
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        busy.remove(&self.0);
        DONE.notify_all();
    }
}
