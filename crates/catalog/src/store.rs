//! The metadata store interface.
//!
//! Snowflake keeps all object metadata in a transactional key-value store in its
//! cloud services layer (FoundationDB). snowmock hides its store behind this
//! trait: [`crate::MemoryStore`] for tests and in-memory runs,
//! [`crate::SqliteStore`] when a data directory is set.
//!
//! Every implementation must pass the same conformance tests (`tests` module of
//! this crate), so the two never drift apart.

use snowmock_core::{Clock, SfError, SfResult};
use std::collections::BTreeMap;

use snowmock_core::Timestamp;

use crate::constraint::Renamed;
use crate::grant::{Grant, NewOwner, Revoke};
use crate::history::{Moment, NamedChange, SchemaPast, TablePast, TransactionEnd};
use crate::load::{History, LoadedFile, Partitions};
use crate::model::{CreateMode, Created, Database, Schema, Table};
use crate::object::{CatalogObject, ObjectKey};
use crate::partition::PartitionMeta;
use crate::stream_log::{Added, StreamId, StreamOffset, StreamRead, StreamRows};

/// What [`MetadataStore::rewrite_object_texts`] does with the kind, the
/// properties and the definition of an object.
pub type TextChange<'a> =
    dyn FnMut(&str, &mut BTreeMap<String, String>, &mut Option<String>) -> bool + 'a;

/// A table as it is kept for `UNDROP`.
#[derive(Debug)]
pub struct DroppedVersion {
    /// Its definition.
    pub table: Table,
    /// Its partitions.
    pub partitions: Vec<PartitionMeta>,
    /// Its load history.
    pub loads: Vec<LoadedFile>,
}

/// A table, or a dropped one that is kept, as `SHOW TABLES HISTORY` needs it.
#[derive(Debug, Clone)]
pub struct TableVersion {
    /// Its definition.
    pub table: Table,
    /// When it was dropped or replaced; `None` for a table that is there.
    pub dropped_on: Option<Timestamp>,
    /// Its partitions.
    pub partitions: Vec<PartitionMeta>,
}

/// Storage for catalog objects. Names passed in are canonical.
pub trait MetadataStore: Send + Sync + std::fmt::Debug {
    /// Runs `work`, and keeps what it changes through this store wholly or
    /// not at all: not when it fails, and not when the process ends in the
    /// middle. Calls of other threads wait until it is done, so none reads a
    /// part. `work` must call the store from the thread that called this, and
    /// must not wait for another thread that does.
    ///
    /// The default only runs `work`, for a store that doesn't outlive the
    /// process. A failure there leaves what was changed before it.
    ///
    /// # Errors
    /// Those of `work`, and when the changes can't be kept.
    fn atomically(&self, work: &mut dyn FnMut() -> SfResult<()>) -> SfResult<()> {
        work()
    }

    /// Whether [`Self::atomically`] takes back what a failed `work` changed.
    fn keeps_all_or_nothing(&self) -> bool {
        false
    }

    /// Stores grants on objects that are not temporary, as [`Self::grant`],
    /// without a look at a session's temporary objects. A clone uses it
    /// inside [`Self::atomically`]: what has become of those can't be told
    /// before the changes are kept.
    fn grant_permanent(&self, grants: Vec<Grant>) -> SfResult<()> {
        self.grant(grants)
    }

    /// Creates a database. Errors with 002002 if it exists and `mode` is [`CreateMode::Fail`].
    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created>;
    /// Drops a database and everything in it. Returns whether it existed. It
    /// is kept for [`Self::undrop_database`], and so is a database that
    /// [`Self::create_database`] replaces.
    fn drop_database(&self, name: &str) -> SfResult<bool>;
    /// Looks up a database.
    fn database(&self, name: &str) -> SfResult<Option<Database>>;
    /// All databases, ordered by name.
    fn databases(&self) -> SfResult<Vec<Database>>;

