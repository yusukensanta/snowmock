//! Transactions: `BEGIN`, `COMMIT` and `ROLLBACK` (see `docs/internals/transactions.md`).
//!
//! A table version is a list of partitions, and a statement that changes a
//! table swaps the list. A transaction's changes are applied as they are
//! made, and remembered: for each table it changed, the partitions it added
//! and the ones it removed. `COMMIT` forgets what was remembered, and gives the
//! rows it added to the streams on their tables (ADR 0020). A stream that it has
//! consumed is its own until it ends, and `ROLLBACK` puts the offset back. `ROLLBACK` takes the partitions the transaction added out of
//! the table's current list and puts back the ones it removed, so that what
//! other sessions did to the table meanwhile stays.
//!
//! So a transaction can be undone, but it is not isolated: other sessions see
//! its changes before it commits (ADR 0013).
//!
//! The changes are seen where they all pass: [`Recording`] is the metadata
//! store that statements of a session write through.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use snowmock_catalog::constraint::Renamed;
use snowmock_catalog::grant::{self, Securable};
use snowmock_catalog::model::not_to_restore;
use snowmock_catalog::sequence;
use snowmock_catalog::{
    Added, Author, CatalogObject, CreateMode, Created, Database, DroppedVersion, History,
    LoadedFile, MetadataStore, Moment, NamedChange, ObjectKey, PartitionMeta, Partitions, Schema,
    StreamId, StreamOffset, StreamRead, StreamRows, Table, TransactionEnd, Writing,
};
use snowmock_core::cancel::commit;
use snowmock_core::engine_locks::Held;
use snowmock_core::{Cancel, Clock, SfError, SfResult, Timestamp};

use crate::statements::Ended;
use crate::stream_turns::{Key, StreamTurn};
use crate::temporary::Temporary;

/// What a transaction did to one table.
#[derive(Clone, Debug)]
struct Change {
    /// The table's partitions before the transaction's first change.
    before: Vec<PartitionMeta>,
    /// The paths of the partitions the transaction added and has not removed.
    added: Vec<String>,
    /// The partitions the transaction removed that it had not added itself.
    removed: Vec<PartitionMeta>,
    /// The files the transaction recorded as loaded.
    loaded: Vec<LoadedFile>,
    /// The load history that the transaction emptied, as it was before.
    emptied: Option<Vec<LoadedFile>>,
    /// The paths of the partitions with new rows that the transaction wrote,
    /// also of those it removed again: the log of the streams has them.
    logged: Vec<String>,
    /// Whether the table is a temporary one, which is in memory.
    temporary: bool,
}

impl Change {
    /// Takes in one change of the table: its lists before and after.
    fn add(&mut self, before: &[PartitionMeta], after: &[PartitionMeta]) {
        for new in after
            .iter()
            .filter(|p| !before.iter().any(|b| b.path == p.path))
        {
            self.added.push(new.path.clone());
        }
        for gone in before
            .iter()
            .filter(|p| !after.iter().any(|a| a.path == p.path))
        {
            match self.added.iter().position(|path| *path == gone.path) {
                // Added and removed again: as if it never was.
                Some(own) => drop(self.added.remove(own)),
                None => self.removed.push(gone.clone()),
            }
        }
    }

    /// The table's partitions and load history without this transaction's
    /// changes. `None` when another session rewrote partitions that it wrote:
    /// its rows and this transaction's are in one partition now, and no list of
    /// partitions holds the one without the other.
    fn reverted(
        &self,
        current: &[PartitionMeta],
        loads: &[LoadedFile],
    ) -> Option<(Vec<PartitionMeta>, Vec<LoadedFile>)> {
        if self
            .added
            .iter()
            .any(|path| !current.iter().any(|p| p.path == *path))
        {
            return None;
        }
        let mut left: Vec<LoadedFile> = loads
            .iter()
            .filter(|l| !self.loaded.contains(l))
            .cloned()
            .collect();
        // What it emptied comes back; what others loaded since stays.
        for file in self.emptied.iter().flatten() {
            if !left.contains(file) {
                left.push(file.clone());
            }
        }
        Some((self.undone(current), left))
    }

    /// The table's list without this transaction's changes, given the list
    /// it has now.
    fn undone(&self, current: &[PartitionMeta]) -> Vec<PartitionMeta> {
        let mut rest: Vec<PartitionMeta> = current
            .iter()
            .filter(|p| !self.added.contains(&p.path))
            .cloned()
            .collect();
        let back: Vec<&PartitionMeta> = self
            .removed
            .iter()
            .filter(|r| !current.iter().any(|p| p.path == r.path))
            .collect();
        // Nobody else changed the table: it gets its old list, in its old order.
        let same = |list: &[PartitionMeta]| {
            list.len() == rest.len() + back.len()
                && list.iter().all(|p| {
                    rest.iter()
                        .chain(back.iter().copied())
                        .any(|q| q.path == p.path)
                })
        };
        if same(&self.before) {
            return self.before.clone();
        }
        rest.extend(back.into_iter().cloned());
        rest
    }
}

/// A table's name, and when it was created: a table of the same name that was
/// made later is another table. A table that is renamed keeps its time, and
/// there is one entry for it, under the name it had at the last change.
type TableKey = ([String; 3], Timestamp);

fn table_key((database, schema, name): (&str, &str, &str), created_on: Timestamp) -> TableKey {
    ([database, schema, name].map(String::from), created_on)
}

/// A session's transaction: open or not, and what it changed so far.
#[derive(Debug, Default)]
pub(crate) struct Transaction {
    /// `None` when no transaction is open.
    changes: Mutex<Option<BTreeMap<TableKey, Change>>>,
    /// The streams whose offsets it has moved.
    consumed: Mutex<Vec<Consumed>>,
    ids: Mutex<Ids>,
}

/// A stream that an open transaction has consumed.
#[derive(Debug)]
struct Consumed {
    stream: StreamId,
    /// When the tables were made that got its rows.
    tables: BTreeSet<Timestamp>,
    /// Nobody else consumes it until the transaction ends. Of streams that were
    /// made at once the first has the turn of all.
    turn: Option<StreamTurn>,
}

/// A table that a `ROLLBACK` can't undo.
struct Kept {
    name: String,
    made: Timestamp,
}

/// The ids of the open transaction and of the last one that ended. An id is
/// the time it began, in nanoseconds with a precision of milliseconds, and
/// larger than the one before it.
#[derive(Debug, Default)]
struct Ids {
    open: Option<i64>,
    last: Option<i64>,
    /// What the log of the streams knows the open one by. Two sessions can
    /// have one id, but never one mark.
    mark: Option<u32>,
    /// The end of that log when the open one began.
    log_end: Option<u64>,
    /// The last one that was committed with changes, until somebody asks.
    committed: Option<(u32, Ended)>,
}

/// The last mark that was given to a transaction. The store tells the servers
/// apart that have one directory.
static MARKS: AtomicU32 = AtomicU32::new(0);

impl Ids {
    fn next(&self, now: Timestamp) -> i64 {
        let millisecond = 1_000_000;
        let now = now.as_micros() / 1_000 * millisecond;
        let after = self.last.map_or(now, |last| last + millisecond);
        now.max(after)
    }
}

/// Held while a table, its partition list or its load history is changed, by
/// any session: a transaction learns what it did from the lists around its
/// change, and a rollback puts a list back that it has just read.
static WRITES: Mutex<()> = Mutex::new(());

thread_local! {
    /// Whether this thread holds [`WRITES`]: a rollback changes tables through
    /// the same store that takes the lock for each change.
    static HOLDS_WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`WRITES`], held until this is dropped. Taking it again on the same
