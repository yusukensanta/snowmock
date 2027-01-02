//! Consuming a stream (ADR 0020): a statement that writes and has a stream anywhere
//! in what it reads moves the stream's offset to where it read, in the commit of its
//! writes. The stream's name decides, not its rows: `LIMIT 0` consumes all of them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use snowmock_catalog::{CatalogObject, StreamId, StreamRead, Table, TableKind};
use snowmock_core::{SfError, SfResult, Timestamp};

use crate::catalog_exec::CatalogExec;
use crate::stream_turns::{Holder, Key, StreamTurn};
use crate::streams::Reads;
use crate::txn::Writes;

/// What a statement does with streams.
#[derive(Debug)]
pub(crate) struct Use {
    pub reads: Cell<Reads>,
    /// Whether it is described without the value of a bind.
    pub lacks_bind: Cell<bool>,
    /// The streams that nobody else consumes until it ends.
    turns: RefCell<Vec<StreamTurn>>,
    /// What it has read of each stream that it consumes.
    read: RefCell<Vec<StreamRead>>,
    /// The streams that it has to wait for before it starts over.
    busy: RefCell<BTreeSet<Key>>,
    /// Where every stream ends for a statement that has committed the open
    /// transaction: where that began.
    end: Cell<Option<u64>>,
    /// Those that the transaction had consumed that it has committed, and
    /// whether they gave it rows.
    committed: RefCell<Vec<(StreamId, bool)>>,
    /// The mark of the transaction that the statement has committed before it ran.
    pub transaction: Cell<Option<u32>>,
}

/// What a statement takes along when it starts over.
#[derive(Debug, Default)]
pub(crate) struct Again {
    /// The streams it has waited for.
    pub turns: Vec<StreamTurn>,
    end: Option<u64>,
    committed: Vec<(StreamId, bool)>,
    transaction: Option<u32>,
}

impl From<Reads> for Use {
    fn from(reads: Reads) -> Self {
        Self::with(reads, Again::default())
    }
}

impl Use {
    /// For a statement that starts, or starts over.
    pub(crate) fn with(reads: Reads, again: Again) -> Self {
        Self {
            reads: Cell::new(reads),
            lacks_bind: Cell::new(false),
            turns: RefCell::new(again.turns),
            read: RefCell::new(Vec::new()),
            busy: RefCell::new(BTreeSet::new()),
            end: Cell::new(again.end),
            committed: RefCell::new(again.committed),
            transaction: Cell::new(again.transaction),
        }
    }

    /// The statement has committed a transaction, in which a stream ended at
    /// `end`, and which had consumed `streams`. Snowflake compiles it before
    /// that (recorded 2026-12-31).
    pub(crate) fn after_commit_of(&self, end: Option<u64>, streams: Vec<(StreamId, bool)>) {
        // Nothing is open any more when it starts over.
        self.end.set(self.end.get().or(end));
        self.committed.borrow_mut().extend(streams);
    }

    /// The streams to wait for, and what the statement takes along, if it has
    /// failed because somebody else had one of them: then it starts over. It
    /// has none any more.
    pub(crate) fn start_over(&self) -> Option<(BTreeSet<Key>, Again)> {
        let mut keys = self.busy.take();
        if keys.is_empty() {
            return None;
        }
        keys.extend(self.turns.take().iter().map(|turn| *turn.key()));
        let again = Again {
            turns: Vec::new(),
            end: self.end.get(),
            committed: self.committed.take(),
            transaction: self.transaction.get(),
        };
        Some((keys, again))
    }

    /// Has the statement start over once `key` is free. The error is never
    /// shown.
    fn wait_for(&self, key: Key) -> SfError {
        self.busy.borrow_mut().insert(key);
        SfError::internal("a stream is consumed by another statement")
    }

    /// Whether the stream gave rows to the transaction that the statement has
    /// committed, if that had consumed it.
    pub(crate) fn gave_rows(&self, stream: &StreamId) -> Option<bool> {
        let committed = self.committed.borrow();
        let found = committed.iter().find(|(consumed, _)| consumed == stream);
        found.map(|(_, gave)| *gave)
    }

    /// Where every stream ends for the statement, if not at the end of the log.
    pub(crate) const fn end(&self) -> Option<u64> {
        self.end.get()
    }

    /// Up to where the statement reads the stream, if not to the end: as it has
    /// before when it plans or tries again.
    pub(crate) fn read_to(&self, stream: &StreamId) -> Option<u64> {
        let read = self.read.borrow();
        let before = read.iter().find(|r| r.stream == *stream).map(|r| r.to);
        before.or(self.end())
    }