    /// Creates a schema. Errors with 002003 if the database does not exist.
    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created>;
    /// Restores the database of this name that was dropped last, if its days aren't over
    /// ([`crate::retention`]), or the one before, with
    /// everything it had. Errors with 002002 if a database has the name and
    /// 090025 if none was dropped.
    fn undrop_database(&self, name: &str) -> SfResult<()>;
    /// Restores a schema, as [`Self::undrop_database`] a database. Errors
    /// with 002003 if the database does not exist.
    fn undrop_schema(&self, database: &str, name: &str) -> SfResult<()>;
    /// Drops a schema and its tables. Returns whether it existed. It is kept
    /// for [`Self::undrop_schema`], and so is a schema that
    /// [`Self::create_schema`] replaces.
    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool>;
    /// Looks up a schema.
    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>>;
    /// Schemas of one database, or of all databases, ordered by database then name.
    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>>;

    /// Gives a database, or its schema `schema`, a new comment. False when
    /// there is none.
    fn set_comment(&self, database: &str, schema: Option<&str>, comment: &str) -> SfResult<bool>;

    /// Sets `DATA_RETENTION_TIME_IN_DAYS` of a database, or of its schema
    /// `schema`; `None` unsets it. False when there is none.
    fn set_retention(
        &self,
        database: &str,
        schema: Option<&str>,
        days: Option<u64>,
    ) -> SfResult<bool>;

    /// Whether `UNDROP TABLE` of this name restores a temporary table, which
    /// only a session's own store has.
    fn undrops_temporary(&self, _database: &str, _schema: &str, _name: &str) -> SfResult<bool> {
        Ok(false)
    }