/// thread gives a guard that holds nothing more. Whoever holds it never waits
/// for the engine or a turn: see [`snowmock_core::engine_locks`].
pub(crate) struct Writes(Option<(std::sync::MutexGuard<'static, ()>, Held)>);

impl Writes {
    pub(crate) fn hold() -> SfResult<Self> {
        if HOLDS_WRITES.get() {
            return Ok(Self(None));
        }
        let guard = WRITES.lock().map_err(|_| poisoned())?;
        HOLDS_WRITES.set(true);
        Ok(Self(Some((guard, Held::new()))))
    }
}

impl Drop for Writes {
    fn drop(&mut self) {
        if self.0.is_some() {
            HOLDS_WRITES.set(false);
        }
    }
}

fn poisoned() -> SfError {
    SfError::internal("transaction poisoned")
}

impl Transaction {
    /// Whether a transaction is open.
    pub(crate) fn is_open(&self) -> bool {
        self.changes.lock().is_ok_and(|c| c.is_some())
    }

    /// Opens a transaction. In an open one this changes nothing. A stream that
    /// is read in it ends where the log of `store` ends now (ADR 0020).
    pub(crate) fn begin(&self, now: Timestamp, store: &dyn MetadataStore) -> SfResult<()> {
        if self.is_open() {
            return Ok(());
        }
        let log_end = store.log_end()?;
        self.changes
            .lock()
            .map_err(|_| poisoned())?
            .get_or_insert_with(BTreeMap::new);
        let mut ids = self.ids.lock().map_err(|_| poisoned())?;
        if ids.open.is_none() {
            ids.open = Some(ids.next(now));
            ids.mark = Some(MARKS.fetch_add(1, Ordering::Relaxed) + 1);
            ids.log_end = Some(log_end);
        }
        Ok(())
    }

    /// The mark of the open transaction.
    pub(crate) fn mark(&self) -> SfResult<Option<u32>> {
        Ok(self.ids.lock().map_err(|_| poisoned())?.mark)
    }

    /// The mark of the last transaction that was committed since the last call, and the
    /// versions that it has made.
    pub(crate) fn take_committed(&self) -> Option<(u32, Ended)> {
        self.ids
            .lock()
            .ok()
            .and_then(|mut ids| ids.committed.take())
    }

    /// Where the log of the streams ends for the open transaction.
    pub(crate) fn log_end(&self) -> SfResult<Option<u64>> {
        Ok(self.ids.lock().map_err(|_| poisoned())?.log_end)
    }

    /// The id of the open transaction.
    pub(crate) fn current(&self) -> Option<i64> {
        self.ids.lock().ok().and_then(|ids| ids.open)
    }

    /// The id of the last transaction that was committed or rolled back.
    pub(crate) fn last(&self) -> Option<i64> {
        self.ids.lock().ok().and_then(|ids| ids.last)
    }

    /// A statement that was a transaction of its own.
    pub(crate) fn passed(&self, now: Timestamp) {
        if let Ok(mut ids) = self.ids.lock() {
            ids.last = Some(ids.next(now));
        }
    }

    fn end(&self) {
        if let Ok(mut ids) = self.ids.lock()
            && let Some(open) = ids.open.take()
        {
            ids.last = Some(open);
            ids.mark = None;
            ids.log_end = None;
        }
        if let Ok(mut consumed) = self.consumed.lock() {
            consumed.clear();
        }
    }

    /// Whether it has consumed the stream, which is its own then.
    pub(crate) fn has_consumed(&self, stream: &Key) -> bool {
        let consumed = self.consumed.lock();
        consumed.is_ok_and(|consumed| {
            consumed
                .iter()
                .filter_map(|c| c.turn.as_ref())
                .any(|turn| turn.key() == stream)
        })
    }

    /// The streams that it has consumed, and whether they give it rows.
    pub(crate) fn streams(&self, store: &dyn MetadataStore) -> SfResult<Vec<(StreamId, bool)>> {
        let consumed = self.consumed.lock().map_err(|_| poisoned())?;
        let with_rows = |c: &Consumed| {
            let given = store.stream_rows(&c.stream.key, None, self.mark()?)?;
            let has_rows = matches!(given, StreamRows::Since { parts, .. }
                if parts.iter().any(|p| p.row_count > 0));
            Ok((c.stream.clone(), has_rows))
        };
        consumed.iter().map(with_rows).collect()
    }

    /// Remembers that a statement has consumed `stream` for the `tables` that are
    /// still there. `turn` is given the first time.
    pub(crate) fn consumed(
        &self,
        stream: &StreamId,
        turn: Option<StreamTurn>,
        tables: &[Timestamp],
    ) -> SfResult<()> {
        let mut consumed = self.consumed.lock().map_err(|_| poisoned())?;
        if let Some(known) = consumed.iter_mut().find(|c| c.stream == *stream) {
            known.tables.extend(tables);
        } else {
            if let Some(turn) = &turn {
                turn.keep();
            }
            consumed.push(Consumed {
                stream: stream.clone(),
                tables: tables.iter().copied().collect(),
                turn,
            });
        }
        Ok(())
    }

    /// Whether the log of the streams has anything of it.
    fn logged(&self) -> SfResult<bool> {
        let changes = self.changes.lock().map_err(|_| poisoned())?;
        let mut changes = changes.iter().flat_map(BTreeMap::values);
        Ok(changes.any(|change| !change.logged.is_empty()))
    }

    /// Whether it has changed a permanent table, and a temporary one.
    fn changed(&self) -> SfResult<(bool, bool)> {
        let changes = self.changes.lock().map_err(|_| poisoned())?;
        let of = |temporary| {
            let mut changes = changes.iter().flat_map(BTreeMap::values);
            changes.any(|change| change.temporary == temporary)
        };
        Ok((of(false), of(true)))
    }

    /// Ends the transaction and keeps its changes, which become a version of their
    /// tables. When `store` can't give
    /// its rows to the streams, it stays open.
    pub(crate) fn commit(&self, store: &dyn MetadataStore, clock: &dyn Clock) -> SfResult<()> {
        if let Some(mark) = self.mark()? {
            let (logged, (changed, in_memory)) = (self.logged()?, self.changed()?);
            let consumed = !self.consumed.lock().map_err(|_| poisoned())?.is_empty();
            let mut ended: Ended = Ended::default();
            let mut settle = || {
                if logged {
                    store.settle_added(mark, &[])?;
                }
                if consumed {
                    store.settle_streams(mark, &[])?;
                }
                if changed {
                    ended[0] = store.settle_changes(mark, clock, TransactionEnd::Committed)?;
                }
                Ok(())
            };
            // All or nothing, or a `ROLLBACK` after a failure finds a part.
            if logged || consumed || changed {
                store.atomically(&mut || settle())?;
            }
            // What is in memory can't be put back, so it comes last.
            if in_memory {
                ended[1] =
                    store.settle_temporary_changes(mark, clock, TransactionEnd::Committed)?;
            }
            self.ids.lock().map_err(|_| poisoned())?.committed = Some((mark, ended));
        }
        *self.changes.lock().map_err(|_| poisoned())? = None;
        self.end();
        Ok(())
    }

    /// Ends the transaction and takes its changes back out of `store`. A
    /// table that is gone by now is left alone. When `store` can't be
    /// written, it stays open.
    pub(crate) fn rollback(
        &self,
        store: &dyn MetadataStore,
        clock: &Arc<dyn Clock>,
    ) -> SfResult<()> {
        let (mark, logged) = (self.mark()?, self.logged()?);
        // What undoes the changes is the transaction's too, whatever store it goes
        // through, and leaves the log with them.
        let _writing = Author {
            statement: None,
            nameable: false,
            transaction: mark,
            clock: Arc::clone(clock),
        }
        .enter();
        let Some(changes) = self.changes.lock().map_err(|_| poisoned())?.take() else {
            return Ok(());
        };
        let consumed = self.consumed.lock().map_err(|_| poisoned())?;
        if changes.is_empty() && consumed.is_empty() {
            drop(consumed);
            self.end();
            return Ok(());
        }
        // No table changes while its list is worked out and put back.
        let _writes = Writes::hold()?;
        let (mut kept, mut left) = (Vec::new(), Vec::new());
        // Its rows are still in a table that got them. A stream that was renamed
        // in between is there under each name, and stays or goes back as one.
        let stays = |c: &&Consumed, kept: &[Kept]| {
            let same = consumed.iter().filter(|o| o.stream.made == c.stream.made);
            let mut tables = same.flat_map(|o| &o.tables);
            tables.any(|made| kept.iter().any(|k| k.made == *made))
        };
        // Without a change in the store it isn't written: it would have to wait
        // for another server that writes.
        let in_memory = changes.values().all(|change| change.temporary);
        let done = if in_memory && consumed.is_empty() {
            Ok(())
        } else {
            // With the log in one step: a server that starts takes what is
            // still marked there for rows that the tables have.
            store.atomically(&mut || {
                kept.clear();
                let undone = Self::undo(store, &changes, false, &mut kept)?;
                let Some(mark) = mark else { return Ok(()) };
                if logged {
                    store.settle_added(mark, &undone)?;
                }
                let back = consumed.iter().filter(|c| !stays(c, &kept));
                let back: Vec<StreamId> = back.map(|c| c.stream.clone()).collect();
                left = store.settle_streams(mark, &back)?;
                let kept: Vec<Timestamp> = kept.iter().map(|k| k.made).collect();
                let end = TransactionEnd::RolledBack { kept: &kept };
                store.settle_changes(mark, clock.as_ref(), end).map(drop)
            })
        };
        if done.is_err() && store.keeps_all_or_nothing() {
            // Nothing was undone: the transaction is still open.
            drop(consumed);
            *self.changes.lock().map_err(|_| poisoned())? = Some(changes);
            return done;
        }
        let stay = consumed.iter().filter(|c| stays(c, &kept));
        let stay: Vec<String> = stay.map(|c| c.stream.key.qualified()).collect();
        drop(consumed);
        let undone = done.and_then(|()| {
            // Those in memory can't be put back, so they are undone last.
            Self::undo(store, &changes, true, &mut kept)?;
            let in_memory = changes.values().any(|change| change.temporary);
            let Some(mark) = mark.filter(|_| in_memory) else {
                return Ok(());
            };
            let kept: Vec<Timestamp> = kept.iter().map(|k| k.made).collect();
            let end = TransactionEnd::RolledBack { kept: &kept };
            store
                .settle_temporary_changes(mark, clock.as_ref(), end)
                .map(drop)
        });
        // While it has its mark, which the stores ask for.
        self.end();
        undone?;
        let left: Vec<String> = left.iter().map(|s| s.key.qualified()).collect();
        let mut why = Vec::new();
        if !kept.is_empty() {
            let kept: Vec<&str> = kept.iter().map(|k| k.name.as_str()).collect();
            let stay = if stay.is_empty() {
                String::new()
            } else {
                let stay = stay.join(", ");
                format!(", so what they have of stream {stay} stays consumed")
            };
            why.push(format!(
                "ROLLBACK of changes to {} after another session changed the same rows; \
                 the transaction has ended and these changes are kept{stay}",
                kept.join(", ")
            ));
        }
        if !left.is_empty() {
            why.push(format!(
                "ROLLBACK of what was consumed of stream {} after another server consumed more \
                 of it; the transaction has ended, and the stream doesn't give these rows again",
                left.join(", ")
            ));
        }
        if why.is_empty() {
            return Ok(());
        }
        Err(SfError::not_supported(why.join(". ")))
    }

    /// Rolls the transaction back when nobody is there to try it again, and so
    /// ends it in any case. When it can't be undone its rows stay in the
    /// tables, and the streams get them now or at the next start.
    pub(crate) fn close(&self, store: &dyn MetadataStore, clock: &Arc<dyn Clock>) -> SfResult<()> {
        // What was cancelled is the block, and not this: half of it would be
        // worse than either.
        let _never_cancelled = Cancel::default().enter();
        let done = self.rollback(store, clock);
        if self.is_open() && self.commit(store, clock.as_ref()).is_err() {
            self.abandon();
            // The session can live on, and its temporary tables have what they have.
            if let Some(mark) = self.mark()? {
                let end = TransactionEnd::Committed;
                store.settle_temporary_changes(mark, clock.as_ref(), end)?;
            }
            *self.changes.lock().map_err(|_| poisoned())? = None;
            self.end();
        }
        done
    }

    /// For a transaction that nobody ends any more: the store still has the
    /// streams for it, so they are refused to the others until the next start.
    pub(crate) fn abandon(&self) {
        // Also when the statement failed while it had them.
        let mut consumed = self.consumed.lock().unwrap_or_else(PoisonError::into_inner);
        consumed.drain(..).for_each(std::mem::forget);
    }

    /// Takes `changes` of the permanent or of the temporary tables out of
    /// `store`, but for those of the tables that it
    /// adds to `kept`. Gives the partitions with new rows that no table has
    /// any more.
    fn undo(
        store: &dyn MetadataStore,
        changes: &BTreeMap<TableKey, Change>,
        temporary: bool,
        kept: &mut Vec<Kept>,
    ) -> SfResult<Vec<String>> {
        let mut undone = Vec::new();
        let changes = changes.iter().filter(|(_, c)| c.temporary == temporary);
        for (([d, s, t], created_on), change) in changes {
            let created_on = *created_on;
            let mut keep = |name: [&String; 3]| {
                kept.push(Kept {
                    name: name.map(String::as_str).join("."),
                    made: created_on,
                });
            };
            // It can have been renamed. A table that is gone, or another one
            // of its name, is left alone.
            let written = (d.as_str(), s.as_str(), t.as_str());
            let mut of = store;
            let mut found = sequence::table_now(of, written, created_on)?;
            // One that was renamed to the name of a temporary table is behind
            // it: a `ROLLBACK` takes its rows back too (recorded 2027-01-01).
            if let (None, false, Some(behind)) = (&found, temporary, store.permanent_store()) {
                of = behind;
                found = sequence::table_now(of, written, created_on)?;
            }
            let Some(found) = found else {
                // Dropped or replaced meanwhile: `UNDROP` must not bring the
                // changes back.
                let mut mixed = false;
                store.amend_dropped(written, created_on, &mut |version| match change
                    .reverted(&version.partitions, &version.loads)
                {
                    Some((partitions, loads)) => {
                        version.partitions = partitions;
                        version.loads = loads;
                    }
                    None => mixed = true,
                })?;
                if mixed {
                    keep([d, s, t]);
                } else {
                    undone.extend_from_slice(&change.logged);
                }
                continue;
            };
            let (d, s, t) = (found.database, found.schema, found.name);
            let table = (d.as_str(), s.as_str(), t.as_str());
            let current = of.partitions(table)?;
            let loads = of.loads(table)?;
            let Some((partitions, left)) = change.reverted(&current, &loads) else {
                keep([&d, &s, &t]);
                continue;
            };
            let paths: Vec<String> = current.iter().map(|p| p.path.clone()).collect();
            let partitions = Partitions::Replace {
                expected: Some(&paths),
                parts: partitions,
                added: Added::none(),
            };
            let history = if left == loads {
                History::Add(Vec::new())
            } else {
                History::Replace(left)
            };
            if of.write_table(table, partitions, history)? {
                undone.extend_from_slice(&change.logged);
            } else {
                keep([&d, &s, &t]);
            }
        }
        Ok(undone)
    }
}

/// The metadata store as a session's statements see it: every call goes to
/// the store, and changes of a table's partitions and load history are
/// remembered by the session's transaction while one is open.
#[derive(Debug)]
pub(crate) struct Recording<'a> {
    inner: &'a dyn MetadataStore,
    txn: &'a Transaction,
    temporary: &'a Temporary,
    by: By<'a>,
}

/// The transaction of a session, and the clock that says when it ends.
pub(crate) type Transacting<'a> = (&'a Transaction, &'a Arc<dyn Clock>);

/// Who writes through a [`Recording`], for the log of the tables' changes (ADR 0022).
#[derive(Debug, Clone, Copy)]
pub(crate) struct By<'a> {
    /// For the time of each change, which isn't that of the statement's start.
    pub clock: &'a Arc<dyn Clock>,
    /// The statement's id, when it has one by now.
    pub statement: Option<&'a str>,
    /// Whether `AT (STATEMENT => …)` can name it.
    pub nameable: bool,
}

