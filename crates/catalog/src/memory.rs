//! In-memory metadata store, for tests and runs without a data directory.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use snowmock_core::{Clock, SfError, SfResult, Timestamp};

use crate::constraint::{Renamed, follow};
use crate::grant::{self, Grant, NewOwner, Revoke};
use crate::history::{
    Author, Cleaning, Definition, Moment, NamedChange, SchemaPast, TableChange, TableEvent,
    TableHistory, TablePast, TransactionEnd, difference,
};
use crate::load::{History, LoadedFile, Partitions};
use crate::model::{
    ColumnDef, CreateMode, Created, Database, Schema, Table, already_exists, does_not_exist,
    not_to_restore,
};
use crate::object::{CatalogObject, ObjectKey};
use crate::partition::PartitionMeta;
use crate::retention;
use crate::store::{DroppedVersion, MetadataStore, TableVersion};
use crate::stream_log::{Added, StreamId, StreamOffset, StreamRead, StreamRows};

#[derive(Debug, Default)]
struct SchemaEntry {
    info: Option<Schema>,
    tables: BTreeMap<String, Table>,
    /// Partitions per table name; dropped together with the table or schema.
    partitions: BTreeMap<String, Vec<PartitionMeta>>,
    /// Load history per table name; goes where the table's partitions go.
    loads: BTreeMap<String, Vec<LoadedFile>>,
    /// The table's number in the log of the streams, for one that is in it.
    sources: BTreeMap<String, u64>,
    /// What is known of each table's past (ADR 0022).
    histories: BTreeMap<String, Option<TableHistory>>,
    /// The tables that `UNDROP` can restore, in the order they were dropped.
    dropped: Vec<DroppedTable>,
}

#[derive(Debug)]
struct DroppedTable {
    table: Table,
    partitions: Vec<PartitionMeta>,
    loads: Vec<LoadedFile>,
    source: Option<u64>,
    history: Option<TableHistory>,
    grants: Vec<Grant>,
    at: Timestamp,
}

impl SchemaEntry {
    /// Takes the table `name` out, and keeps it for `UNDROP` with `grants`
    /// unless its retention time is 0. `of_database` is that of the database, and
    /// `log` enters the drop in its history.
    fn set_aside(
        &mut self,
        name: &str,
        grants: Vec<Grant>,
        at: Timestamp,
        of_database: Option<u64>,
        log: impl FnOnce(&mut Option<TableHistory>) -> SfResult<()>,
    ) -> SfResult<bool> {
        // What a table without a value of its own has.
        let inherited = self
            .info
            .as_ref()
            .and_then(|schema| schema.retention_days)
            .or(of_database);
        let partitions = self.partitions.remove(name).unwrap_or_default();
        let loads = self.loads.remove(name).unwrap_or_default();
        let source = self.sources.remove(name);
        let mut history = self.histories.remove(name).flatten();
        let Some(table) = self.tables.remove(name) else {
            return Ok(false);
        };
        if table.settings.retention_days.or(inherited) != Some(0) {
            log(&mut history)?;
            self.dropped.push(DroppedTable {
                table,
                partitions,
                loads,
                source,
                history,
                grants,
                at,
            });
        }
        Ok(true)
    }
}

type Databases = BTreeMap<String, DatabaseEntry>;
type DroppedDatabases = Vec<KeptContainer<DatabaseEntry>>;

/// Every schema, also the dropped ones and those of dropped databases, each
/// with whether it is out of sight.
fn all_schemas<'a>(
    dbs: &'a mut Databases,
    dropped: &'a mut DroppedDatabases,
) -> impl Iterator<Item = (bool, &'a mut SchemaEntry)> {
    dbs.values_mut()
        .map(|db| (false, db))
        .chain(dropped.iter_mut().map(|kept| (true, &mut kept.entry)))
        .flat_map(|(gone, db)| {
            db.schemas
                .values_mut()
                .map(move |s| (gone, s))
                .chain(db.dropped_schemas.iter_mut().map(|k| (true, &mut k.entry)))
        })
}

/// The grants that are kept with anything dropped: for `UNDROP` of a table, of
/// a catalog object, or of a database or schema.
fn kept_grants<'a>(
    dbs: &'a mut Databases,
    dropped: &'a mut DroppedDatabases,
    objects: &'a mut [ObjectEntry],
) -> Vec<&'a mut Vec<Grant>> {
    fn of_schema<'a>(schema: &'a mut SchemaEntry, out: &mut Vec<&'a mut Vec<Grant>>) {
        out.extend(schema.dropped.iter_mut().map(|d| &mut d.grants));
    }
    fn of_container<'a, T>(
        kept: &'a mut KeptContainer<T>,
        out: &mut Vec<&'a mut Vec<Grant>>,
    ) -> &'a mut T {
        out.push(&mut kept.grants);
        out.extend(kept.objects.iter_mut().map(|o| &mut o.grants));
        &mut kept.entry
    }
    fn of_database<'a>(db: &'a mut DatabaseEntry, out: &mut Vec<&'a mut Vec<Grant>>) {
        for schema in db.schemas.values_mut() {
            of_schema(schema, out);
        }
        for kept in &mut db.dropped_schemas {
            let schema = of_container(kept, out);
            of_schema(schema, out);
        }
    }
    let mut out: Vec<&mut Vec<Grant>> = objects.iter_mut().map(|o| &mut o.grants).collect();
    for db in dbs.values_mut() {
        of_database(db, &mut out);
    }
    for kept in dropped {
        let db = of_container(kept, &mut out);
        of_database(db, &mut out);
    }
    out
}

/// A dropped database or schema as `UNDROP` restores it: what it had, with
/// the catalog objects and grants that went with it.
#[derive(Debug)]
struct KeptContainer<T> {
    name: String,
    entry: T,
    objects: Vec<ObjectEntry>,
    grants: Vec<Grant>,
    /// When it was dropped, if the one who did it has a clock.
    at: Option<Timestamp>,
}

impl<T> KeptContainer<T> {
    /// Whether it is called `name` and can still be restored, with its `days`.
    fn restores(&self, name: &str, days: u64) -> bool {
        self.name == name && !self.at.is_some_and(|at| retention::is_over(at, days))
    }
}

impl DatabaseEntry {
    /// The place of the table in `schema` that `UNDROP` restores.
    fn last_dropped(&self, schema: &SchemaEntry, name: &str) -> Option<usize> {
        schema.dropped.iter().rposition(|d| {
            let days = || retention::of_table_in(Some(&self.info), schema.info.as_ref(), &d.table);
            d.table.name == name && !retention::is_over(d.at, days())
        })
    }
}

#[derive(Debug)]
struct DatabaseEntry {
    info: Database,
    schemas: BTreeMap<String, SchemaEntry>,
    /// In the order they were dropped.
    dropped_schemas: Vec<KeptContainer<SchemaEntry>>,
}

/// A generic object and, once dropped, when.
#[derive(Debug, Clone)]
struct ObjectEntry {
    object: CatalogObject,
    dropped_on: Option<Timestamp>,
    /// The offset of an append-only stream.
    offset: Option<Offset>,
    /// The grants on it when it was dropped, for `UNDROP`.
    grants: Vec<Grant>,
}

impl ObjectEntry {
    fn id(&self) -> StreamId {
        StreamId {
            key: self.object.key.clone(),
            made: self.object.created_on,
        }
    }
}

/// Where a stream is in the log (ADR 0020).
#[derive(Debug, Clone, Copy)]
struct Offset {
    /// Tells it from that of another stream, also of one that has replaced it.
    stream: u64,
    source: u64,
    position: u64,
    moved_on: Timestamp,
}

/// The log of the rows that were added to tables with streams.
#[derive(Debug, Default)]
struct Log {
    /// In the order of their positions.
    entries: Vec<LogEntry>,
    /// The last position and the last source that were given.
    position: u64,
    source: u64,
    /// How many offsets were given.
    streams: u64,
    /// The offsets that open transactions have moved.
    moves: Vec<Move>,
}

