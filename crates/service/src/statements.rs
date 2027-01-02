//! The statements that `AT (STATEMENT => …)` can name beside those that the log of
//! the tables' changes has: one that only read, that failed, or whose changes were
//! rolled back, and the `BEGIN` and `COMMIT` of a transaction (ADR 0022). It is in
//! memory, so after a restart they are unknown.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, PoisonError};

use snowmock_catalog::Moment;
use snowmock_core::Timestamp;
use uuid::Uuid;

/// The versions of the permanent tables and of the session's temporary ones, which
/// count apart.
pub(crate) type Moments = [Moment; 2];

/// The versions that a transaction has made: `None` where it changed nothing.
pub(crate) type Ended = [Option<Moment>; 2];

/// How many statements are known, in about 10 MB. Of ended transactions as many.
const KEPT: usize = 100_000;

/// What `AT (STATEMENT => …)` can do with a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Naming {
    /// It gives the version at which it ran.
    #[default]
    Takes,
    /// It begins a transaction, and stands for that.
    Begin,
    /// It ends a transaction or writes rows in one, and stands for that.
    Transaction,
    /// It is refused.
    Refuses,
}

/// A statement that has run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ran {
    pub naming: Naming,
    /// The last versions when it began.
    pub versions: Moments,
    /// When it began.
    pub at: Timestamp,
    /// Whose temporary tables the second of `versions` is of.
    pub session: u64,
    /// The mark of the transaction that it stands for.
    pub transaction: Option<u32>,
}

/// The last ones of something, by its key.
#[derive(Debug)]
struct Last<K, V> {
    known: HashMap<K, V>,
    /// The oldest first.
    order: VecDeque<K>,
}

impl<K, V> Default for Last<K, V> {
    fn default() -> Self {
        Self {
            known: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Copy + Eq + Hash, V> Last<K, V> {
    fn add(&mut self, key: K, value: V, most: usize) {
        if self.known.insert(key, value).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > most {
            if let Some(oldest) = self.order.pop_front() {
                self.known.remove(&oldest);
            }
        }
    }
}

#[derive(Debug, Default)]
struct Known {
    ran: Last<Uuid, Ran>,
    ended: Last<u32, Ended>,
}

/// The last statements of all sessions.
#[derive(Debug, Default)]
pub(crate) struct Statements(Mutex<Known>);

impl Statements {
    fn known(&self) -> MutexGuard<'_, Known> {
        // Nothing here can leave it half changed.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn add(&self, id: Uuid, ran: Ran) {
        self.known().ran.add(id, ran, KEPT);
    }

    /// Notes the versions that a committed transaction has made.
    pub(crate) fn ended(&self, transaction: u32, versions: Ended) {
        self.known().ended.add(transaction, versions, KEPT);
    }

    /// The statement with this id, and the versions that the transaction has made
    /// that it stands for.
    pub(crate) fn find(&self, id: Uuid) -> Option<(Ran, Ended)> {
        let known = self.known();
        let ran = *known.ran.known.get(&id)?;
        let ended = ran
            .transaction
            .and_then(|mark| known.ended.known.get(&mark));
        Some((ran, ended.copied().unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_are_forgotten() {
        let mut last = Last::default();
        for key in [1, 2, 3, 2, 4] {
            last.add(key, key, 3);
        }
        assert_eq!(last.order, [2, 3, 4]);
        assert_eq!(last.known.len(), 3);
        assert!(!last.known.contains_key(&1));
    }
}