impl<'a> By<'a> {
    /// Nobody that `AT` can name.
    pub(crate) fn nobody(clock: &'a Arc<dyn Clock>) -> Self {
        Self {
            clock,
            statement: None,
            nameable: false,
        }
    }
}

impl<'a> Recording<'a> {
    pub(crate) fn new(
        inner: &'a Arc<dyn MetadataStore>,
        txn: &'a Transaction,
        temporary: &'a Temporary,
        by: By<'a>,
    ) -> Self {
        Self {
            inner: inner.as_ref(),
            txn,
            temporary,
            by,
        }
    }

    /// Makes the changes of this thread this statement's. Every method that changes a
    /// table calls it: a statement can call them on threads of its own.
    fn writing(&self) -> SfResult<Writing> {
        let author = Author {
            statement: self.by.statement.map(str::to_string),
            nameable: self.by.nameable,
            transaction: self.txn.mark()?,
            clock: Arc::clone(self.by.clock),
        };
        Ok(author.enter())
    }

    /// The store that has `table`: the session's for a temporary one.
    fn at(&self, table: (&str, &str, &str)) -> SfResult<&dyn MetadataStore> {
        let own = self.temporary.tables.of(self.inner, table)?;
        Ok(own.unwrap_or(self.inner))
    }

    /// Whether `key` is a view that a temporary table hides (recorded
    /// 2026-12-26).
    fn hides_view(&self, key: &ObjectKey) -> SfResult<bool> {
        let (Some(database), Some(schema)) = (&key.database, &key.schema) else {
            return Ok(false);
        };
        if key.kind != "VIEW" {
            return Ok(false);
        }
        let table = (database.as_str(), schema.as_str(), key.name.as_str());
        Ok(self.temporary.tables.of(self.inner, table)?.is_some())
    }