/// An offset that an open transaction has moved.
#[derive(Debug)]
struct Move {
    mark: u32,
    stream: StreamId,
    old: Offset,
    new: u64,
}

#[derive(Debug)]
struct LogEntry {
    position: u64,
    source: u64,
    part: PartitionMeta,
    /// The mark of the open transaction that wrote it.
    open: Option<u32>,
}

impl Log {
    fn enter(&mut self, source: u64, part: PartitionMeta, open: Option<u32>) {
        self.position += 1;
        self.entries.push(LogEntry {
            position: self.position,
            source,
            part,
            open,
        });
    }

    /// The number of a table, given to it if it has none.
    fn source(&mut self, schema: &mut SchemaEntry, table: &str) -> u64 {
        *schema.sources.entry(table.to_string()).or_insert_with(|| {
            self.source += 1;
            self.source
        })
    }

    /// How an open transaction has moved the offset of a stream: the one with
    /// this mark, or else another one.
    fn moved(&self, mark: Option<u32>, offset: Offset) -> Option<&Move> {
        let of = |m: &&Move| m.old.stream == offset.stream;
        let mut moves = self.moves.iter().filter(of);
        let first = moves.clone().next();
        moves.find(|m| Some(m.mark) == mark).or(first)
    }

    /// Enters those of `parts` that `added` names. In a transaction each
    /// table is logged: a stream on it can be made before that commits.
    fn add(
        &mut self,
        schema: &mut SchemaEntry,
        table: &str,
        parts: &[PartitionMeta],
        added: &Added,
    ) {
        if added.paths().is_empty()
            || (added.transaction().is_none() && !schema.sources.contains_key(table))
        {
            return;
        }
        let source = self.source(schema, table);
        for part in added.among(parts) {
            self.enter(source, part.clone(), added.transaction());
        }
    }

    /// Deletes the entries that no stream needs any more, and forgets the
    /// tables that nothing is left of.
    fn purge(
        &mut self,
        dbs: &mut Databases,
        dropped: &mut DroppedDatabases,
        objects: &[ObjectEntry],
    ) {
        let mut first: BTreeMap<u64, u64> = BTreeMap::new();
        for offset in offsets(dbs, dropped, objects) {
            let least = first.entry(offset.source).or_insert(offset.position);
            *least = offset.position.min(*least);
        }
        // What a transaction still reads, and would put back.
        for Move { old, .. } in &self.moves {
            let least = first.entry(old.source).or_insert(old.position);
            *least = old.position.min(*least);
        }
        self.entries.retain(|e| {
            e.open.is_some()
                || first
                    .get(&e.source)
                    .is_some_and(|least| e.position > *least)
        });
        let used = |source: &u64| {
            first.contains_key(source) || self.entries.iter().any(|e| e.source == *source)
        };
        for (_, schema) in all_schemas(dbs, dropped) {
            schema.sources.retain(|_, source| used(source));
            for table in &mut schema.dropped {
                table.source = table.source.filter(|source| used(source));
            }
        }
    }
}

/// The offset of every stream, also of those that went with their schema or
/// database and can come back.
fn offsets(dbs: &Databases, dropped: &DroppedDatabases, objects: &[ObjectEntry]) -> Vec<Offset> {
    let schemas = dbs
        .values()
        .chain(dropped.iter().map(|kept| &kept.entry))
        .flat_map(|db| &db.dropped_schemas)
        .flat_map(|kept| &kept.objects);
    objects
        .iter()
        .chain(dropped.iter().flat_map(|kept| &kept.objects))
        .chain(schemas)
        .filter_map(|e| e.offset)
        .collect()
}

/// A [`MetadataStore`] that keeps everything in memory.
///
/// Lock order: `dbs` before `dropped_databases` before `objects` before
/// `grants` before `log` before `joint` before `moment`. Nothing is
/// taken while `open` is held.
#[derive(Debug, Default)]
pub struct MemoryStore {
    /// The databases that `UNDROP` can restore.
    dropped_databases: Mutex<DroppedDatabases>,
    dbs: Mutex<BTreeMap<String, DatabaseEntry>>,
    objects: Mutex<Vec<ObjectEntry>>,
    grants: Mutex<Vec<Grant>>,
    log: Mutex<Log>,
    /// When the last change became a version.
    moment: Mutex<Moment>,
    /// The open transactions that have a change in a history, each with the last version
    /// before its first one: its end doesn't look at what is older. No change of one
    /// comes between two that share a version, as whoever calls the store for a statement
    /// lets nobody else write tables in between.
    open: Mutex<BTreeMap<u32, u64>>,
    joint: Mutex<Joint>,
}

/// What is going on inside of [`MetadataStore::atomically`].
#[derive(Debug, Default)]
struct Joint {
    /// How many are running.
    depth: usize,
    /// The statement that made the last version in one, and that.
    made: Option<(Option<String>, u64)>,
}

/// One that is running, until this is dropped.
struct Joined<'a>(&'a Mutex<Joint>);

impl Drop for Joined<'_> {
    fn drop(&mut self) {
        let mut joint = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        joint.depth -= 1;
        if joint.depth == 0 {
            joint.made = None;
        }
    }
}

