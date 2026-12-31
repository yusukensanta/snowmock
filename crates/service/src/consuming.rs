//! Consuming a stream (ADR 0020): a statement that writes and has a stream anywhere
//! in what it reads moves the stream's offset to where it read, in the commit of its
//! writes. The stream's name decides, not its rows: `LIMIT 0` consumes all of them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use snowmock_catalog::{CatalogObject, StreamId, StreamRead, Table, TableKind};
use snowmock_core::{SfError, SfResult};

use crate::catalog_exec::CatalogExec;
use crate::stream_turns::{Key, StreamTurn};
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
}

/// What a statement takes along when it starts over.
#[derive(Debug, Default)]
pub(crate) struct Again {
    /// The streams it has waited for.
    pub turns: Vec<StreamTurn>,
    end: Option<u64>,
}

impl From<Reads> for Use {
    fn from(reads: Reads) -> Self {
        Self::with(reads, Again::default())
    }
}

impl Use {
    /// For a statement that starts, or starts over.
    pub(crate) fn with(reads: Reads, Again { turns, end }: Again) -> Self {
        Self {
            reads: Cell::new(reads),
            lacks_bind: Cell::new(false),
            turns: RefCell::new(turns),
            read: RefCell::new(Vec::new()),
            busy: RefCell::new(BTreeSet::new()),
            end: Cell::new(end),
        }
    }

    /// The statement has committed a transaction, in which a stream ended at
    /// `end`. Snowflake compiles it before that (recorded 2026-12-31).
    pub(crate) fn after_commit_of(&self, end: Option<u64>) {
        // Nothing is open any more when it starts over.
        self.end.set(self.end.get().or(end));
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
        };
        Some((keys, again))
    }

    /// Has the statement start over once `key` is free. The error is never
    /// shown.
    fn wait_for(&self, key: Key) -> SfError {
        self.busy.borrow_mut().insert(key);
        SfError::internal("a stream is consumed by another statement")
    }

    /// Up to where the statement reads the stream, if not to the end: as it has
    /// before when it plans or tries again.
    pub(crate) fn read_to(&self, stream: &StreamId) -> Option<u64> {
        let read = self.read.borrow();
        let before = read.iter().find(|r| r.stream == *stream).map(|r| r.to);
        before.or(self.end.get())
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
        let key = Key::new(self.large, &id);
        let mut turns = self.streams.turns.borrow_mut();
        if turns.iter().all(|turn| *turn.key() != key) {
            match StreamTurn::try_take(&key) {
                Some(turn) => turns.push(turn),
                None => return Err(self.streams.wait_for(key)),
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
        let temporary = table.kind == TableKind::Temporary;
        let written =
            self.if_still_there(table, |name| self.consuming(temporary, || write(name)))?;
        match written {
            Some(written) => Ok(written),
            None => self.consuming(temporary, || Ok(true)),
        }
    }

    /// Runs `write`, which gives the statement's rows to a table, and moves the
    /// offsets of the streams that it has read, both or neither. When `write`
    /// is false it has written nothing, and nothing moves.
    ///
    /// A `temporary` table is in memory, and what it got can't be taken back.
    /// So the offsets are moved first there: a row that is missing is better
    /// than one that is given twice.
    pub(crate) fn consuming(
        &self,
        temporary: bool,
        write: impl FnOnce() -> SfResult<bool>,
    ) -> SfResult<bool> {
        let read = self.streams.read.borrow();
        if read.is_empty() {
            return write();
        }
        // Not before, so that a statement that is wrong says that.
        if self.facts.txn.is_open() {
            let streams = read.iter().map(|r| r.stream.key.qualified());
            return Err(SfError::not_supported(format!(
                "reading stream {} in a statement that writes in a transaction",
                streams.collect::<Vec<_>>().join(", ")
            )));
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
        if temporary {
            self.store.atomically(&mut || move_offsets())?;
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
        Ok(written)
    }
}