    /// Moves the changes of the table of `key` to that name, if they are under
    /// one that it had before it was renamed.
    fn follow(&self, changes: &mut BTreeMap<TableKey, Change>, key: &TableKey) -> SfResult<()> {
        let made = |(_, created_on): &&TableKey| *created_on == key.1;
        let same: Vec<TableKey> = changes.keys().filter(made).cloned().collect();
        for old in same {
            let [d, s, t] = &old.0;
            // Still at its name: another table that was made at the same time.
            if self.table(d, s, t)?.map(|found| found.created_on) == Some(old.1) {
                continue;
            }
            if let Some(change) = changes.remove(&old) {
                changes.insert(key.clone(), change);
                break;
            }
        }
        Ok(())
    }

    /// `added` as the log of the streams takes it: with the mark of the open
    /// transaction, and without anything for a temporary table, which can't
    /// have a stream here.
    fn marked(&self, table: (&str, &str, &str), added: Added) -> SfResult<Added> {
        if self.temporary.tables.of(self.inner, table)?.is_some() {
            return Ok(Added::none());
        }
        Ok(match self.txn.mark()? {
            Some(mark) => added.in_transaction(mark),
            None => added,
        })
    }

    /// Runs `change`, which changes the partitions of `table`, and remembers
    /// the table's lists around it. `loaded` are files it records as loaded,
    /// and `logged` the partitions that it enters in the log of the streams.
    fn changing<T>(
        &self,
        table: (&str, &str, &str),
        loaded: &[LoadedFile],
        logged: &[String],
        change: impl FnOnce(&dyn MetadataStore) -> SfResult<T>,
    ) -> SfResult<T> {
        // One change of a table's list at a time, over all sessions, so that
        // the lists before and after it differ by this change alone.
        let _writes = Writes::hold()?;
        let store = self.at(table)?;
        if !self.txn.is_open() {
            return change(store);
        }
        let Some(created_on) = store
            .table(table.0, table.1, table.2)?
            .map(|found| found.created_on)
        else {
            return change(store);
        };
        let before = store.partitions(table)?;
        let done = change(store)?;
        let after = store.partitions(table)?;
        let mut changes = self.txn.changes.lock().map_err(|_| poisoned())?;
        if let Some(changes) = changes.as_mut() {
            let key = table_key(table, created_on);
            if !changes.contains_key(&key) {
                self.follow(changes, &key)?;
            }
            let entry = changes.entry(key).or_insert_with(|| Change {
                before: before.clone(),
                added: Vec::new(),
                removed: Vec::new(),
                loaded: Vec::new(),
                emptied: None,
                logged: Vec::new(),
                temporary: !std::ptr::addr_eq(store, self.inner),
            });
            entry.add(&before, &after);
            entry.loaded.extend_from_slice(loaded);
            entry.logged.extend_from_slice(logged);
        }
        Ok(done)
    }
}