    /// Notes what the statement reads of a stream. It consumes that once it
    /// writes.
    pub(crate) fn note(&self, read: StreamRead) {
        let mut noted = self.read.borrow_mut();
        if noted.iter().all(|r| r.stream != read.stream) {
            noted.push(read);
        }
    }
}

impl CatalogExec<'_> {
    /// Has nobody else consume the stream until the statement ends.
    pub(crate) fn take_stream(&self, stream: &CatalogObject) -> SfResult<StreamId> {
        let id = StreamId {
            key: stream.key.clone(),
            made: stream.created_on,
        };
        // As Snowflake, which has compiled the statement before it commits
        // (recorded 2026-12-31).
        if self.streams.gave_rows(&id).is_some() {
            return Err(SfError::new(
                "091900",
                "22000",
                format!(
                    "Stream '{}' was modified during the course of compilation of this \
                     statement. Please retry the statement.",
                    id.key.name
                ),
            ));
        }
        let key = Key::new(self.large, &id);
        let mut turns = self.streams.turns.borrow_mut();
        if turns.iter().all(|turn| *turn.key() != key) && !self.facts.txn.has_consumed(&key) {
            match StreamTurn::try_take(&key) {
                Ok(turn) => turns.push(turn),
                Err(Holder::Statement) => return Err(self.streams.wait_for(key)),
                Err(Holder::Transaction) => {
                    return Err(SfError::not_supported(format!(
                        "consuming stream {} while a transaction of another session that has \
                         consumed it is open",
                        id.key.qualified()
                    )));
                }
            }
        }
        Ok(id)
    }

    /// Runs `write` as [`Self::if_still_there`] and [`Self::consuming`] do. A
    /// table that is gone takes the rows with it: they are consumed.
    pub(crate) fn write_consuming(
        &self,
        table: &Table,
        write: impl FnOnce((&str, &str, &str)) -> SfResult<bool>,
    ) -> SfResult<bool> {
        let written = self.if_still_there(table, |name| {
            let first = table.kind == TableKind::Temporary;
            self.consuming(&[table.created_on], first, || write(name))
        })?;
        match written {
            Some(written) => Ok(written),
            None => self.consuming(&[], false, || Ok(true)),
        }
    }

    /// Runs `write`, which gives the statement's rows to the tables `into`, known
    /// by when they were made, and moves the offsets of the streams that it has
    /// read, both or neither. When `write` is false it has written nothing, and
    /// nothing moves. In a transaction they move at once too, and `ROLLBACK`
    /// takes both back.
    ///
    /// A temporary table is in memory, and what it got can't be taken back.
    /// So the offsets are moved `first` there: a row that is missing is better
    /// than one that is given twice.
    pub(crate) fn consuming(
        &self,
        into: &[Timestamp],
        first: bool,
        write: impl FnOnce() -> SfResult<bool>,
    ) -> SfResult<bool> {
        let read = self.streams.read.borrow();
        if read.is_empty() {
            return write();
        }
        let move_offsets = || {
            read.iter().try_for_each(|read| {
                if self.store.consume_stream(read, self.now, None)? {
                    return Ok(());
                }
                // Another server on the directory was first.
                Err(self.streams.wait_for(Key::new(self.large, &read.stream)))
            })
        };
        // Before the store is taken: a writer takes them in this order.
        let _writes = Writes::hold()?;
        // The transaction has them from the moment they have moved.
        let remember = || {
            let txn = self.facts.txn;
            if !txn.is_open() {
                return Ok(());
            }
            read.iter().try_for_each(|read| {
                let key = Key::new(self.large, &read.stream);
                let mut turns = self.streams.turns.borrow_mut();
                let own = turns.iter().position(|turn| *turn.key() == key);
                let turn = own.map(|at| turns.swap_remove(at));
                txn.consumed(&read.stream, turn, into)
            })
        };
        if first {
            self.store.atomically(&mut || move_offsets())?;
            remember()?;
            return write();
        }
        let (mut write, mut written) = (Some(write), false);
        self.store.atomically(&mut || {
            if let Some(write) = write.take() {
                written = write()?;
            }
            // Without a data directory nothing is taken back. Then no other
            // server can be first, and the others wait for this statement.
            if written { move_offsets() } else { Ok(()) }
        })?;
        if written {
            remember()?;
        }
        Ok(written)
    }
}
