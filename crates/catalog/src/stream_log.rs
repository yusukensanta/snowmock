//! The log that an append-only stream reads (ADR 0020).
//!
//! A table that has such a stream is a *source*. Each partition of new rows
//! that is added to a source gets an entry in the log, at a position that only
//! grows. A stream has an offset: the position up to which it is consumed. An
//! entry of an open transaction is marked with it, and no reader sees it until
//! [`crate::MetadataStore::settle_added`] ends the transaction.

use snowmock_core::Timestamp;

use crate::{ObjectKey, PartitionMeta};

/// Which partitions of a write hold only new rows. A write that changes or
/// removes rows writes the ones that stay again, and those are not new.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Added {
    paths: Vec<String>,
    transaction: Option<u32>,
}

impl Added {
    /// Every row was there before.
    pub const fn none() -> Self {
        Self {
            paths: Vec::new(),
            transaction: None,
        }
    }

    /// `parts` hold new rows only.
    pub fn all(parts: &[PartitionMeta]) -> Self {
        Self {
            paths: parts.iter().map(|p| p.path.clone()).collect(),
            transaction: None,
        }
    }

    /// The same, written by the open transaction with this mark.
    pub fn in_transaction(self, mark: u32) -> Self {
        Self {
            transaction: Some(mark),
            ..self
        }
    }

    /// The paths of the partitions with new rows.
    #[must_use]
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// The mark of the open transaction that writes them.
    #[must_use]
    pub const fn transaction(&self) -> Option<u32> {
        self.transaction
    }

    /// Those of `parts` that hold new rows, in their order.
    pub(crate) fn among<'a>(
        &'a self,
        parts: &'a [PartitionMeta],
    ) -> impl Iterator<Item = &'a PartitionMeta> {
        parts.iter().filter(|p| self.paths.contains(&p.path))
    }
}

/// What a stream has to give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamRows {
    /// It has no offset: it isn't an append-only stream on a table, or an
    /// older version made it.
    NoOffset,
    /// Its table was dropped or replaced.
    Gone,
    /// An older version, which has no log, wrote to the table since the stream
    /// was made.
    Unlogged,
    /// What was added since its offset.
    Since {
        /// The table's name now: database, schema, table.
        table: [String; 3],
        /// The partitions that were added, in their order.
        parts: Vec<PartitionMeta>,
        /// The offset, behind which they are.
        from: u64,
        /// The last position that was looked at: the offset, once they are
        /// consumed.
        to: u64,
    },
}

/// The offset of a stream, as `SHOW STREAMS` needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamOffset {
    /// The name its table has now (database, schema, table); `None` when the
    /// table was dropped or replaced.
    pub table: Option<[String; 3]>,
    /// When the offset was set: at `CREATE STREAM`, or by the last statement
    /// that consumed it and was committed.
    pub moved_on: Timestamp,
}

/// A stream: another one of its name is made at another time, and one that is
/// renamed keeps its time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamId {
    /// The name it had when it was looked at.
    pub key: ObjectKey,
    /// When it was made.
    pub made: Timestamp,
}

/// What a statement has read of a stream, and consumes when it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRead {
    /// The stream.
    pub stream: StreamId,
    /// The offset from which it read ([`StreamRows::Since`]).
    pub from: u64,
    /// The position to which it read.
    pub to: u64,
}