impl MetadataStore for Recording<'_> {
    /// As the store's, and when `work` fails the open transaction remembers
    /// what it did before the call, and nothing of `work`. Changes of the
    /// session's temporary objects are in memory and are not taken back, so
    /// `work` makes none that another change can follow.
    fn atomically(&self, work: &mut dyn FnMut() -> SfResult<()>) -> SfResult<()> {
        let before = self.txn.changes.lock().map_err(|_| poisoned())?.clone();
        let done = self.inner.atomically(work);
        if done.is_err() && self.inner.keeps_all_or_nothing() {
            *self.txn.changes.lock().map_err(|_| poisoned())? = before;
        }
        done
    }
    fn keeps_all_or_nothing(&self) -> bool {
        self.inner.keeps_all_or_nothing()
    }
    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        self.inner.create_database(db, mode)
    }
    fn drop_database(&self, name: &str) -> SfResult<bool> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        self.inner.drop_database(name)
    }
    fn undrop_database(&self, name: &str) -> SfResult<()> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        self.inner.undrop_database(name)
    }
    fn undrop_schema(&self, database: &str, name: &str) -> SfResult<()> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        self.inner.undrop_schema(database, name)
    }
    fn database(&self, name: &str) -> SfResult<Option<Database>> {
        self.inner.database(name)
    }
    fn databases(&self) -> SfResult<Vec<Database>> {
        self.inner.databases()
    }
    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        self.inner.create_schema(schema, mode)
    }
    fn set_comment(&self, database: &str, schema: Option<&str>, comment: &str) -> SfResult<bool> {
        commit()?;
        self.inner.set_comment(database, schema, comment)
    }
    fn set_retention(
        &self,
        database: &str,
        schema: Option<&str>,
        days: Option<u64>,
    ) -> SfResult<bool> {
        commit()?;
        self.inner.set_retention(database, schema, days)
    }

    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        self.inner.drop_schema(database, name)
    }
    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>> {
        self.inner.schema(database, name)
    }
    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>> {
        self.inner.schemas(database)
    }
    fn create_table(&self, table: Table, mode: CreateMode) -> SfResult<Created> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        match self.temporary.tables.create(self.inner, table, mode)? {
            Ok(created) => Ok(created),
            Err(permanent) => self.inner.create_table(permanent, mode),
        }
    }
    fn create_filled_table(
        &self,
        table: Table,
        mode: CreateMode,
        parts: Vec<PartitionMeta>,
    ) -> SfResult<Created> {
        commit()?;
        let _writing = self.writing()?;
        // The rows go where the table went, also when a temporary table hides
        // a permanent one of its name; and nobody changes it in between.
        let _writes = Writes::hold()?;
        let key = [&table.database, &table.schema, &table.name].map(Clone::clone);
        match self.temporary.tables.create(self.inner, table, mode)? {
            Ok(created) => {
                if created != Created::AlreadyExisted {
                    self.add_partitions((&key[0], &key[1], &key[2]), parts, Added::none())?;
                }
                Ok(created)
            }
            Err(permanent) => self.inner.create_filled_table(permanent, mode, parts),
        }
    }
    fn drop_table(
        &self,
        database: &str,
        schema: &str,
        name: &str,
        at: Timestamp,
    ) -> SfResult<bool> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        let table = (database, schema, name);
        // The name is the temporary view's.
        if self.temporary.has_view(self.inner, table)? {
            return Ok(false);
        }
        Ok(self.temporary.tables.drop(self.inner, table, at)?
            || self.inner.drop_table(database, schema, name, at)?)
    }
    fn amend_dropped(
        &self,
        table: (&str, &str, &str),
        created_on: Timestamp,
        amend: &mut dyn FnMut(&mut DroppedVersion),
    ) -> SfResult<bool> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        // Another session can't drop a temporary table of this one.
        self.inner.amend_dropped(table, created_on, amend)
    }
    fn dropped_on(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Timestamp>> {
        // Its clock says whose days are over.
        let _writing = self.writing()?;
        let table = (database, schema, name);
        let own = self.temporary.tables.dropped_on(self.inner, table)?;
        Ok(own.max(self.inner.dropped_on(database, schema, name)?))
    }
    fn undrops_temporary(&self, database: &str, schema: &str, name: &str) -> SfResult<bool> {
        // Its clock says whose days are over.
        let _writing = self.writing()?;
        let table = (database, schema, name);
        let own = self.temporary.tables.dropped_on(self.inner, table)?;
        // The one dropped last: a permanent one when both went at once.
        Ok(own > self.inner.dropped_on(database, schema, name)?)
    }
    fn undrop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<()> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        let table = (database, schema, name);
        if self.undrops_temporary(database, schema, name)? {
            self.temporary.tables.undrop(table)
        } else {
            self.inner.undrop_table(database, schema, name)
        }
    }
    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        // A temporary view hides a table of its name from every statement
        // (recorded). The lists of tables still have it.
        if self
            .temporary
            .has_view(self.inner, (database, schema, name))?
        {
            return Ok(None);
        }
        self.at((database, schema, name))?
            .table(database, schema, name)
    }
    fn listed_table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        if self
            .temporary
            .has_view(self.inner, (database, schema, name))?
        {
            return Ok(None);
        }
        self.at((database, schema, name))?
            .listed_table(database, schema, name)
    }
    fn tables(&self, database: Option<&str>, schema: Option<&str>) -> SfResult<Vec<Table>> {
        let found = self.inner.tables(database, schema)?;
        let tables = &self.temporary.tables;
        tables.among(self.inner, (database, schema), found)
    }
    fn table_versions(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<snowmock_catalog::TableVersion>> {
        let found = self.inner.table_versions(database, schema)?;
        let tables = &self.temporary.tables;
        tables.among_versions(self.inner, (database, schema), found)
    }
    fn hidden_tables(&self, database: &str) -> SfResult<Vec<(Table, Vec<PartitionMeta>)>> {
        self.temporary.tables.hidden(self.inner, database)
    }
    fn hidden_table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        let table = (database, schema, name);
        if self.temporary.has_view(self.inner, table)? {
            return self.inner.listed_table(database, schema, name);
        }
        self.temporary.tables.hidden_table(self.inner, table)
    }
    fn hidden_objects(&self, kind: &str, database: &str) -> SfResult<Vec<CatalogObject>> {
        self.temporary.hidden(self.inner, kind, database)
    }
    fn permanent_store(&self) -> Option<&dyn MetadataStore> {
        Some(self.inner)
    }
    fn permanent_grants(&self) -> SfResult<Vec<snowmock_catalog::Grant>> {
        self.inner.grants()
    }
    fn permanent_object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
        self.inner.object(key)
    }
    fn update_table(&self, old_name: (&str, &str, &str), table: Table) -> SfResult<()> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        let tables = &self.temporary.tables;
        match tables.update(self.inner, old_name, table)? {
            Some(permanent) => self.inner.update_table(old_name, permanent),
            None => Ok(()),
        }
    }
    fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        self.inner.replace_defaults(old, new)?;
        self.temporary.tables.replace_defaults(old, new)
    }
    fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        self.temporary.tables.follow_renamed(renamed)?;
        self.inner.follow_renamed(renamed)
    }
    fn touch_table(&self, table: (&str, &str, &str), at: Timestamp) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        self.at(table)?.touch_table(table, at)
    }
    fn create_object(&self, object: CatalogObject, mode: CreateMode) -> SfResult<Created> {
        commit()?;
        match self.temporary.create(self.inner, object, mode)? {
            Ok(created) => Ok(created),
            Err(permanent) => {
                let key = permanent.key.clone();
                let created = self.inner.create_object(permanent, mode)?;
                if created == Created::Replaced {
                    self.temporary.follow(&key, None)?;
                }
                Ok(created)
            }
        }
    }
    fn object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
        match self.temporary.object(self.inner, key)? {
            None => self.inner.object(key),
            found => Ok(found),
        }
    }
    fn objects(
        &self,
        kind: &str,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<CatalogObject>> {
        let found = self.inner.objects(kind, database, schema)?;
        self.temporary
            .among(self.inner, (kind, database, schema), found)
    }
    /// Without those of the session.
    fn object_pasts(
        &self,
        kind: &str,
        database: &str,
        schema: &str,
    ) -> SfResult<Vec<(CatalogObject, Option<Timestamp>)>> {
        self.inner.object_pasts(kind, database, schema)
    }
    fn drop_object(&self, key: &ObjectKey, at: Timestamp) -> SfResult<bool> {
        commit()?;
        if self.hides_view(key)? {
            return Err(SfError::new(
                "002203",
                "02000",
                "SQL compilation error: Object found is of type 'TABLE', not specified type 'VIEW'.",
            ));
        }
        if self.temporary.drop(self.inner, key, at)? {
            return Ok(true);
        }
        let dropped = self.inner.drop_object(key, at)?;
        if dropped {
            self.temporary.follow(key, None)?;
        }
        Ok(dropped)
    }
    fn undrop_object(&self, key: &ObjectKey) -> SfResult<()> {
        commit()?;
        if self.temporary.undrop(self.inner, key)? {
            return Ok(());
        }
        // A dropped stage's files are gone, so it can't come back (recorded).
        if key.kind == "STAGE" && self.inner.object(key)?.is_none() {
            return Err(not_to_restore("Stage", &key.name));
        }
        self.inner.undrop_object(key)
    }
    fn update_object(&self, old: &ObjectKey, object: CatalogObject) -> SfResult<()> {
        commit()?;
        if self.temporary.update(self.inner, old, &object)? {
            return Ok(());
        }
        let new = object.key.clone();
        self.inner.update_object(old, object)?;
        if &new != old {
            self.temporary.follow(old, Some(&new))?;
        }
        Ok(())
    }
    fn add_partitions(
        &self,
        table: (&str, &str, &str),
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<()> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        let added = self.marked(table, added)?;
        let logged = added.paths().to_vec();
        self.changing(table, &[], &logged, |store| {
            store.add_partitions(table, parts, added)
        })
    }
    fn replace_partitions(
        &self,
        table: (&str, &str, &str),
        expected: Option<&[String]>,
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<bool> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        let added = self.marked(table, added)?;
        let logged = added.paths().to_vec();
        self.changing(table, &[], &logged, |store| {
            store.replace_partitions(table, expected, parts, added)
        })
    }
    fn partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        self.at(table)?.partitions(table)
    }
    fn start_stream(
        &self,
        stream: &ObjectKey,
        table: (&str, &str, &str),
        at: Timestamp,
    ) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        self.inner.start_stream(stream, table, at)
    }
    fn stream_offset(&self, stream: &ObjectKey) -> SfResult<Option<StreamOffset>> {
        self.inner.stream_offset(stream)
    }
    fn stream_rows(
        &self,
        stream: &ObjectKey,
        until: Option<u64>,
        _transaction: Option<u32>,
    ) -> SfResult<StreamRows> {
        let until = until.or(self.txn.log_end()?);
        self.inner.stream_rows(stream, until, self.txn.mark()?)
    }
    fn consume_stream(
        &self,
        read: &StreamRead,
        at: Timestamp,
        _transaction: Option<u32>,
    ) -> SfResult<bool> {
        commit()?;
        let _writes = Writes::hold()?;
        self.inner.consume_stream(read, at, self.txn.mark()?)
    }
    fn settle_streams(&self, mark: u32, back: &[StreamId]) -> SfResult<Vec<StreamId>> {
        commit()?;
        self.inner.settle_streams(mark, back)
    }
    fn log_end(&self) -> SfResult<u64> {
        self.inner.log_end()
    }
    fn logged_partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        self.at(table)?.logged_partitions(table)
    }
    fn begin_histories(&self, at: Timestamp) -> SfResult<()> {
        self.inner.begin_histories(at)
    }
    fn past(&self, table: (&str, &str, &str)) -> SfResult<Option<snowmock_catalog::TablePast>> {
        self.at(table)?.past(table)
    }
    fn settle_changes(
        &self,
        mark: u32,
        clock: &dyn Clock,
        end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>> {
        self.inner.settle_changes(mark, clock, end)
    }
    fn settle_temporary_changes(
        &self,
        mark: u32,
        clock: &dyn Clock,
        end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>> {
        self.temporary.tables.settle_changes(mark, clock, end)
    }
    fn schema_pasts(
        &self,
        database: &str,
        schema: &str,
    ) -> SfResult<Vec<snowmock_catalog::SchemaPast>> {
        self.inner.schema_pasts(database, schema)
    }
    fn open_transaction(&self) -> SfResult<Option<u32>> {
        self.txn.mark()
    }
    fn named_change(&self, statement: &str) -> SfResult<Option<NamedChange>> {
        self.inner.named_change(statement)
    }
    fn last_moment(&self) -> SfResult<Moment> {
        self.inner.last_moment()
    }
    fn settle_added(&self, mark: u32, undone: &[String]) -> SfResult<()> {
        commit()?;
        self.inner.settle_added(mark, undone)
    }
    fn record_loads(&self, table: (&str, &str, &str), files: Vec<LoadedFile>) -> SfResult<()> {
        commit()?;
        let loaded = files.clone();
        self.changing(table, &loaded, &[], |store| {
            store.record_loads(table, files)
        })
    }
    fn loads(&self, table: (&str, &str, &str)) -> SfResult<Vec<LoadedFile>> {
        self.at(table)?.loads(table)
    }
    fn clear_loads(&self, table: (&str, &str, &str)) -> SfResult<()> {
        commit()?;
        let none = Partitions::Append {
            parts: Vec::new(),
            added: Added::none(),
        };
        self.write_table(table, none, History::Replace(Vec::new()))
            .map(drop)
    }
    fn write_table(
        &self,
        table: (&str, &str, &str),
        partitions: Partitions<'_>,
        history: History,
    ) -> SfResult<bool> {
        commit()?;
        let _writing = self.writing()?;
        let _writes = Writes::hold()?;
        let partitions = match partitions {
            Partitions::Append { parts, added } => Partitions::Append {
                parts,
                added: self.marked(table, added)?,
            },
            Partitions::Replace {
                expected,
                parts,
                added,
            } => Partitions::Replace {
                expected,
                parts,
                added: self.marked(table, added)?,
            },
        };
        let (Partitions::Append { added, .. } | Partitions::Replace { added, .. }) = &partitions;
        let logged = added.paths().to_vec();
        let (loaded, emptied) = match &history {
            History::Add(files) => (files.clone(), None),
            History::Replace(files) => (Vec::new(), Some(files.clone())),
        };
        let write = |store: &dyn MetadataStore| store.write_table(table, partitions, history);
        let Some(files) = emptied else {
            return self.changing(table, &loaded, &logged, write);
        };
        let store = self.at(table)?;
        let before = store.loads(table)?;
        let found = store.table(table.0, table.1, table.2)?;
        let done = self.changing(table, &[], &logged, write)?;
        let Some(found) = found.filter(|_| done) else {
            return Ok(done);
        };
        let mut changes = self.txn.changes.lock().map_err(|_| poisoned())?;
        let key = table_key(table, found.created_on);
        if let Some(change) = changes.as_mut().and_then(|c| c.get_mut(&key)) {
            let own = std::mem::take(&mut change.loaded);
            // Emptied twice, only the first time counts.
            change
                .emptied
                .get_or_insert_with(|| before.into_iter().filter(|f| !own.contains(f)).collect());
            change.loaded = files;
        }
        Ok(done)
    }
    fn set_grants_on(&self, key: &ObjectKey, grants: Vec<snowmock_catalog::Grant>) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        let on = Securable::Object(key.clone());
        if let Some(own) = self.temporary.tables.of_grant(self.inner, &on)? {
            return own.set_grants_on(key, grants);
        }
        if self.temporary.has(self.inner, &on)? {
            self.temporary
                .change_grants(self.inner, key, |own, _| *own = grants)?;
            return Ok(());
        }
        self.inner.set_grants_on(key, grants)
    }

    fn grant_permanent(&self, grants: Vec<snowmock_catalog::Grant>) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        self.inner.grant(grants)
    }
    fn grant(&self, grants: Vec<snowmock_catalog::Grant>) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        let mut kept = Vec::with_capacity(grants.len());
        for grant in grants {
            if let Some(own) = self.temporary.tables.of_grant(self.inner, &grant.on)? {
                own.grant(vec![grant])?;
                continue;
            }
            match &grant.on {
                Securable::Object(key) if self.temporary.has(self.inner, &grant.on)? => {
                    let key = key.clone();
                    self.temporary.change_grants(self.inner, &key, |own, _| {
                        grant::add_all(own, vec![grant]);
                    })?;
                }
                _ => kept.push(grant),
            }
        }
        self.inner.grant(kept)
    }
    fn revoke(&self, revokes: &[snowmock_catalog::Revoke]) -> SfResult<Vec<usize>> {
        commit()?;
        let _writes = Writes::hold()?;
        let (mut kept, mut places) = (Vec::new(), Vec::new());
        let mut changed = vec![0; revokes.len()];
        for (at, revoke) in revokes.iter().enumerate() {
            if let Some(own) = self.temporary.tables.of_grant(self.inner, &revoke.on)? {
                changed[at] = own.revoke(std::slice::from_ref(revoke))?.iter().sum();
                continue;
            }
            let own = match &revoke.on {
                Securable::Object(key) => {
                    self.temporary.change_grants(self.inner, key, |own, _| {
                        grant::remove_all(own, std::slice::from_ref(revoke))
                    })?
                }
                _ => None,
            };
            if let Some(own) = own {
                changed[at] = own.iter().sum();
            } else {
                kept.push(revoke.clone());
                places.push(at);
            }
        }
        for (at, n) in places.into_iter().zip(self.inner.revoke(&kept)?) {
            changed[at] = n;
        }
        Ok(changed)
    }
    fn transfer(&self, transfers: &[snowmock_catalog::NewOwner]) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        let (mut own, mut kept) = (Vec::new(), Vec::new());
        for transfer in transfers {
            let on = Securable::Object(transfer.key.clone());
            let table = self.temporary.tables.of_grant(self.inner, &on)?;
            if table.is_some() || self.temporary.has(self.inner, &on)? {
                own.push(transfer);
            } else {
                kept.push(transfer.clone());
            }
        }
        self.inner.transfer(&kept)?;
        for transfer in own {
            if let Some(table) = self.temporary.tables.of_key(self.inner, &transfer.key)? {
                table.transfer(std::slice::from_ref(transfer))?;
                continue;
            }
            self.temporary
                .change_grants(self.inner, &transfer.key, |grants, owner| {
                    let old = std::mem::replace(owner, transfer.owner.clone());
                    grant::transferred(grants, transfer, &old);
                })?;
        }
        Ok(())
    }
    fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        commit()?;
        let _writes = Writes::hold()?;
        self.inner.reassign(from, to)?;
        self.temporary.reassign(from, to)
    }
    fn grants(&self) -> SfResult<Vec<snowmock_catalog::Grant>> {
        self.temporary.with_grants(self.inner, self.inner.grants()?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

    use crate::{Credentials, RequestedContext, Service, StatementKind};

    struct Fixture {
        svc: Service,
        clock: Arc<VirtualClock>,
        token: String,
    }

    impl Fixture {
        /// A session in `DB.PUBLIC` with the table `T (ID NUMBER, NAME VARCHAR)`.
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
            let svc = Service::new(clock.clone());
            let token = Self::login(&svc);
            let fixture = Self { svc, clock, token };
            fixture.run("create database db");
            fixture.run("create table t (id number, name varchar)");
            fixture
        }

        fn login(svc: &Service) -> String {
            let who = Credentials {
                account: None,
                user: Some("tester".into()),
            };
            let context = RequestedContext {
                database: Some("DB".into()),
                ..RequestedContext::default()
            };
            svc.login(&who, &context).unwrap().session_token
        }

        fn run_as(&self, token: &str, sql: &str) -> Vec<Vec<String>> {
            self.svc
                .execute(token, sql)
                .unwrap_or_else(|e| panic!("{sql}: {:?}", e.error))
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|v| match v {
                            Value::Text(t) => t,
                            Value::Number { unscaled, .. } => unscaled.to_string(),
                            other => format!("{other:?}"),
                        })
                        .collect()
                })
                .collect()
        }

        fn run(&self, sql: &str) -> Vec<Vec<String>> {
            self.run_as(&self.token, sql)
        }

        fn error(&self, sql: &str) -> SfError {
            self.svc.execute(&self.token, sql).unwrap_err().error
        }

        fn ids(&self) -> Vec<String> {
            let rows = self.run("select id from t order by id");
            rows.into_iter().map(|mut r| r.remove(0)).collect()
        }
    }

    #[test]
    fn rollback_undoes_and_commit_keeps() {
        let f = Fixture::new();
        f.run("insert into t values (1, 'kept')");
        let begun = f.svc.execute(&f.token, "BEGIN").unwrap();
        assert_eq!(begun.kind, StatementKind::Begin);
        assert_eq!(
            begun.rows,
            [[Value::text("Statement executed successfully.")]]
        );
        f.run("insert into t values (2, 'gone')");
        f.run("update t set name = 'changed' where id = 1");
        f.run("delete from t where id = 2");
        f.run("insert into t values (3, 'gone')");
        // The transaction sees its own changes.
        assert_eq!(
            f.run("select id, name from t order by id"),
            [["1", "changed"], ["3", "gone"]]
        );
        f.run("ROLLBACK");
        assert_eq!(f.run("select id, name from t order by id"), [["1", "kept"]]);

        f.run("begin transaction name load");
        f.run("insert into t values (4, 'stays')");
        f.run("commit");
        // Nothing is open: a ROLLBACK has nothing to undo.
        f.run("rollback");
        assert_eq!(f.ids(), ["1", "4"]);
        // A second BEGIN in a transaction opens no second one.
        f.run("start transaction");
        f.run("insert into t values (5, 'x')");
        f.run("begin");
        f.run("insert into t values (6, 'x')");
        f.run("rollback");
        assert_eq!(f.ids(), ["1", "4"]);
    }

    #[test]
    fn without_a_transaction_every_statement_is_kept() {
        let f = Fixture::new();
        f.run("insert into t values (1, 'a')");
        f.run("rollback");
        assert_eq!(f.ids(), ["1"]);
    }

    #[test]
    fn autocommit_off_opens_a_transaction_with_the_first_statement() {
        let f = Fixture::new();
        f.run("alter session set autocommit = false");
        f.run("insert into t values (1, 'a')");
        f.run("rollback");
        assert_eq!(f.ids(), Vec::<String>::new());
        f.run("insert into t values (2, 'b')");
        f.run("commit");
        f.run("insert into t values (3, 'c')");
        // Turning it on commits what is open.
        f.run("alter session set autocommit = true");
        f.run("rollback");
        assert_eq!(f.ids(), ["2", "3"]);
        f.run("insert into t values (4, 'd')");
        f.run("rollback");
        assert_eq!(f.ids(), ["2", "3", "4"]);
        // Another parameter leaves a transaction open.
        f.run("begin");
        f.run("insert into t values (5, 'e')");
        f.run("alter session set timezone = 'UTC'");
        f.run("rollback");
        assert_eq!(f.ids(), ["2", "3", "4"]);
    }

    #[test]
    fn a_change_of_the_catalog_commits() {
        let f = Fixture::new();
        f.run("begin");
        f.run("insert into t values (1, 'a')");
        f.run("create table u (id number)");
        f.run("rollback");
        assert_eq!(f.ids(), ["1"]);
        assert_eq!(f.run("select count(*) from u"), [["0"]]);
        // TRUNCATE is such a statement too, and is not undone itself.
        f.run("begin");
        f.run("insert into t values (2, 'b')");
        f.run("truncate table t");
        f.run("rollback");
        assert_eq!(f.ids(), Vec::<String>::new());
    }

    #[test]
    fn rollback_keeps_what_other_sessions_did() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        f.run("insert into t values (1, 'base')");
        f.run("begin");
        f.run("insert into t values (2, 'mine')");
        f.run("delete from t where id = 1");
        // Not isolated: the other session sees the open transaction's rows.
        assert_eq!(f.run_as(&other, "select id from t order by id"), [["2"]]);
        f.run_as(&other, "insert into t values (3, 'theirs')");
        f.run("rollback");
        assert_eq!(f.ids(), ["1", "3"]);
    }

    #[test]
    fn rollback_keeps_what_others_did_between_its_statements() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        f.run("begin");
        f.run("insert into t values (2, 'mine')");
        f.run_as(&other, "insert into t values (3, 'theirs')");
        f.run("insert into t values (4, 'mine')");
        f.run("rollback");
        assert_eq!(f.ids(), ["3"]);
    }

    #[test]
    fn rollback_refuses_when_another_session_rewrote_its_rows() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        f.run("insert into t values (1, 'a')");
        f.run("insert into t values (2, 'b')");
        f.run("begin");
        f.run("delete from t where id = 1");
        // The other session rewrites the partition the DELETE wrote.
        f.run_as(&other, "update t set name = 'theirs' where id = 2");
        let refused = f.error("rollback");
        assert_eq!(refused.code, "SNOWMOCK-0001");
        assert!(
            refused.message.contains("DB.PUBLIC.T"),
            "{}",
            refused.message
        );
        // Nothing was put back half: the rows are as the two sessions left them.
        assert_eq!(
            f.run("select id, name from t order by id"),
            [["2", "theirs"]]
        );
        // The transaction is over.
        f.run("insert into t values (3, 'c')");
        f.run("rollback");
        assert_eq!(f.ids(), ["2", "3"]);
    }

    #[test]
    fn rollback_gives_an_untouched_table_its_old_order_back() {
        let f = Fixture::new();
        f.run("insert into t values (1, 'a')");
        f.run("insert into t values (2, 'b')");
        let before = f.run("select id from t");
        f.run("begin");
        f.run("update t set name = 'x' where id = 1");
        f.run("insert into t values (3, 'c')");
        f.run("delete from t where id = 3");
        f.run("rollback");
        assert_eq!(f.run("select id from t"), before);
        assert_eq!(f.run("select name from t order by id"), [["a"], ["b"]]);
    }

    #[test]
    fn rollback_leaves_a_table_alone_that_was_made_anew() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        f.run("insert into t values (1, 'old')");
        f.run("begin");
        f.run("delete from t");
        // Another session replaces the table; in a test the clock stands
        // still, so it is moved to give the new table another time.
        f.clock.advance_micros(1);
        f.run_as(
            &other,
            "create or replace table t (id number, name varchar)",
        );
        f.run_as(&other, "insert into t values (9, 'new')");
        f.run("rollback");
        assert_eq!(f.ids(), ["9"]);
    }

    /// All that a transaction did to a table is undone together, whatever
    /// names the table has had meanwhile (#574).
    #[test]
    fn rollback_follows_a_table_that_is_renamed() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        // A clock that stands still gives every table the same time.
        f.clock.advance_micros(1);
        f.run("create table a (id number)");
        f.run("insert into a values (1), (2)");
        let ids = |f: &Fixture, t: &str| f.run(&format!("select id from {t} order by id"));
        // Renamed once, with and without a change under the new name, and
        // there and back.
        for (renames, last) in [
            (&["a to b"][..], Some("insert into b values (4)")),
            (&["a to b"], None),
            (&["a to b", "b to a"], None),
            (&["a to b", "b to c"], Some("delete from c where id = 1")),
        ] {
            f.run("begin");
            f.run("insert into a values (3)");
            f.run("delete from a where id = 2");
            let change = |rename: &'static str| {
                let (from, to) = rename.split_once(" to ").unwrap();
                f.run_as(&other, &format!("alter table {from} rename to {to}"));
                to
            };
            let mut name = change(renames[0]);
            if let Some(sql) = last.filter(|_| renames.len() == 1) {
                f.run(sql);
            }
            if let Some(rename) = renames.get(1) {
                if name == "b" {
                    f.run("insert into b values (5)");
                }
                name = change(rename);
                if let Some(sql) = last {
                    f.run(sql);
                }
            }
            f.run("rollback");
            assert_eq!(ids(&f, name), [["1"], ["2"]], "{renames:?} {last:?}");
            if name != "a" {
                f.run_as(&other, &format!("alter table {name} rename to a"));
            }
        }
        // Another table that has the old name is left alone.
        f.run("begin");
        f.run("insert into a values (3)");
        f.run_as(&other, "alter table a rename to b");
        f.clock.advance_micros(1);
        f.run_as(&other, "create table a (id number)");
        f.run("insert into a values (9)");
        f.run("rollback");
        assert_eq!(ids(&f, "b"), [["1"], ["2"]]);
        assert_eq!(ids(&f, "a"), Vec::<Vec<String>>::new());
    }

    /// A table that got the name of a temporary one is behind it, and is undone
    /// there.
    #[test]
    fn rollback_reaches_a_table_that_a_temporary_one_hides() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        f.clock.advance_micros(1);
        f.run("create table a (id number)");
        f.run("begin");
        f.run("insert into a values (3)");
        f.clock.advance_micros(1);
        f.run("create temporary table b (id number)");
        // Creating the table committed; a new transaction.
        f.run("begin");
        f.run("insert into a values (4)");
        f.run_as(&other, "alter table a rename to b");
        f.run("rollback");
        assert!(f.run("select id from b").is_empty(), "the temporary one");
        f.run("drop table b");
        assert_eq!(f.run("select id from b").len(), 1);
    }

    /// The files a transaction loaded leave the history of the renamed table.
    #[test]
    fn rollback_forgets_the_loads_of_a_renamed_table() {
        let f = crate::stage_exec::tests::Fixture::new();
        let other = f.other_session();
        f.put("put file:///tmp/a.csv @s", "a.csv", "1,a\n");
        f.put("put file:///tmp/b.csv @s", "b.csv", "2,b\n");
        f.then("begin");
        f.then("copy into t from @s files = ('a.csv')");
        other.then("alter table t rename to u");
        f.then("copy into u from @s files = ('b.csv')");
        other.then("alter table u rename to v");
        f.then("rollback");
        let rows = f.then("copy into v from @s").rows;
        assert_eq!(rows.len(), 2, "both files load again");
    }

    #[test]
    fn closing_a_session_rolls_its_transaction_back() {
        let f = Fixture::new();
        let other = Fixture::login(&f.svc);
        f.run_as(&other, "begin");
        f.run_as(&other, "insert into t values (1, 'a')");
        f.svc.close(&other).unwrap();
        assert_eq!(f.ids(), Vec::<String>::new());
    }

    #[test]
    fn a_rolled_back_copy_can_load_its_files_again() {
        let f = Fixture::new();
        f.run("create stage s");
        let key = match f
            .svc
            .execute(&f.token, "PUT file:///a.csv @s")
            .unwrap()
            .transfer
        {
            Some(crate::Transfer::Upload(upload)) => format!("{}/a.csv", upload.location),
            other => panic!("{other:?}"),
        };
        f.svc
            .stage_put(&key, b"1,a\n".to_vec(), None, true)
            .unwrap();
        f.run("begin");
        assert_eq!(f.run("COPY INTO t FROM @s").len(), 1);
        f.run("rollback");
        assert_eq!(f.ids(), Vec::<String>::new());
        // The load is forgotten with the rows.
        assert_eq!(f.run("COPY INTO t FROM @s")[0][1], "LOADED");
        assert_eq!(f.ids(), ["1"]);
        // An overwrite forgets the load, and a rollback brings that back too
        // (recorded on Snowflake, 2026-12-25).
        f.run("begin");
        f.run("insert overwrite into t values (2, 'b')");
        f.run("rollback");
        assert_eq!(
            f.run("COPY INTO t FROM @s"),
            [["Copy executed with 0 files processed."]]
        );
        assert_eq!(f.ids(), ["1"]);
        // Loaded again inside the transaction: once, as before it.
        f.run("begin");
        f.run("insert overwrite into t values (2, 'b')");
        assert_eq!(f.run("COPY INTO t FROM @s")[0][1], "LOADED");
        f.run("rollback");
        assert_eq!(f.ids(), ["1"]);
        assert_eq!(f.run("COPY INTO t FROM @s").len(), 1);
        assert_eq!(f.ids(), ["1"]);
        f.run("insert overwrite into t values (2, 'b')");
        assert_eq!(f.run("COPY INTO t FROM @s")[0][1], "LOADED");
    }

    #[test]
    fn describing_begins_and_ends_nothing() {
        let f = Fixture::new();
        f.run("begin");
        f.run("insert into t values (1, 'a')");
        let binds = std::collections::BTreeMap::new();
        f.svc.describe(&f.token, "commit", &binds).unwrap();
        f.run("rollback");
        assert_eq!(f.ids(), Vec::<String>::new());
        assert_eq!(f.error("begin work now").code, "001003");
    }
}