/// The log's entry for a change, without when it was committed.
fn entry(author: Author) -> TableChange {
    TableChange {
        made_on: author.clock.now(),
        committed: None,
        transaction: author.transaction,
        statement: author.statement,
        nameable: author.nameable,
        added: Vec::new(),
        removed: Vec::new(),
        before: None,
        event: None,
    }
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> SfResult<std::sync::MutexGuard<'_, BTreeMap<String, DatabaseEntry>>> {
        self.dbs
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    /// The role, database role or user `key`, which this store doesn't have, is gone or has
    /// the name `new` now: grants to it go or follow.
    ///
    /// # Errors
    /// Only on internal failures.
    pub fn follow_grantee(&self, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        grantee_changed(
            kept_grants(&mut dbs, &mut dropped, &mut []).into_iter(),
            key,
            new,
        );
        let mut grants = self.lock_grants()?;
        match new {
            Some(new) => grant::renamed(&mut grants, key, new),
            None => grant::dropped(&mut grants, key),
        }
        Ok(())
    }

    fn lock_objects(&self) -> SfResult<std::sync::MutexGuard<'_, Vec<ObjectEntry>>> {
        self.objects
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    fn lock_grants(&self) -> SfResult<std::sync::MutexGuard<'_, Vec<Grant>>> {
        self.grants
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    fn lock_log(&self) -> SfResult<std::sync::MutexGuard<'_, Log>> {
        self.log
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    fn lock_moment(&self) -> SfResult<std::sync::MutexGuard<'_, Moment>> {
        self.moment
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    /// Gives the next moment.
    fn tick(&self, at: Timestamp) -> SfResult<Moment> {
        let mut moment = self.lock_moment()?;
        *moment = moment.next(at);
        Ok(*moment)
    }

    /// The version of a change that is none of an open transaction. Inside
    /// [`MetadataStore::atomically`] those of one statement have one together.
    fn version_of(&self, change: &TableChange) -> SfResult<Moment> {
        let poisoned = |_| SfError::internal("metadata store poisoned");
        let mut joint = self.joint.lock().map_err(poisoned)?;
        let last = self.last_moment()?;
        if joint.depth == 0 || change.statement.is_none() {
            return self.tick(change.made_on);
        }
        let made = (change.statement.clone(), last.version);
        if joint.made.as_ref() == Some(&made) {
            return Ok(last);
        }
        let moment = self.tick(change.made_on)?;
        joint.made = Some((made.0, moment.version));
        Ok(moment)
    }

    /// An empty history that is known from now on.
    fn begun(&self, at: Timestamp) -> SfResult<TableHistory> {
        Ok(TableHistory {
            since: self.tick(at)?,
            changes: Vec::new(),
        })
    }

    /// Enters `change` in `history`, with a version unless it is in an open
    /// transaction. DDL doesn't wait for the commit of that.
    fn enter(&self, history: &mut TableHistory, mut change: TableChange) -> SfResult<()> {
        if change.before.is_some() || change.event.is_some() {
            change.transaction = None;
        }
        match change.transaction {
            None => change.committed = Some(self.version_of(&change)?),
            Some(mark) => {
                let last = self.last_moment()?.version;
                self.open()?.entry(mark).or_insert(last);
            }
        }
        history.changes.push(change);
        Ok(())
    }

    /// Logs what made `after` out of `before` in a table's list of partitions.
    fn log_rows(
        &self,
        history: &mut Option<TableHistory>,
        before: &[PartitionMeta],
        after: &[PartitionMeta],
    ) -> SfResult<()> {
        let (added, removed) = difference(before, after);
        if added.is_empty() && removed.is_empty() {
            return Ok(());
        }
        self.log(history, |change| {
            change.added = added;
            change.removed = removed;
        })
    }

    /// Logs a change of a table, which `tell` fills in. A change without an author
    /// ends the history, and one with an author begins it where there is none: known
    /// from before the change, which is undone then.
    fn log(
        &self,
        history: &mut Option<TableHistory>,
        tell: impl FnOnce(&mut TableChange),
    ) -> SfResult<()> {
        let Some(author) = Author::current() else {
            *history = None;
            return Ok(());
        };
        let mut change = entry(author);
        tell(&mut change);
        let history = match history {
            Some(history) => history,
            None => history.insert(self.begun(change.made_on)?),
        };
        self.enter(history, change)
    }

    /// Appends `parts` to the partitions of a table, in the log too.
    fn append(
        &self,
        schema: &mut SchemaEntry,
        name: &str,
        parts: Vec<PartitionMeta>,
    ) -> SfResult<()> {
        // Not the difference of two lists, of which each of many rows would make one.
        if !parts.is_empty() {
            let added = parts.iter().map(|p| p.path.clone()).collect();
            let history = schema.histories.entry(name.to_string()).or_default();
            self.log(history, |change| change.added = added)?;
        }
        let current = schema.partitions.entry(name.to_string()).or_default();
        current.extend(parts);
        Ok(())
    }

    /// Puts `parts` in the place of the partitions of a table, in the log too.
    fn swap(
        &self,
        schema: &mut SchemaEntry,
        name: &str,
        parts: Vec<PartitionMeta>,
    ) -> SfResult<()> {
        let before = schema.partitions.remove(name).unwrap_or_default();
        let history = schema.histories.entry(name.to_string()).or_default();
        self.log_rows(history, &before, &parts)?;
        schema.partitions.insert(name.to_string(), parts);
        Ok(())
    }

    /// Logs what happened to a table as a whole.
    fn log_event(&self, history: &mut Option<TableHistory>, event: TableEvent) -> SfResult<()> {
        self.log(history, |change| change.event = Some(event))
    }

    fn open(&self) -> SfResult<std::sync::MutexGuard<'_, BTreeMap<u32, u64>>> {
        self.open
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    fn lock_dropped(&self) -> SfResult<std::sync::MutexGuard<'_, DroppedDatabases>> {
        self.dropped_databases
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
    }

    /// Takes `entry`, a database or one schema of it, out of sight with every
    /// object (live or dropped) inside it, and the grants on it and on what
    /// was in it.
    fn keep<T>(
        &self,
        database: &str,
        schema: Option<&str>,
        entry: T,
    ) -> SfResult<KeptContainer<T>> {
        let mut objects = self.lock_objects()?;
        let (inside, rest) = std::mem::take(&mut *objects).into_iter().partition(|e| {
            let k = &e.object.key;
            k.database.as_deref() == Some(database)
                && schema.is_none_or(|s| k.schema.as_deref() == Some(s))
        });
        *objects = rest;
        let grants = grant::set_aside_container(&mut *self.lock_grants()?, database, schema);
        Ok(KeptContainer {
            name: schema.unwrap_or(database).to_string(),
            entry,
            objects: inside,
            grants,
            at: Author::current().map(|author| author.clock.now()),
        })
    }

    /// Puts back what went with a container.
    fn put_back<T>(&self, kept: KeptContainer<T>) -> SfResult<T> {
        self.lock_objects()?.extend(kept.objects);
        grant::add_all(&mut *self.lock_grants()?, kept.grants);
        Ok(kept.entry)
    }
}

/// Checks that an object's database and schema exist.
fn check_parent(dbs: &BTreeMap<String, DatabaseEntry>, key: &ObjectKey) -> SfResult<()> {
    let Some(db) = key.database.as_deref() else {
        return Ok(());
    };
    let entry = dbs.get(db).ok_or_else(|| does_not_exist("Database", db))?;
    if let Some(schema) = key.schema.as_deref()
        && entry.schemas.get(schema).is_none_or(|s| s.info.is_none())
    {
        return Err(does_not_exist("Schema", &format!("{db}.{schema}")));
    }
    Ok(())
}

/// The owner of an object of any kind, to read or change.
fn owner_of<'a>(
    dbs: &'a mut BTreeMap<String, DatabaseEntry>,
    objects: &'a mut [ObjectEntry],
    key: &ObjectKey,
) -> Option<&'a mut String> {
    let database = key.database.as_deref().unwrap_or_default();
    match key.kind.as_str() {
        grant::DATABASE => dbs.get_mut(&key.name).map(|d| &mut d.info.owner),
        grant::SCHEMA => dbs
            .get_mut(database)
            .and_then(|d| d.schemas.get_mut(&key.name))
            .and_then(|s| s.info.as_mut())
            .map(|s| &mut s.owner),
        grant::TABLE => dbs
            .get_mut(database)
            .and_then(|d| d.schemas.get_mut(key.schema.as_deref()?))
            .and_then(|s| s.tables.get_mut(&key.name))
            .map(|t| &mut t.owner),
        _ => live(objects, key).map(|e| &mut e.object.owner),
    }
}

/// Everything `from` owns goes to `to`, dropped objects included.
fn reassign_all(
    dbs: &mut Databases,
    dropped: &mut DroppedDatabases,
    objects: &mut [ObjectEntry],
    from: &str,
    to: &str,
) {
    let give = |owner: &mut String| {
        if owner == from {
            *owner = to.to_string();
        }
    };
    for d in dbs
        .values_mut()
        .chain(dropped.iter_mut().map(|k| &mut k.entry))
    {
        give(&mut d.info.owner);
        d.dropped_schemas
            .iter_mut()
            .flat_map(|k| &mut k.objects)
            .for_each(|e| give(&mut e.object.owner));
    }
    for (_, s) in all_schemas(dbs, dropped) {
        if let Some(info) = &mut s.info {
            give(&mut info.owner);
        }
        s.tables.values_mut().for_each(|t| give(&mut t.owner));
        s.dropped.iter_mut().for_each(|d| give(&mut d.table.owner));
    }
    for e in objects
        .iter_mut()
        .chain(dropped.iter_mut().flat_map(|k| &mut k.objects))
    {
        give(&mut e.object.owner);
    }
}

/// The role or user `key` is gone, or has the name `new` now: it can hold grants on
/// dropped objects.
fn grantee_changed<'a>(
    kept: impl Iterator<Item = &'a mut Vec<Grant>>,
    key: &ObjectKey,
    new: Option<&ObjectKey>,
) {
    if !grant::is_grantee_kind(&key.kind) {
        return;
    }
    for grants in kept {
        match new {
            Some(new) => grant::renamed(grants, key, new),
            None => grant::dropped(grants, key),
        }
    }
}

/// The definitions in the log of the tables of a schema, also of the dropped ones.
fn logged(schema: &mut SchemaEntry) -> impl Iterator<Item = &mut Definition> {
    let dropped = schema.dropped.iter_mut().filter_map(|d| d.history.as_mut());
    let live = schema.histories.values_mut().filter_map(Option::as_mut);
    let histories = live.chain(dropped);
    let changes = histories.flat_map(|history| &mut history.changes);
    changes.filter_map(|change| change.before.as_mut())
}