    /// Creates a table. Errors with 002003 if the schema does not exist.
    fn create_table(&self, table: Table, mode: CreateMode) -> SfResult<Created>;
    /// Creates a table that has `parts` from the start, unless it exists and
    /// stays. A reader can see it empty between the two steps.
    fn create_filled_table(
        &self,
        table: Table,
        mode: CreateMode,
        parts: Vec<PartitionMeta>,
    ) -> SfResult<Created> {
        let key = [&table.database, &table.schema, &table.name].map(Clone::clone);
        let created = self.create_table(table, mode)?;
        if created != Created::AlreadyExisted {
            // No stream can be on a table that has just been made.
            self.add_partitions((&key[0], &key[1], &key[2]), parts, Added::none())?;
        }
        Ok(created)
    }
    /// Drops a table. Returns whether it existed. It is kept for
    /// [`Self::undrop_table`], with its partitions, load history and grants,
    /// unless its retention time is 0. So is a table that
    /// [`Self::create_table`] replaces. It goes with its schema.
    fn drop_table(&self, database: &str, schema: &str, name: &str, at: Timestamp)
    -> SfResult<bool>;
    /// When the table that [`Self::undrop_table`] would restore was dropped.
    fn dropped_on(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Timestamp>>;
    /// Changes the kept version of the table that was made at `created_on`,
    /// by the name it had if several were: a statement or a transaction can
    /// still write to a table that was dropped meanwhile. `false` when none is
    /// kept.
    fn amend_dropped(
        &self,
        table: (&str, &str, &str),
        created_on: Timestamp,
        amend: &mut dyn FnMut(&mut DroppedVersion),
    ) -> SfResult<bool>;
    /// Restores the table of this name that was dropped last and whose days aren't over,
    /// as [`Self::undrop_database`]. Errors with
    /// 002002 if a table has the name and 090025 if none was dropped.
    fn undrop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<()>;
    /// Looks up a table, to use it.
    ///
    /// # Errors
    /// `SNOWMOCK-0001` when it has a column of a type that this version
    /// doesn't know ([`Table::check_types`]).
    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>>;
    /// Tables in a database and/or schema (or all), ordered by database, schema, name.
    /// They are for a list: one can have a column of an unknown type, so what
    /// reads or copies them calls [`Table::check_types`] first.
    fn tables(&self, database: Option<&str>, schema: Option<&str>) -> SfResult<Vec<Table>>;
    /// The table of this name as [`Self::tables`] has it.
    fn listed_table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>>;
    /// The permanent tables of `database` that temporary ones of this store
    /// hide, with their partitions: `INFORMATION_SCHEMA` shows them too.
    /// Only a store with a session's temporary tables has any.
    fn hidden_tables(&self, _database: &str) -> SfResult<Vec<(Table, Vec<PartitionMeta>)>> {
        Ok(Vec::new())
    }
    /// The permanent objects of a type in `database` that temporary ones of
    /// this store hide.
    fn hidden_objects(&self, _kind: &str, _database: &str) -> SfResult<Vec<CatalogObject>> {
        Ok(Vec::new())
    }
    /// The store behind a session's own view of it, where a table keeps its
    /// name when a temporary one hides it.
    fn permanent_store(&self) -> Option<&dyn MetadataStore> {
        None
    }
    /// The grants that aren't a session's own: those on what temporary objects
    /// hide are among them, and those on the temporary objects are not.
    fn permanent_grants(&self) -> SfResult<Vec<Grant>> {
        self.grants()
    }
    /// The object of `key` that isn't a session's own: the one that a
    /// temporary object hides, or the object itself.
    fn permanent_object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
        self.object(key)
    }
    /// The permanent table that a temporary table or view of this name hides,
    /// if any.
    fn hidden_table(&self, _database: &str, _schema: &str, _name: &str) -> SfResult<Option<Table>> {
        Ok(None)
    }
    /// The tables of one schema, of a database or of all, and the versions that
    /// [`Self::undrop_table`] can restore, from one read. In the order of the
    /// names; of one name those that were dropped first come first, and the
    /// table that is there last. A version whose schema or database is dropped
    /// isn't among them.
    fn table_versions(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<TableVersion>>;
    /// Replaces an existing table's definition, possibly under a new name: for `ALTER TABLE`,
    /// and when an identity column hands out values (`sequence.rs`).
    /// A later `altered_on` than the one in `table` is kept.
    /// Errors with 002003 if the old table is missing and 002002 if the new name is taken.
    fn update_table(&self, old_name: (&str, &str, &str), table: Table) -> SfResult<()>;

    /// Replaces the DEFAULT `old` of every column of every table by `new`, in
    /// one step: a sequence was renamed.
    fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()>;
    /// Has every foreign key that refers to a renamed table or key refer to
    /// its new name, in one step.
    fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()>;
    /// Notes that a statement wrote to a table at `at`
    /// ([`crate::Changed::altered_on`]), unless a later time is noted. A table
    /// that is gone is left alone.
    fn touch_table(&self, table: (&str, &str, &str), at: Timestamp) -> SfResult<()>;

    /// Creates a generic object. Errors with 002003 if its database or schema
    /// does not exist. `OR REPLACE` keeps the old version as dropped, like Time Travel.
    fn create_object(&self, object: CatalogObject, mode: CreateMode) -> SfResult<Created>;
    /// Looks up a live object.
    fn object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>>;
    /// Live objects of a storage type, optionally limited to a database and/or
    /// schema, ordered by database, schema, name and signature.
    fn objects(
        &self,
        kind: &str,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<CatalogObject>>;
    /// The objects of a storage type that are in a schema or were dropped from it, each
    /// with when that was. One that was replaced counts as dropped.
    fn object_pasts(
        &self,
        kind: &str,
        database: &str,
        schema: &str,
    ) -> SfResult<Vec<(CatalogObject, Option<Timestamp>)>>;
    /// Drops an object, keeping it for `UNDROP`. Returns whether it existed.
    fn drop_object(&self, key: &ObjectKey, at: Timestamp) -> SfResult<bool>;
    /// Restores the most recently dropped version. Errors with 002002 if a live
    /// object has the name and 002003 if nothing was dropped.
    fn undrop_object(&self, key: &ObjectKey) -> SfResult<()>;
    /// Replaces a live object (for `ALTER`), possibly under a new key.
    /// Errors with 002003 if it is missing and 002002 if the new key is taken.
    fn update_object(&self, old: &ObjectKey, object: CatalogObject) -> SfResult<()>;

    /// Gives the properties and the definition of every generic object, the
    /// dropped ones too, to `change`, which says whether it changed them. A
    /// store that keeps files then leaves nothing of the old texts in them.
    /// Of an object whose properties can't be read, only the definition is
    /// changed. Gives why old texts can still be in the files, although no
    /// object holds them any more.
    ///
    /// # Errors
    /// When the store can't be read or written, so that objects hold them
    /// still.
    fn rewrite_object_texts(&self, change: &mut TextChange<'_>) -> SfResult<Option<SfError>> {
        // What is in memory only was made by this version.
        let _ = change;
        Ok(None)
    }

    /// Appends partitions to a table (a new table version). Errors with 002003
    /// if the table does not exist. Dropping, replacing or renaming the table
    /// drops or carries its partitions with it.
    ///
    /// `added` names those that hold new rows only, here and in
    /// [`Self::replace_partitions`] and [`Self::write_table`]: they go into the
    /// log of the table's streams in the same step (ADR 0020).
    fn add_partitions(
        &self,
        table: (&str, &str, &str),
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<()>;
    /// Replaces a table's partitions with `parts`: the new table version that
    /// `DELETE`, `UPDATE` and `TRUNCATE` write. The files of the old version
    /// are left alone. With `expected`, only when the current version is
    /// exactly these paths in this order; `false` when it is not (another
    /// statement changed the table meanwhile), and nothing changes. Errors
    /// with 002003 when the table does not exist.
    fn replace_partitions(
        &self,
        table: (&str, &str, &str),
        expected: Option<&[String]>,
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<bool>;
    /// A table's partitions in the order they were added (empty for a table
    /// without data or one that does not exist).
    fn partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>>;

    /// Gives a stream that was just made its offset: the end of the log of
    /// `table`. Only an append-only stream on a table has one. It goes with a
    /// dropped or replaced stream, and stays through an `ALTER`.
    fn start_stream(
        &self,
        stream: &ObjectKey,
        table: (&str, &str, &str),
        at: Timestamp,
    ) -> SfResult<()>;
    /// The offset of a stream; `None` for one without an offset. While a
    /// transaction that has consumed it is open, the offset is from before.
    fn stream_offset(&self, stream: &ObjectKey) -> SfResult<Option<StreamOffset>>;
    /// What a stream has to give: up to the position `until` of the log, or
    /// all of it. While a transaction that has consumed it is open, a stream
    /// gives the same as before: to that one, if its mark is `transaction`, up
    /// to where it has read, and to the others also what came since.
    fn stream_rows(
        &self,
        stream: &ObjectKey,
        until: Option<u64>,
        transaction: Option<u32>,
    ) -> SfResult<StreamRows>;
    /// Moves the offset of a stream to the end of what was read of it. False,
    /// and nothing changes, when the offset is no longer where that began:
    /// somebody else has consumed the rows. So it is while another open
    /// transaction of this server has moved it. A stream that is gone or replaced
    /// has nothing to move.
    ///
    /// The open transaction with the mark `transaction` can take it back
    /// ([`Self::settle_streams`]). It moves an offset once, and what it has
    /// read stays in the log until it ends.
    fn consume_stream(
        &self,
        read: &StreamRead,
        at: Timestamp,
        transaction: Option<u32>,
    ) -> SfResult<bool>;
    /// Ends the transaction with this mark for the offsets that it moved:
    /// those of `back` go back to where they were, and the others stay. Gives
    /// those of `back` that somebody else has moved since, which stay too.
    fn settle_streams(&self, mark: u32, back: &[StreamId]) -> SfResult<Vec<StreamId>>;
    /// The last position that the log of added rows has given.
    fn log_end(&self) -> SfResult<u64>;
    /// Every partition that the log has of a table. It can be one that the
    /// table doesn't have any more.
    fn logged_partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>>;
    /// Ends the transaction with this mark ([`Added::in_transaction`]) in the
    /// log: the partitions `undone` were never added, and the others are added
    /// now.
    fn settle_added(&self, mark: u32, undone: &[String]) -> SfResult<()>;
    /// Begins the history of each table that has none, or that an older version
    /// has written to (ADR 0022): it is known from now on. Commits what a stopped
    /// server left open in the log. For the start of a server.
    fn begin_histories(&self, at: Timestamp) -> SfResult<()>;
    /// A table with what is known of its past, from one read. `None` when there
    /// is no such table.
    fn past(&self, table: (&str, &str, &str)) -> SfResult<Option<TablePast>>;
    /// Ends the transaction with the mark of [`Author::transaction`] in the log of
    /// the changes. `clock` is read when the store has its lock.
    /// Gives the version that the changes have then, if any are left.
    ///
    /// [`Author::transaction`]: crate::Author::transaction
    fn settle_changes(
        &self,
        mark: u32,
        clock: &dyn Clock,
        end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>>;
    /// The same in the log of a session's temporary tables, which are in memory: for
    /// when what the permanent store has of the transaction is settled and kept.
    fn settle_temporary_changes(
        &self,
        _mark: u32,
        _clock: &dyn Clock,
        _end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>> {
        Ok(None)
    }
    /// The permanent tables that are in a schema or were in it, each with its past, all
    /// from one read. Those in a schema that is dropped aren't among them.
    fn schema_pasts(&self, database: &str, schema: &str) -> SfResult<Vec<SchemaPast>>;
    /// The mark of the open transaction of whoever reads through this store.
    fn open_transaction(&self) -> SfResult<Option<u32>> {
        Ok(None)
    }
    /// What the log has of the statement with this id, in any table.
    fn named_change(&self, statement: &str) -> SfResult<Option<NamedChange>>;
    /// When the last change became a version.
    fn last_moment(&self) -> SfResult<Moment>;

    /// Adds staged files to a table's load history. Errors with 002003 if the
    /// table does not exist. Dropping, replacing or renaming the table drops
    /// or carries its history with it.
    fn record_loads(&self, table: (&str, &str, &str), files: Vec<LoadedFile>) -> SfResult<()>;
    /// Changes a table's partitions and its load history in one step, so that
    /// after a hard stop it has both changes or neither: rows without their
    /// history would be loaded again. `false`, with nothing changed, when
    /// [`Partitions::Replace`] expects other partitions than the table has.
    /// Errors with 002003 if the table does not exist.
    fn write_table(
        &self,
        table: (&str, &str, &str),
        partitions: Partitions<'_>,
        history: History,
    ) -> SfResult<bool>;
    /// A table's load history in the order it was recorded (empty for a table
    /// that nothing was loaded into or one that does not exist).
    fn loads(&self, table: (&str, &str, &str)) -> SfResult<Vec<LoadedFile>>;
    /// Empties a table's load history, as `TRUNCATE TABLE` does, so that the
    /// same files can be loaded again. Errors with 002003 if the table does
    /// not exist.
    fn clear_loads(&self, table: (&str, &str, &str)) -> SfResult<()>;

    /// Puts `grants`, which are all on `key`, in the place of those on it
    /// (`COPY GRANTS`).
    fn set_grants_on(&self, key: &ObjectKey, grants: Vec<Grant>) -> SfResult<()>;
    /// Stores the grants of one statement, all of them or none. The same
    /// privilege on the same thing to the same grantee by the same role is one
    /// grant: granting it again keeps the first and adds the grant option when
    /// the new one has it. Nothing is checked: neither that the object exists
    /// nor that the grantee does.
    ///
    /// Grants follow their object: they go with a dropped or replaced object
    /// ([`undrop_object`](Self::undrop_object) brings back those on it),
    /// database, schema, role or user, move with a renamed one, and an object
    /// created in a schema or database gets the future grants for its type
    /// (those of the schema; those of the database when the schema has none).
    fn grant(&self, grants: Vec<Grant>) -> SfResult<()>;
    /// Takes away what one statement revokes, all of it or nothing. Returns
    /// how many grants each of `revokes` changed, in their order.
    fn revoke(&self, revokes: &[Revoke]) -> SfResult<Vec<usize>>;
    /// Gives objects a new owner and changes the grants on them, all of them or
    /// none. Errors with 002003 if one does not exist.
    fn transfer(&self, transfers: &[NewOwner]) -> SfResult<()>;
    /// Makes `to` the owner of everything that `from` owns, for when the role
    /// `from` goes or has a new name. The store doesn't do it by itself: it
    /// doesn't know the system roles, which own objects without being stored.
    fn reassign(&self, from: &str, to: &str) -> SfResult<()>;
    /// Every grant, in the order they were made.
    fn grants(&self) -> SfResult<Vec<Grant>>;
}