/// Forgets what is older than the retention period in the log of a table that was
/// written.
fn clean(dbs: &mut Databases, (database, schema, name): (&str, &str, &str)) {
    let Some(author) = Author::current() else {
        return;
    };
    let Some(database) = dbs.get_mut(database) else {
        return;
    };
    let above = database.info.retention_days;
    let Some(schema) = database.schemas.get_mut(schema) else {
        return;
    };
    let above = schema
        .info
        .as_ref()
        .and_then(|s| s.retention_days)
        .or(above);
    let own = (schema.tables.get(name)).and_then(|table| table.settings.retention_days);
    if let Some(Some(history)) = schema.histories.get_mut(name) {
        history.clean(Cleaning::at(author.clock.now(), own.or(above)));
    }
}

/// The name of the table that is the source `id`.
fn source_table(dbs: &Databases, id: u64) -> Option<[String; 3]> {
    let schemas = dbs.iter().flat_map(|(database, db)| {
        let schemas = db.schemas.iter();
        schemas.map(move |(schema, entry)| (database, schema, entry))
    });
    schemas
        .flat_map(|(d, s, entry)| entry.sources.iter().map(move |(t, id)| (d, s, t, id)))
        .find(|(.., found)| **found == id)
        .map(|(d, s, t, _)| [d, s, t].map(Clone::clone))
}

fn live<'a>(objects: &'a mut [ObjectEntry], key: &ObjectKey) -> Option<&'a mut ObjectEntry> {
    objects
        .iter_mut()
        .find(|e| e.dropped_on.is_none() && &e.object.key == key)
}

/// Every object that is there or can come back with its schema or database.
fn all_objects<'a>(
    dbs: &'a mut Databases,
    dropped: &'a mut DroppedDatabases,
    objects: &'a mut [ObjectEntry],
) -> Vec<&'a mut ObjectEntry> {
    let mut all: Vec<_> = objects.iter_mut().collect();
    let mut kept: Vec<&mut DatabaseEntry> = dbs.values_mut().collect();
    for database in dropped {
        all.extend(&mut database.objects);
        kept.push(&mut database.entry);
    }
    for database in kept {
        let schemas = database.dropped_schemas.iter_mut();
        all.extend(schemas.flat_map(|schema| &mut schema.objects));
    }
    all.retain(|e| e.dropped_on.is_none());
    all
}

/// The entry of a stream that is still there, under the name it has now.
fn stream_now<'a>(
    mut objects: Vec<&'a mut ObjectEntry>,
    stream: &StreamId,
) -> Option<&'a mut ObjectEntry> {
    objects.retain(|e| e.object.key.kind == stream.key.kind && e.object.created_on == stream.made);
    // Of two that were made at once it can't be told which one was renamed.
    let named = objects.iter().position(|e| e.object.key == stream.key);
    let at = named.or((objects.len() == 1).then_some(0))?;
    Some(objects.swap_remove(at))
}

fn decide(exists: bool, mode: CreateMode, name: &str) -> SfResult<Option<Created>> {
    match (exists, mode) {
        (false, _) => Ok(None),
        (true, CreateMode::Fail) => Err(already_exists(name)),
        (true, CreateMode::IfNotExists) => Ok(Some(Created::AlreadyExisted)),
        (true, CreateMode::Replace) => Ok(Some(Created::Replaced)),
    }
}

impl MetadataStore for MemoryStore {
    fn atomically(&self, work: &mut dyn FnMut() -> SfResult<()>) -> SfResult<()> {
        let poisoned = |_| SfError::internal("metadata store poisoned");
        self.joint.lock().map_err(poisoned)?.depth += 1;
        let _joined = Joined(&self.joint);
        work()
    }

    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created> {
        let mut dbs = self.lock()?;
        let outcome = decide(dbs.contains_key(&db.name), mode, &db.name)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        if let Some(old) = dbs.remove(&db.name) {
            let kept = self.keep(&db.name, None, old)?;
            self.lock_dropped()?.push(kept);
        }
        // What was granted on the name before there was anything goes.
        grant::dropped_container(&mut *self.lock_grants()?, &db.name, None);
        dbs.insert(
            db.name.clone(),
            DatabaseEntry {
                info: db,
                schemas: BTreeMap::new(),
                dropped_schemas: Vec::new(),
            },
        );
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_database(&self, name: &str) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let Some(old) = dbs.remove(name) else {
            return Ok(false);
        };
        let kept = self.keep(name, None, old)?;
        self.lock_dropped()?.push(kept);
        Ok(true)
    }

    fn undrop_database(&self, name: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        if dbs.contains_key(name) {
            return Err(already_exists(name));
        }
        let mut dropped = self.lock_dropped()?;
        let at = dropped
            .iter()
            .rposition(|k| k.restores(name, retention::of_database(&k.entry.info)))
            .ok_or_else(|| not_to_restore("Database", name))?;
        grant::dropped_container(&mut *self.lock_grants()?, name, None);
        let entry = self.put_back(dropped.remove(at))?;
        dbs.insert(name.to_string(), entry);
        Ok(())
    }

    fn undrop_schema(&self, database: &str, name: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let db = dbs
            .get_mut(database)
            .ok_or_else(|| does_not_exist("Database", database))?;
        if db.schemas.get(name).is_some_and(|s| s.info.is_some()) {
            return Err(already_exists(name));
        }
        let days = |schema: &SchemaEntry| {
            let info = schema.info.as_ref();
            info.map_or(0, |info| retention::of_schema(Some(&db.info), info))
        };
        let at = db
            .dropped_schemas
            .iter()
            .rposition(|k| k.restores(name, days(&k.entry)))
            .ok_or_else(|| not_to_restore("Schema", name))?;
        grant::dropped_container(&mut *self.lock_grants()?, database, Some(name));
        let entry = self.put_back(db.dropped_schemas.remove(at))?;
        db.schemas.insert(name.to_string(), entry);
        Ok(())
    }

    fn database(&self, name: &str) -> SfResult<Option<Database>> {
        Ok(self.lock()?.get(name).map(|e| e.info.clone()))
    }

    fn databases(&self) -> SfResult<Vec<Database>> {
        Ok(self.lock()?.values().map(|e| e.info.clone()).collect())
    }

    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created> {
        let mut dbs = self.lock()?;
        let db = dbs
            .get_mut(&schema.database)
            .ok_or_else(|| does_not_exist("Database", &schema.database))?;
        let qualified = format!("{}.{}", schema.database, schema.name);
        let exists = db
            .schemas
            .get(&schema.name)
            .is_some_and(|s| s.info.is_some());
        let outcome = decide(exists, mode, &qualified)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        if let Some(old) = db.schemas.remove(&schema.name) {
            let kept = self.keep(&schema.database, Some(&schema.name), old)?;
            db.dropped_schemas.push(kept);
        }
        grant::dropped_container(
            &mut *self.lock_grants()?,
            &schema.database,
            Some(&schema.name),
        );
        grant::created(
            &mut *self.lock_grants()?,
            &grant::schema_key(&schema.database, &schema.name),
            schema.created_on,
        );
        db.schemas.insert(
            schema.name.clone(),
            SchemaEntry {
                info: Some(schema),
                ..SchemaEntry::default()
            },
        );
        Ok(outcome.unwrap_or(Created::New))
    }

    fn set_comment(&self, database: &str, schema: Option<&str>, comment: &str) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let Some(db) = dbs.get_mut(database) else {
            return Ok(false);
        };
        let own = match schema {
            Some(schema) => {
                let info = db.schemas.get_mut(schema).and_then(|s| s.info.as_mut());
                let Some(info) = info else { return Ok(false) };
                &mut info.comment
            }
            None => &mut db.info.comment,
        };
        *own = Some(comment.to_string());
        Ok(true)
    }

    fn set_retention(
        &self,
        database: &str,
        schema: Option<&str>,
        days: Option<u64>,
    ) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let Some(db) = dbs.get_mut(database) else {
            return Ok(false);
        };
        let own = match schema {
            Some(schema) => {
                let info = db.schemas.get_mut(schema).and_then(|s| s.info.as_mut());
                let Some(info) = info else { return Ok(false) };
                &mut info.retention_days
            }
            None => &mut db.info.retention_days,
        };
        *own = days;
        Ok(true)
    }

    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let Some(db) = dbs.get_mut(database) else {
            return Ok(false);
        };
        let Some(old) = db.schemas.remove(name) else {
            return Ok(false);
        };
        let kept = self.keep(database, Some(name), old)?;
        db.dropped_schemas.push(kept);
        Ok(true)
    }

    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>> {
        Ok(self
            .lock()?
            .get(database)
            .and_then(|db| db.schemas.get(name))
            .and_then(|s| s.info.clone()))
    }

    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>> {
        let dbs = self.lock()?;
        Ok(dbs
            .iter()
            .filter(|(name, _)| database.is_none_or(|d| d == name.as_str()))
            .flat_map(|(_, db)| db.schemas.values().filter_map(|s| s.info.clone()))
            .collect())
    }

    fn create_table(&self, mut table: Table, mode: CreateMode) -> SfResult<Created> {
        table.assign_column_ids();
        let mut dbs = self.lock()?;
        let qualified = format!("{}.{}", table.database, table.schema);
        let of_database = dbs
            .get(&table.database)
            .and_then(|db| db.info.retention_days);
        let schema = dbs
            .get_mut(&table.database)
            .and_then(|db| db.schemas.get_mut(&table.schema))
            .ok_or_else(|| does_not_exist("Schema", &qualified))?;
        let outcome = decide(schema.tables.contains_key(&table.name), mode, &table.name)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        // A replaced table starts empty, and without the grants on the old one.
        let key = grant::table_key(&table.database, &table.schema, &table.name);
        let mut grants = self.lock_grants()?;
        if outcome == Some(Created::Replaced) {
            let kept = grant::set_aside(&mut grants, &key);
            let log = |history: &mut _| self.log_event(history, TableEvent::Dropped);
            schema.set_aside(&table.name, kept, table.created_on, of_database, log)?;
        }
        if let Some(owner) = grant::future_owner(&grants, &key) {
            table.owner = owner;
        }
        grant::created(&mut grants, &key, table.created_on);
        drop(grants);
        schema.partitions.remove(&table.name);
        schema.loads.remove(&table.name);
        let history = Author::current().map(|author| self.begun(author.clock.now()));
        let history = history.transpose()?;
        schema.histories.insert(table.name.clone(), history);
        schema.tables.insert(table.name.clone(), table);
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_table(
        &self,
        database: &str,
        schema: &str,
        name: &str,
        at: Timestamp,
    ) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let kept = grant::set_aside(
            &mut *self.lock_grants()?,
            &grant::table_key(database, schema, name),
        );
        let Some(db) = dbs.get_mut(database) else {
            return Ok(false);
        };
        let of_database = db.info.retention_days;
        let log = |history: &mut _| self.log_event(history, TableEvent::Dropped);
        let schema = db.schemas.get_mut(schema);
        schema.map_or(Ok(false), |s| s.set_aside(name, kept, at, of_database, log))
    }

    fn dropped_on(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Timestamp>> {
        let dbs = self.lock()?;
        let found = dbs
            .get(database)
            .and_then(|db| Some((db, db.schemas.get(schema)?)));
        Ok(found.and_then(|(db, schema)| {
            let at = db.last_dropped(schema, name)?;
            Some(schema.dropped[at].at)
        }))
    }

    fn amend_dropped(
        &self,
        (database, schema, name): (&str, &str, &str),
        created_on: Timestamp,
        amend: &mut dyn FnMut(&mut DroppedVersion),
    ) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        // The kept versions of single tables first, then the tables that are
        // out of sight with their schema or database.
        let mut tables = Vec::new();
        let mut gone = Vec::new();
        for (out_of_sight, entry) in all_schemas(&mut dbs, &mut dropped) {
            for d in &mut entry.dropped {
                let history = Some(&mut d.history);
                tables.push((&mut d.table, &mut d.partitions, &mut d.loads, history));
            }
            if out_of_sight {
                let SchemaEntry {
                    tables: live,
                    partitions,
                    loads,
                    histories,
                    ..
                } = entry;
                // Each table has its entry in both maps, or gets one now.
                for name in live.keys() {
                    partitions.entry(name.clone()).or_default();
                    loads.entry(name.clone()).or_default();
                }
                let mut partitions: BTreeMap<_, _> = partitions.iter_mut().collect();
                let mut loads: BTreeMap<_, _> = loads.iter_mut().collect();
                let mut histories: BTreeMap<_, _> = histories.iter_mut().collect();
                for (name, table) in live {
                    if let (Some(p), Some(l)) = (partitions.remove(name), loads.remove(name)) {
                        gone.push((table, p, l, histories.remove(name)));
                    }
                }
            }
        }
        // The ones that are searched last come first.
        gone.append(&mut tables);
        let mut tables = gone;
        let named = |t: &Table| t.database == database && t.schema == schema && t.name == name;
        tables.retain(|(t, ..)| t.created_on == created_on);
        let at = tables
            .iter()
            .rposition(|(t, ..)| named(t))
            .or(tables.len().checked_sub(1));
        let Some((table, partitions, loads, history)) = at.map(|at| tables.swap_remove(at)) else {
            return Ok(false);
        };
        let mut version = DroppedVersion {
            table: table.clone(),
            partitions: std::mem::take(partitions),
            loads: std::mem::take(loads),
        };
        let before = version.partitions.clone();
        amend(&mut version);
        // One that isn't known doesn't begin while the table is gone.
        if let Some(history) = history.filter(|history| history.is_some()) {
            self.log_rows(history, &before, &version.partitions)?;
        }
        *table = version.table;
        *partitions = version.partitions;
        *loads = version.loads;
        Ok(true)
    }

    fn undrop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let no_schema = || does_not_exist("Schema", &format!("{database}.{schema}"));
        let db = dbs.get_mut(database).ok_or_else(no_schema)?;
        let entry = db.schemas.get(schema).ok_or_else(no_schema)?;
        if entry.tables.contains_key(name) {
            return Err(already_exists(name));
        }
        let at = db
            .last_dropped(entry, name)
            .ok_or_else(|| not_to_restore("Table", name))?;
        let entry = db.schemas.get_mut(schema).ok_or_else(no_schema)?;
        let dropped = entry.dropped.remove(at);
        grant::restored(
            &mut *self.lock_grants()?,
            &grant::table_key(database, schema, name),
            dropped.grants,
        );
        entry
            .partitions
            .insert(name.to_string(), dropped.partitions);
        entry.loads.insert(name.to_string(), dropped.loads);
        if let Some(source) = dropped.source {
            entry.sources.insert(name.to_string(), source);
        }
        let mut history = dropped.history;
        self.log_event(&mut history, TableEvent::Restored)?;
        entry.histories.insert(name.to_string(), history);
        entry.tables.insert(name.to_string(), dropped.table);
        Ok(())
    }

    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        Ok(self
            .lock()?
            .get(database)
            .and_then(|db| db.schemas.get(schema))
            .and_then(|s| s.tables.get(name))
            .cloned())
    }

    /// The types of what is made in memory are known.
    fn listed_table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        self.table(database, schema, name)
    }

    fn tables(&self, database: Option<&str>, schema: Option<&str>) -> SfResult<Vec<Table>> {
        let dbs = self.lock()?;
        Ok(dbs
            .iter()
            .filter(|(name, _)| database.is_none_or(|d| d == name.as_str()))
            .flat_map(|(_, db)| {
                db.schemas
                    .iter()
                    .filter(|(name, _)| schema.is_none_or(|s| s == name.as_str()))
                    .flat_map(|(_, s)| s.tables.values().cloned())
            })
            .collect())
    }

    fn table_versions(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<TableVersion>> {
        let dbs = self.lock()?;
        let schemas = dbs
            .iter()
            .filter(|(name, _)| database.is_none_or(|d| d == name.as_str()))
            .flat_map(|(_, db)| &db.schemas)
            .filter(|(name, _)| schema.is_none_or(|s| s == name.as_str()));
        let mut versions = Vec::new();
        for (_, s) in schemas {
            versions.extend(s.dropped.iter().map(|d| TableVersion {
                table: d.table.clone(),
                dropped_on: Some(d.at),
                partitions: d.partitions.clone(),
            }));
            versions.extend(s.tables.values().map(|t| TableVersion {
                table: t.clone(),
                dropped_on: None,
                partitions: s.partitions.get(&t.name).cloned().unwrap_or_default(),
            }));
        }
        // Stable: the dropped ones are in the order in which they went.
        versions.sort_by(|a, b| {
            let name = |v: &TableVersion| {
                [&v.table.database, &v.table.schema, &v.table.name].map(Clone::clone)
            };
            name(a).cmp(&name(b))
        });
        Ok(versions)
    }

    fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let replace = |columns: &mut Vec<ColumnDef>| {
            for column in columns {
                if column.default.as_deref() == Some(old) {
                    column.default = Some(new.to_string());
                }
            }
        };
        for (_, entry) in all_schemas(&mut dbs, &mut dropped) {
            let dropped = entry.dropped.iter_mut();
            let tables = entry.tables.values_mut();
            let tables = tables.chain(dropped.map(|d| &mut d.table));
            tables.for_each(|table| replace(&mut table.columns));
            logged(entry).for_each(|definition| replace(&mut definition.columns));
        }
        Ok(())
    }

    fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        for (_, entry) in all_schemas(&mut dbs, &mut dropped) {
            for table in entry.tables.values_mut() {
                follow(&mut table.constraints, renamed);
            }
            logged(entry).for_each(|definition| {
                follow(&mut definition.constraints, renamed);
            });
        }
        Ok(())
    }

    fn touch_table(&self, table: (&str, &str, &str), at: Timestamp) -> SfResult<()> {
        let (db, sc, name) = table;
        if let Some(changed) = self
            .lock()?
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .and_then(|s| s.tables.get_mut(name))
            .and_then(|t| t.changed.as_mut())
        {
            changed.altered_on = changed.altered_on.max(at);
        }
        Ok(())
    }

    fn update_table(&self, old: (&str, &str, &str), mut table: Table) -> SfResult<()> {
        table.assign_column_ids();
        let mut dbs = self.lock()?;
        let (db, sc, name) = old;
        let exists = dbs
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .is_some_and(|s| s.tables.contains_key(name));
        if !exists {
            return Err(does_not_exist("Table", name));
        }
        let renamed = (
            table.database.as_str(),
            table.schema.as_str(),
            table.name.as_str(),
        ) != old;
        if renamed {
            let target = dbs
                .get(&table.database)
                .and_then(|d| d.schemas.get(&table.schema))
                .ok_or_else(|| {
                    does_not_exist("Schema", &format!("{}.{}", table.database, table.schema))
                })?;
            if target.tables.contains_key(&table.name) {
                return Err(already_exists(&table.name));
            }
        }
        if renamed {
            grant::renamed(
                &mut *self.lock_grants()?,
                &grant::table_key(db, sc, name),
                &grant::table_key(&table.database, &table.schema, &table.name),
            );
        }
        let mut parts = Vec::new();
        let mut loads = Vec::new();
        let mut source = None;
        let mut history = None;
        let mut before = None;
        if let Some(s) = dbs.get_mut(db).and_then(|d| d.schemas.get_mut(sc)) {
            let old = s.tables.remove(name);
            before = old.as_ref().map(Definition::of);
            let old = old.and_then(|old| old.changed);
            history = s.histories.remove(name).flatten();
            if let (Some(old), Some(new)) = (old, table.changed.as_mut()) {
                new.altered_on = new.altered_on.max(old.altered_on);
            }
            parts = s.partitions.remove(name).unwrap_or_default();
            loads = s.loads.remove(name).unwrap_or_default();
            source = s.sources.remove(name);
        }
        if let Some(s) = dbs
            .get_mut(&table.database)
            .and_then(|d| d.schemas.get_mut(&table.schema))
        {
            // Partitions follow the table when it is renamed or moved.
            if !parts.is_empty() {
                s.partitions.insert(table.name.clone(), parts);
            }
            if !loads.is_empty() {
                s.loads.insert(table.name.clone(), loads);
            }
            if let Some(source) = source {
                s.sources.insert(table.name.clone(), source);
            }
            let before = before.filter(|before| before.differs(&table));
            let changed = before.is_some();
            if let Some(before) = before {
                self.log(&mut history, |change| change.before = Some(before))?;
            }
            s.histories.insert(table.name.clone(), history);
            let (database, schema, name) = (
                table.database.clone(),
                table.schema.clone(),
                table.name.clone(),
            );
            s.tables.insert(table.name.clone(), table);
            if changed {
                clean(&mut dbs, (&database, &schema, &name));
            }
        }
        Ok(())
    }

    fn create_object(&self, object: CatalogObject, mode: CreateMode) -> SfResult<Created> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        check_parent(&dbs, &object.key)?;
        let mut objects = self.lock_objects()?;
        let now = object.created_on;
        let existing = live(&mut objects, &object.key);
        let outcome = decide(existing.is_some(), mode, &object.key.qualified())?;
        match (outcome, existing) {
            (Some(Created::AlreadyExisted), _) => return Ok(Created::AlreadyExisted),
            (Some(Created::Replaced), Some(old)) => {
                old.dropped_on = Some(now);
                let ended = old.offset.take().is_some();
                old.grants = grant::set_aside(&mut *self.lock_grants()?, &object.key);
                grantee_changed(
                    kept_grants(&mut dbs, &mut dropped, &mut objects).into_iter(),
                    &object.key,
                    None,
                );
                if ended {
                    self.lock_log()?.purge(&mut dbs, &mut dropped, &objects);
                }
            }
            _ => {}
        }
        grant::created(&mut *self.lock_grants()?, &object.key, now);
        objects.push(ObjectEntry {
            object,
            dropped_on: None,
            offset: None,
            grants: Vec::new(),
        });
        Ok(outcome.unwrap_or(Created::New))
    }

    fn object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
        Ok(live(&mut self.lock_objects()?, key).map(|e| e.object.clone()))
    }

    fn objects(
        &self,
        kind: &str,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<CatalogObject>> {
        let mut found: Vec<CatalogObject> = self
            .lock_objects()?
            .iter()
            .filter(|e| {
                let k = &e.object.key;
                e.dropped_on.is_none()
                    && k.kind == kind
                    && database.is_none_or(|d| k.database.as_deref() == Some(d))
                    && schema.is_none_or(|s| k.schema.as_deref() == Some(s))
            })
            .map(|e| e.object.clone())
            .collect();
        found.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(found)
    }

    fn object_pasts(
        &self,
        kind: &str,
        database: &str,
        schema: &str,
    ) -> SfResult<Vec<(CatalogObject, Option<Timestamp>)>> {
        let objects = self.lock_objects()?;
        let here = objects.iter().filter(|e| {
            let k = &e.object.key;
            k.kind == kind
                && k.database.as_deref() == Some(database)
                && k.schema.as_deref() == Some(schema)
        });
        Ok(here.map(|e| (e.object.clone(), e.dropped_on)).collect())
    }

    fn drop_object(&self, key: &ObjectKey, at: Timestamp) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let mut objects = self.lock_objects()?;
        let Some(entry) = live(&mut objects, key) else {
            return Ok(false);
        };
        entry.dropped_on = Some(at);
        let ended = entry.offset.take().is_some();
        entry.grants = grant::set_aside(&mut *self.lock_grants()?, key);
        grantee_changed(
            kept_grants(&mut dbs, &mut dropped, &mut objects).into_iter(),
            key,
            None,
        );
        if ended {
            self.lock_log()?.purge(&mut dbs, &mut dropped, &objects);
        }
        Ok(true)
    }

    fn undrop_object(&self, key: &ObjectKey) -> SfResult<()> {
        let mut objects = self.lock_objects()?;
        if live(&mut objects, key).is_some() {
            return Err(already_exists(&key.qualified()));
        }
        let latest = objects
            .iter_mut()
            .filter(|e| &e.object.key == key && e.dropped_on.is_some())
            .max_by_key(|e| e.dropped_on)
            .ok_or_else(|| does_not_exist("Object", &key.qualified()))?;
        latest.dropped_on = None;
        let kept = std::mem::take(&mut latest.grants);
        grant::restored(&mut *self.lock_grants()?, key, kept);
        Ok(())
    }

    fn update_object(&self, old: &ObjectKey, object: CatalogObject) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        check_parent(&dbs, &object.key)?;
        let mut objects = self.lock_objects()?;
        if live(&mut objects, old).is_none() {
            return Err(does_not_exist("Object", &old.qualified()));
        }
        if &object.key != old && live(&mut objects, &object.key).is_some() {
            return Err(already_exists(&object.key.qualified()));
        }
        if &object.key != old {
            grant::renamed(&mut *self.lock_grants()?, old, &object.key);
            grantee_changed(
                kept_grants(&mut dbs, &mut dropped, &mut objects).into_iter(),
                old,
                Some(&object.key),
            );
        }
        if let Some(entry) = live(&mut objects, old) {
            entry.object = object;
        }
        Ok(())
    }

    fn add_partitions(
        &self,
        table: (&str, &str, &str),
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        self.lock_log()?.add(schema, name, &parts, &added);
        self.append(schema, name, parts)?;
        clean(&mut dbs, table);
        Ok(())
    }

    fn replace_partitions(
        &self,
        table: (&str, &str, &str),
        expected: Option<&[String]>,
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<bool> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        let current = schema.partitions.entry(name.to_string()).or_default();
        if expected.is_some_and(|paths| !current.iter().map(|p| &p.path).eq(paths)) {
            return Ok(false);
        }
        self.lock_log()?.add(schema, name, &parts, &added);
        self.swap(schema, name, parts)?;
        clean(&mut dbs, table);
        Ok(true)
    }

    fn write_table(
        &self,
        table: (&str, &str, &str),
        partitions: Partitions<'_>,
        history: History,
    ) -> SfResult<bool> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        match partitions {
            Partitions::Append { parts, added } => {
                self.lock_log()?.add(schema, name, &parts, &added);
                self.append(schema, name, parts)?;
            }
            Partitions::Replace {
                expected,
                parts,
                added,
            } => {
                let current = schema.partitions.entry(name.to_string()).or_default();
                if expected.is_some_and(|paths| !current.iter().map(|p| &p.path).eq(paths)) {
                    return Ok(false);
                }
                self.lock_log()?.add(schema, name, &parts, &added);
                self.swap(schema, name, parts)?;
            }
        }
        let loads = schema.loads.entry(name.to_string()).or_default();
        match history {
            History::Add(files) => loads.extend(files),
            History::Replace(files) => *loads = files,
        }
        clean(&mut dbs, table);
        Ok(true)
    }

    fn partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        let (db, sc, name) = table;
        Ok(self
            .lock()?
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .and_then(|s| s.partitions.get(name))
            .cloned()
            .unwrap_or_default())
    }

    fn start_stream(
        &self,
        stream: &ObjectKey,
        table: (&str, &str, &str),
        at: Timestamp,
    ) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        let mut objects = self.lock_objects()?;
        let Some(entry) = live(&mut objects, stream) else {
            return Err(SfError::internal("a stream that isn't there has no offset"));
        };
        let mut log = self.lock_log()?;
        log.streams += 1;
        entry.offset = Some(Offset {
            stream: log.streams,
            source: log.source(schema, name),
            position: log.position,
            moved_on: at,
        });
        Ok(())
    }

    fn log_end(&self) -> SfResult<u64> {
        Ok(self.lock_log()?.position)
    }

    fn consume_stream(
        &self,
        read: &StreamRead,
        at: Timestamp,
        transaction: Option<u32>,
    ) -> SfResult<bool> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let mut objects = self.lock_objects()?;
        let mut log = self.lock_log()?;
        let all = all_objects(&mut dbs, &mut dropped, &mut objects);
        let Some(entry) = stream_now(all, &read.stream) else {
            return Ok(true);
        };
        let Some(old) = entry.offset else {
            return Ok(true);
        };
        // Moved once by a transaction, it is that one's until it ends.
        if let Some(moved) = log.moved(transaction, old) {
            return Ok(Some(moved.mark) == transaction);
        }
        if old.position != read.from {
            return Ok(false);
        }
        let new = read.to.max(old.position);
        entry.offset = Some(Offset {
            position: new,
            moved_on: at,
            ..old
        });
        if let Some(mark) = transaction {
            log.moves.push(Move {
                mark,
                stream: read.stream.clone(),
                old,
                new,
            });
        }
        log.purge(&mut dbs, &mut dropped, &objects);
        Ok(true)
    }

    fn settle_streams(&self, mark: u32, back: &[StreamId]) -> SfResult<Vec<StreamId>> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let mut objects = self.lock_objects()?;
        let mut log = self.lock_log()?;
        let (own, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut log.moves)
            .into_iter()
            .partition(|m| m.mark == mark);
        log.moves = rest;
        let mut left = Vec::new();
        for entry in all_objects(&mut dbs, &mut dropped, &mut objects) {
            let id = entry.id();
            // One that is gone, or replaced, has nothing to go back to.
            let Some(now) = &mut entry.offset else {
                continue;
            };
            let Some(moved) = own.iter().find(|m| m.old.stream == now.stream) else {
                continue;
            };
            if !back.contains(&moved.stream) && !back.contains(&id) {
                continue;
            }
            if now.position == moved.new {
                *now = moved.old;
            } else {
                left.push(moved.stream.clone());
            }
        }
        if !own.is_empty() {
            log.purge(&mut dbs, &mut dropped, &objects);
        }
        Ok(left)
    }

    fn stream_offset(&self, stream: &ObjectKey) -> SfResult<Option<StreamOffset>> {
        let dbs = self.lock()?;
        let mut objects = self.lock_objects()?;
        let Some(offset) = live(&mut objects, stream).and_then(|e| e.offset) else {
            return Ok(None);
        };
        let log = self.lock_log()?;
        let moved_on = log
            .moved(None, offset)
            .map_or(offset.moved_on, |m| m.old.moved_on);
        Ok(Some(StreamOffset {
            table: source_table(&dbs, offset.source),
            moved_on,
        }))
    }

    fn stream_rows(
        &self,
        stream: &ObjectKey,
        until: Option<u64>,
        transaction: Option<u32>,
    ) -> SfResult<StreamRows> {
        let dbs = self.lock()?;
        let mut objects = self.lock_objects()?;
        let Some(offset) = live(&mut objects, stream).and_then(|e| e.offset) else {
            return Ok(StreamRows::NoOffset);
        };
        let table = source_table(&dbs, offset.source);
        let Some(table) = table else {
            return Ok(StreamRows::Gone);
        };
        let log = self.lock_log()?;
        let (offset, end) = match log.moved(transaction, offset) {
            // To the one that moved it, it still ends where it did.
            Some(moved) if Some(moved.mark) == transaction => (moved.old, moved.new),
            Some(moved) => (moved.old, log.position),
            None => (offset, log.position),
        };
        let until = until.map_or(end, |until| until.min(end));
        let since = log.entries.iter().filter(|e| {
            e.source == offset.source
                && e.position > offset.position
                && e.position <= until
                && e.open.is_none()
        });
        Ok(StreamRows::Since {
            table,
            parts: since.map(|e| e.part.clone()).collect(),
            from: offset.position,
            to: until.max(offset.position),
        })
    }

    fn logged_partitions(
        &self,
        (db, sc, name): (&str, &str, &str),
    ) -> SfResult<Vec<PartitionMeta>> {
        let dbs = self.lock()?;
        let source = dbs
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .and_then(|s| s.sources.get(name));
        let log = self.lock_log()?;
        let of = log.entries.iter().filter(|e| Some(&e.source) == source);
        Ok(of.map(|e| e.part.clone()).collect())
    }

    fn settle_added(&self, mark: u32, undone: &[String]) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let objects = self.lock_objects()?;
        let mut log = self.lock_log()?;
        let (own, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut log.entries)
            .into_iter()
            .partition(|e| e.open == Some(mark));
        log.entries = rest;
        if own.is_empty() {
            return Ok(());
        }
        for e in own {
            if !undone.contains(&e.part.path) {
                log.enter(e.source, e.part, None);
            }
        }
        log.purge(&mut dbs, &mut dropped, &objects);
        Ok(())
    }

    fn begin_histories(&self, at: Timestamp) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let mut since = None;
        for (_, entry) in all_schemas(&mut dbs, &mut dropped) {
            for name in entry.tables.keys() {
                let history = entry.histories.entry(name.clone()).or_default();
                if history.is_none() {
                    let since = match since {
                        Some(since) => since,
                        None => *since.insert(self.tick(at)?),
                    };
                    *history = Some(TableHistory {
                        since,
                        changes: Vec::new(),
                    });
                }
            }
        }
        Ok(())
    }

    fn past(&self, (db, sc, name): (&str, &str, &str)) -> SfResult<Option<TablePast>> {
        let dbs = self.lock()?;
        let schema = dbs.get(db).and_then(|d| d.schemas.get(sc));
        let found = schema.and_then(|s| Some((s, s.tables.get(name)?)));
        Ok(found.map(|(schema, table)| TablePast {
            table: table.clone(),
            partitions: schema.partitions.get(name).cloned().unwrap_or_default(),
            history: schema.histories.get(name).cloned().flatten(),
        }))
    }

    fn schema_pasts(&self, db: &str, sc: &str) -> SfResult<Vec<SchemaPast>> {
        let dbs = self.lock()?;
        let mut found = Vec::new();
        let was_in = |history: &TableHistory| SchemaPast::was_in(history, db, sc);
        for (database, entry) in dbs.iter() {
            for (schema, entry) in &entry.schemas {
                let here = database == db && schema == sc;
                for (name, table) in &entry.tables {
                    let history = entry.histories.get(name).and_then(Option::as_ref);
                    if here || history.is_some_and(was_in) {
                        let partitions = entry.partitions.get(name);
                        found.push(SchemaPast {
                            past: TablePast {
                                table: table.clone(),
                                partitions: partitions.cloned().unwrap_or_default(),
                                history: history.cloned(),
                            },
                            dropped_on: None,
                        });
                    }
                }
                for kept in &entry.dropped {
                    if here || kept.history.as_ref().is_some_and(was_in) {
                        found.push(SchemaPast {
                            past: TablePast {
                                table: kept.table.clone(),
                                partitions: kept.partitions.clone(),
                                history: kept.history.clone(),
                            },
                            dropped_on: Some(kept.at),
                        });
                    }
                }
            }
        }
        Ok(found)
    }

    fn settle_changes(
        &self,
        mark: u32,
        clock: &dyn Clock,
        end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let Some(before) = self.open()?.remove(&mark) else {
            return Ok(None);
        };
        let mut committed = None;
        let mut settle = |made: Timestamp, history: &mut TableHistory| {
            let own = |change: &TableChange| change.transaction == Some(mark);
            // All before one that was there already when the transaction made its first.
            let was_there = |change: &TableChange| {
                let moment = change.committed;
                moment.is_some_and(|moment| moment.version <= before)
            };
            let first = history.changes.iter().rposition(was_there);
            let first = first.map_or(0, |last| last + 1);
            if !history.changes[first..].iter().any(own) {
                return Ok(());
            }
            if let TransactionEnd::RolledBack { kept } = end
                && !kept.contains(&made)
            {
                history.changes.retain(|change| !own(change));
                return Ok(());
            }
            let moment = match committed {
                Some(moment) => moment,
                None => *committed.insert(self.tick(clock.now())?),
            };
            let later = history.changes[first..].iter_mut();
            for change in later.filter(|change| own(change)) {
                change.transaction = None;
                change.committed = Some(moment);
            }
            Ok::<_, SfError>(())
        };
        for (_, entry) in all_schemas(&mut dbs, &mut dropped) {
            for (name, history) in &mut entry.histories {
                let made = entry.tables.get(name).map(|table| table.created_on);
                if let (Some(made), Some(history)) = (made, history) {
                    settle(made, history)?;
                }
            }
            for table in &mut entry.dropped {
                if let Some(history) = &mut table.history {
                    settle(table.table.created_on, history)?;
                }
            }
        }
        Ok(committed)
    }

    fn named_change(&self, statement: &str) -> SfResult<Option<NamedChange>> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        let mut found: Option<NamedChange> = None;
        for (_, entry) in all_schemas(&mut dbs, &mut dropped) {
            let kept = entry.dropped.iter().filter_map(|d| d.history.as_ref());
            let histories = entry.histories.values().flatten().chain(kept);
            for change in histories.flat_map(|history| &history.changes) {
                if change.statement.as_deref() != Some(statement) {
                    continue;
                }
                found = Some(NamedChange::with(change, found));
            }
        }
        Ok(found)
    }

    fn last_moment(&self) -> SfResult<Moment> {
        Ok(*self.lock_moment()?)
    }

    fn record_loads(&self, table: (&str, &str, &str), files: Vec<LoadedFile>) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        schema
            .loads
            .entry(name.to_string())
            .or_default()
            .extend(files);
        Ok(())
    }

    fn clear_loads(&self, table: (&str, &str, &str)) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut dbs = self.lock()?;
        let schema = dbs
            .get_mut(db)
            .and_then(|d| d.schemas.get_mut(sc))
            .filter(|s| s.tables.contains_key(name))
            .ok_or_else(|| does_not_exist("Table", &format!("{db}.{sc}.{name}")))?;
        schema.loads.remove(name);
        Ok(())
    }

    fn loads(&self, table: (&str, &str, &str)) -> SfResult<Vec<LoadedFile>> {
        let (db, sc, name) = table;
        Ok(self
            .lock()?
            .get(db)
            .and_then(|d| d.schemas.get(sc))
            .and_then(|s| s.loads.get(name))
            .cloned()
            .unwrap_or_default())
    }

    fn set_grants_on(&self, key: &ObjectKey, grants: Vec<Grant>) -> SfResult<()> {
        grant::set_on(&mut *self.lock_grants()?, key, grants);
        Ok(())
    }

    fn grant(&self, grants: Vec<Grant>) -> SfResult<()> {
        grant::add_all(&mut *self.lock_grants()?, grants);
        Ok(())
    }

    fn revoke(&self, revokes: &[Revoke]) -> SfResult<Vec<usize>> {
        Ok(grant::remove_all(&mut *self.lock_grants()?, revokes))
    }

    fn transfer(&self, transfers: &[NewOwner]) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut objects = self.lock_objects()?;
        for t in transfers {
            if owner_of(&mut dbs, &mut objects, &t.key).is_none() {
                return Err(does_not_exist("Object", &t.key.qualified()));
            }
        }
        let mut grants = self.lock_grants()?;
        for t in transfers {
            if let Some(owner) = owner_of(&mut dbs, &mut objects, &t.key) {
                let old = std::mem::replace(owner, t.owner.clone());
                grant::transferred(&mut grants, t, &old);
            }
        }
        Ok(())
    }

    fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        let mut dbs = self.lock()?;
        let mut dropped = self.lock_dropped()?;
        reassign_all(&mut dbs, &mut dropped, &mut self.lock_objects()?, from, to);
        Ok(())
    }

    fn grants(&self) -> SfResult<Vec<Grant>> {
        Ok(self.lock_grants()?.clone())
    }
}
