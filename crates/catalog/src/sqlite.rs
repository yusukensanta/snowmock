//! SQLite-backed metadata store, used when the server has a data directory.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use snowmock_core::{Clock, SfError, SfResult, SfType, Timestamp};

use crate::constraint::{Renamed, follow};
use crate::grant::{self, Grant, Grantee, NewOwner, Revoke, Securable};
use crate::history::{
    Author, Definition, Moment, NamedChange, SchemaPast, TablePast, TransactionEnd,
};
use crate::load::{History, LoadedFile, Partitions};
use crate::model::{
    Changed, ColumnDef, CreateMode, Created, Database, Schema, Table, TableSettings,
    already_exists, does_not_exist, not_to_restore, parse_kind,
};
use crate::object::{CatalogObject, ObjectKey};
use crate::partition::{ColumnStats, PartitionMeta};
use crate::retention;
use crate::store::{DroppedVersion, MetadataStore, TableVersion, TextChange};
use crate::stream_log::{Added, StreamId, StreamOffset, StreamRead, StreamRows};

mod history;
mod server;
mod streams;

const SCHEMA_SQL: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS databases (
    name       TEXT PRIMARY KEY,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    transient  INTEGER NOT NULL,
    retention_days INTEGER
);
CREATE TABLE IF NOT EXISTS schemas (
    database   TEXT NOT NULL REFERENCES databases(name) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    transient  INTEGER NOT NULL,
    retention_days INTEGER,
    PRIMARY KEY (database, name)
);
CREATE TABLE IF NOT EXISTS tables (
    database   TEXT NOT NULL,
    schema     TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    columns    TEXT NOT NULL,
    altered_on INTEGER,
    ddl_on     INTEGER,
    ddl_by     TEXT,
    constraints TEXT,
    PRIMARY KEY (database, schema, name),
    FOREIGN KEY (database, schema) REFERENCES schemas(database, name) ON DELETE CASCADE
);
-- Generic objects. Dropped versions stay (dropped_on set) for UNDROP; only one
-- live version per key. Account-level objects have no database, so the foreign
-- keys only apply when database/schema are set.
CREATE TABLE IF NOT EXISTS objects (
    id         INTEGER PRIMARY KEY,
    kind       TEXT NOT NULL,
    database   TEXT REFERENCES databases(name) ON DELETE CASCADE,
    schema     TEXT,
    name       TEXT NOT NULL,
    signature  TEXT NOT NULL,
    subtype    TEXT,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    properties TEXT NOT NULL,
    definition TEXT,
    dropped_on INTEGER,
    FOREIGN KEY (database, schema) REFERENCES schemas(database, name) ON DELETE CASCADE
);
CREATE UNIQUE INDEX IF NOT EXISTS objects_live
    ON objects (kind, ifnull(database, ''), ifnull(schema, ''), name, signature)
    WHERE dropped_on IS NULL;
-- A table version is the ordered list of its micro-partitions (id order).
-- Partitions follow a renamed table (ON UPDATE) and go with a dropped one.
CREATE TABLE IF NOT EXISTS partitions (
    id         INTEGER PRIMARY KEY,
    database   TEXT NOT NULL,
    schema     TEXT NOT NULL,
    tbl        TEXT NOT NULL,
    path       TEXT NOT NULL,
    row_count  INTEGER NOT NULL,
    bytes      INTEGER NOT NULL,
    created_on INTEGER NOT NULL,
    columns    TEXT NOT NULL,
    FOREIGN KEY (database, schema, tbl) REFERENCES tables(database, schema, name)
        ON DELETE CASCADE ON UPDATE CASCADE
);
-- A table's load history: the staged files COPY has loaded into it (id order).
-- It follows a renamed table and goes with a dropped one, like partitions.
CREATE TABLE IF NOT EXISTS loads (
    id        INTEGER PRIMARY KEY,
    database  TEXT NOT NULL,
    schema    TEXT NOT NULL,
    tbl       TEXT NOT NULL,
    file      TEXT NOT NULL,
    md5       TEXT NOT NULL,
    row_count INTEGER NOT NULL,
    loaded_on INTEGER NOT NULL,
    FOREIGN KEY (database, schema, tbl) REFERENCES tables(database, schema, name)
        ON DELETE CASCADE ON UPDATE CASCADE
);
-- Grants, in the order they were made (id order). `scope` is ACCOUNT, OBJECT
-- or FUTURE; an object's key is in kind, database, schema, name and signature,
-- and a future grant's type and place in kind, database and schema. No foreign
-- keys: the store changes this list itself (see `grant.rs`).
CREATE TABLE IF NOT EXISTS grants (
    id           INTEGER PRIMARY KEY,
    privilege    TEXT NOT NULL,
    scope        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    database     TEXT,
    schema       TEXT,
    name         TEXT NOT NULL,
    signature    TEXT NOT NULL,
    grantee_kind TEXT NOT NULL,
    grantee      TEXT NOT NULL,
    grant_option INTEGER NOT NULL,
    granted_by   TEXT NOT NULL,
    created_on   INTEGER NOT NULL
);
-- The grants on dropped versions of objects (`dropped`), which come back with them
-- (UNDROP). A table of its own, so that nothing takes them for live ones.
CREATE TABLE IF NOT EXISTS dropped_grants (
    id           INTEGER PRIMARY KEY,
    dropped      INTEGER NOT NULL REFERENCES objects(id) ON DELETE CASCADE,
    privilege    TEXT NOT NULL,
    scope        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    database     TEXT,
    schema       TEXT,
    name         TEXT NOT NULL,
    signature    TEXT NOT NULL,
    grantee_kind TEXT NOT NULL,
    grantee      TEXT NOT NULL,
    grant_option INTEGER NOT NULL,
    granted_by   TEXT NOT NULL,
    created_on   INTEGER NOT NULL
);
";

/// Where the tables that `UNDROP` can restore are kept, with what goes with
/// them: the same columns as for live ones, and the version they belong to.
const DROPPED_SQL: &str = "
CREATE TABLE IF NOT EXISTS dropped_tables (
    id         INTEGER PRIMARY KEY,
    dropped_on INTEGER NOT NULL,
    database   TEXT NOT NULL,
    schema     TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    columns    TEXT NOT NULL,
    altered_on INTEGER,
    ddl_on     INTEGER,
    ddl_by     TEXT,
    constraints TEXT,
    settings   TEXT,
    FOREIGN KEY (database, schema) REFERENCES schemas(database, name) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS dropped_partitions (
    id         INTEGER PRIMARY KEY,
    dropped    INTEGER NOT NULL REFERENCES dropped_tables(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    row_count  INTEGER NOT NULL,
    bytes      INTEGER NOT NULL,
    created_on INTEGER NOT NULL,
    columns    TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS dropped_loads (
    id        INTEGER PRIMARY KEY,
    dropped   INTEGER NOT NULL REFERENCES dropped_tables(id) ON DELETE CASCADE,
    file      TEXT NOT NULL,
    md5       TEXT NOT NULL,
    row_count INTEGER NOT NULL,
    loaded_on INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dropped_table_grants (
    id           INTEGER PRIMARY KEY,
    dropped      INTEGER NOT NULL REFERENCES dropped_tables(id) ON DELETE CASCADE,
    privilege    TEXT NOT NULL,
    scope        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    database     TEXT,
    schema       TEXT,
    name         TEXT NOT NULL,
    signature    TEXT NOT NULL,
    grantee_kind TEXT NOT NULL,
    grantee      TEXT NOT NULL,
    grant_option INTEGER NOT NULL,
    granted_by   TEXT NOT NULL,
    created_on   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS dropped_partitions_of ON dropped_partitions (dropped);
CREATE INDEX IF NOT EXISTS dropped_loads_of ON dropped_loads (dropped);
CREATE INDEX IF NOT EXISTS dropped_table_grants_of ON dropped_table_grants (dropped);
CREATE INDEX IF NOT EXISTS dropped_tables_named ON dropped_tables (database, schema, name);
-- The databases (`schema` is NULL) and schemas that UNDROP can restore. What
-- they had stays in its tables under a hidden name, which begins with a control
-- character, can't be guessed, and every list leaves out.
CREATE TABLE IF NOT EXISTS dropped_containers (
    id       INTEGER PRIMARY KEY,
    database TEXT NOT NULL,
    schema   TEXT,
    name     TEXT NOT NULL
);
-- When each was dropped (ADR 0022). One that an older release dropped has no row until the
-- next start. It goes with what it is of, because SQLite gives an id again.
CREATE TABLE IF NOT EXISTS dropped_container_times (
    container  INTEGER PRIMARY KEY REFERENCES dropped_containers(id) ON DELETE CASCADE,
    dropped_on INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dropped_container_grants (
    id           INTEGER PRIMARY KEY,
    dropped      INTEGER NOT NULL REFERENCES dropped_containers(id) ON DELETE CASCADE,
    privilege    TEXT NOT NULL,
    scope        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    database     TEXT,
    schema       TEXT,
    name         TEXT NOT NULL,
    signature    TEXT NOT NULL,
    grantee_kind TEXT NOT NULL,
    grantee      TEXT NOT NULL,
    grant_option INTEGER NOT NULL,
    granted_by   TEXT NOT NULL,
    created_on   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS dropped_container_grants_of ON dropped_container_grants (dropped);
-- What is kept stays in these, so a table's own rows have to be found.
CREATE INDEX IF NOT EXISTS partitions_of ON partitions (database, schema, tbl);
CREATE INDEX IF NOT EXISTS loads_of ON loads (database, schema, tbl);
";

/// How a hidden name begins ([`hide`]).
const HIDDEN: char = '\u{1}';

const PARTITION_COLUMNS: &str = "path, row_count, bytes, created_on, columns";
const LOAD_COLUMNS: &str = "file, md5, row_count, loaded_on";

/// The names of the tables of grants. Each has a twin, `database_role_<name>`,
/// for the grants to and of database roles, which versions up to v0.17.0 don't
/// read: they would take such a grantee for an account role.
const GRANT_TABLES: [&str; 4] = [
    "grants",
    "dropped_grants",
    "dropped_table_grants",
    "dropped_container_grants",
];

/// What the twin of `table` is called.
fn database_role_twin(table: &str) -> String {
    format!("database_role_{table}")
}

/// What the table beside `table` for future ownership is called. Those rules
/// are apart because v0.22.0 and earlier would copy them onto new tables as
/// grants.
fn future_owner_twin(table: &str) -> String {
    format!("future_owner_{table}")
}

/// Creates the twins of [`GRANT_TABLES`]. `grantee_database` is set for a
/// database role as the grantee.
fn create_twin_tables(conn: &Connection) -> SfResult<()> {
    for (table, twin) in GRANT_TABLES.iter().flat_map(|&table| {
        [database_role_twin(table), future_owner_twin(table)].map(|twin| (table, twin))
    }) {
        // What a dropped version had goes when the version does.
        let dropped = match table {
            "dropped_grants" => {
                "dropped INTEGER NOT NULL REFERENCES objects(id) ON DELETE CASCADE,"
            }
            "dropped_table_grants" => {
                "dropped INTEGER NOT NULL REFERENCES dropped_tables(id) ON DELETE CASCADE,"
            }
            "dropped_container_grants" => {
                "dropped INTEGER NOT NULL REFERENCES dropped_containers(id) ON DELETE CASCADE,"
            }
            _ => "",
        };
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {twin} (
                 id INTEGER PRIMARY KEY, {dropped}
                 privilege TEXT NOT NULL, scope TEXT NOT NULL, kind TEXT NOT NULL,
                 database TEXT, schema TEXT, name TEXT NOT NULL, signature TEXT NOT NULL,
                 grantee_kind TEXT NOT NULL, grantee TEXT NOT NULL, grantee_database TEXT,
                 grant_option INTEGER NOT NULL, granted_by TEXT NOT NULL,
                 created_on INTEGER NOT NULL
             )"
        ))
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// The tables of grants on dropped versions.
#[derive(Debug, Clone, Copy)]
enum Kept {
    Object(i64),
    Table(i64),
    Container(i64),
}

impl Kept {
    fn place(self) -> (&'static str, i64) {
        match self {
            Self::Object(id) => ("dropped_grants", id),
            Self::Table(id) => ("dropped_table_grants", id),
            Self::Container(id) => ("dropped_container_grants", id),
        }
    }
}

/// The columns that `tables` got after its first version, with their types.
const ADDED_TO_TABLES: &[(&str, &str)] = &[
    ("altered_on", "INTEGER"),
    ("ddl_on", "INTEGER"),
    ("ddl_by", "TEXT"),
    ("constraints", "TEXT"),
    ("settings", "TEXT"),
];

const OBJECT_COLUMNS: &str = "kind, database, schema, name, signature, subtype, created_on, owner, comment, properties, definition";
/// Matches one key; `IS` compares NULLs as equal.
const OBJECT_KEY_MATCH: &str =
    "kind = ?1 AND database IS ?2 AND schema IS ?3 AND name = ?4 AND signature = ?5";

/// Column definition as persisted (JSON inside the `tables.columns` field).
#[derive(Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // one for each thing a column can be
struct StoredColumn {
    /// Absent in tables stored before column ids existed.
    #[serde(default)]
    id: u32,
    name: String,
    #[serde(rename = "type")]
    ty: String,
    nullable: bool,
    default: Option<String>,
    primary_key: bool,
    unique: bool,
    comment: Option<String>,
    /// Absent in tables stored before identity columns existed, and for
    /// every other column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<crate::Identity>,
    /// Absent in tables stored before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declared: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    added_to_rows: bool,
}

fn poisoned() -> SfError {
    SfError::internal("metadata store poisoned")
}

fn sql_err(e: &rusqlite::Error) -> SfError {
    SfError::internal(format!("metadata store: {e}"))
}

/// A [`MetadataStore`] in a SQLite database file (or in memory, for tests).
#[derive(Debug)]
pub struct SqliteStore {
    conn: Mutex<Connection>,
    /// This server, among those that have the data directory.
    server: server::Server,
    /// The thread that is inside [`MetadataStore::atomically`].
    owner: Mutex<Option<ThreadId>>,
    /// Told when `owner` is `None` again.
    freed: Condvar,
    /// The last version when that one began, and `i64::MAX` while there is none.
    joint_from: AtomicI64,
    /// Entries of open transactions that the file doesn't have. Locked after
    /// `conn`.
    held: Mutex<Vec<streams::Held>>,
    #[cfg(feature = "test-util")]
    hooks: Hooks,
}

/// What a test does in the middle of a statement, and what it can see of it.
#[cfg(feature = "test-util")]
#[derive(Default)]
struct Hooks {
    /// The changes left until [`SqliteStore::at_change`] runs its function.
    at: Mutex<Option<(u64, Hook)>>,
    /// The calls that wait for another thread's `atomically`.
    waiting: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "test-util")]
type Hook = Box<dyn FnOnce() -> SfResult<()> + Send>;

#[cfg(feature = "test-util")]
impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hooks")
    }
}

/// What one method changes, kept wholly or not at all: a savepoint, so that
/// it also works inside the transaction of [`MetadataStore::atomically`].
/// Outside one, a savepoint is a transaction of its own.
struct Transaction<'c> {
    conn: &'c Connection,
    /// Whether it is a transaction of its own, so that `RELEASE` commits.
    outermost: bool,
    open: bool,
    /// What the counters of the histories were.
    counted: history::Counted,
    /// What was logged after this version is in the same commit ([`MetadataStore::atomically`]).
    joint_from: i64,
}

impl<'c> Transaction<'c> {
    /// For changes.
    fn begin(conn: &'c Connection) -> SfResult<Self> {
        let mut this = Self::reading(conn)?;
        // First of all, or it fails at once where this waits for another server.
        server::take_write_lock(conn)?;
        this.counted = history::Counted::of(conn).map_err(|e| sql_err(&e))?;
        Ok(this)
    }

    /// For several reads that belong together.
    fn reading(conn: &'c Connection) -> SfResult<Self> {
        let outermost = conn.is_autocommit();
        conn.execute_batch("SAVEPOINT step")
            .map_err(|e| sql_err(&e))?;
        Ok(Self {
            conn,
            outermost,
            open: true,
            counted: history::Counted::default(),
            joint_from: i64::MAX,
        })
    }

    fn commit(mut self) -> rusqlite::Result<()> {
        self.counted.put_back(self.conn)?;
        self.conn.execute_batch("RELEASE step")?;
        self.open = false;
        Ok(())
    }
}

impl std::ops::Deref for Transaction<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        // `ROLLBACK TO` leaves the savepoint open, and releasing the
        // outermost one commits, which fails again when the commit did: only
        // `ROLLBACK` ends the transaction then.
        let undo = if self.outermost {
            "ROLLBACK"
        } else {
            "ROLLBACK TO step; RELEASE step"
        };
        // It fails when SQLite has rolled everything back by itself.
        if self.open
            && !self.conn.is_autocommit()
            && let Err(e) = self.conn.execute_batch(undo)
        {
            tracing::warn!("metadata store: {e}");
        }
    }
}

/// The store while one thread is inside `atomically`. Dropping it rolls back
/// what isn't committed and lets the other threads in.
struct Alone<'a>(&'a SqliteStore);

impl Drop for Alone<'_> {
    fn drop(&mut self) {
        if let Ok(conn) = self.0.conn.lock()
            && !conn.is_autocommit()
            && let Err(e) = conn.execute_batch("ROLLBACK")
        {
            tracing::warn!("metadata store: {e}");
        }
        self.0.joint_from.store(i64::MAX, Ordering::Relaxed);
        if let Ok(mut owner) = self.0.owner.lock() {
            *owner = None;
            self.0.freed.notify_all();
        }
    }
}

impl SqliteStore {
    /// Opens (or creates) the store at `path`.
    ///
    /// # Errors
    /// When the file cannot be opened or initialised.
    pub fn open(path: &Path) -> SfResult<Self> {
        let conn = Connection::open(path).map_err(|e| sql_err(&e))?;
        Self::init(conn, Some(path))
    }

    /// A private in-memory SQLite database (for tests).
    ///
    /// # Errors
    /// When SQLite cannot be initialised.
    pub fn in_memory() -> SfResult<Self> {
        let conn = Connection::open_in_memory().map_err(|e| sql_err(&e))?;
        Self::init(conn, None)
    }

    /// Makes every change of a load history fail, or work again: a test cuts
    /// a statement there to see what it has committed by then.
    ///
    /// # Errors
    /// When SQLite refuses.
    #[cfg(feature = "test-util")]
    pub fn refuse_history_changes(&self, refuse: bool) -> SfResult<()> {
        let sql = if refuse {
            "CREATE TEMP TRIGGER cut_insert BEFORE INSERT ON loads
                 BEGIN SELECT RAISE(ABORT, 'cut'); END;
             CREATE TEMP TRIGGER cut_delete BEFORE DELETE ON loads
                 BEGIN SELECT RAISE(ABORT, 'cut'); END;"
        } else {
            "DROP TRIGGER cut_insert; DROP TRIGGER cut_delete;"
        };
        self.conn()?.execute_batch(sql).map_err(|e| sql_err(&e))
    }

    /// Makes every change of an object fail, or work again: a test has a data
    /// directory then that can't be rewritten.
    ///
    /// # Errors
    /// When SQLite refuses.
    #[cfg(feature = "test-util")]
    pub fn refuse_object_changes(&self, refuse: bool) -> SfResult<()> {
        let sql = if refuse {
            "CREATE TRIGGER cut_update BEFORE UPDATE ON objects
                 BEGIN SELECT RAISE(ABORT, 'cut'); END;"
        } else {
            "DROP TRIGGER cut_update;"
        };
        self.conn()?.execute_batch(sql).map_err(|e| sql_err(&e))
    }

    /// Leaves no object with properties that can be read.
    ///
    /// # Errors
    /// When SQLite refuses.
    #[cfg(feature = "test-util")]
    pub fn damage_object_properties(&self) -> SfResult<()> {
        self.conn()?
            .execute_batch("UPDATE objects SET properties = 'not json'")
            .map_err(|e| sql_err(&e))
    }

    fn init(conn: Connection, path: Option<&Path>) -> SfResult<Self> {
        conn.execute_batch(SCHEMA_SQL).map_err(|e| sql_err(&e))?;
        conn.execute_batch(DROPPED_SQL).map_err(|e| sql_err(&e))?;
        conn.execute_batch(streams::STREAMS_SQL)
            .map_err(|e| sql_err(&e))?;
        conn.execute_batch(history::HISTORY_SQL)
            .map_err(|e| sql_err(&e))?;
        conn.execute_batch(streams::MOVED_SQL)
            .map_err(|e| sql_err(&e))?;
        create_twin_tables(&conn)?;
        // A file of an older version.
        for table in ["databases", "schemas"] {
            let found = exists(
                &conn,
                "SELECT 1 FROM pragma_table_info(?1) WHERE name = 'retention_days'",
                &[&table],
            )?;
            if !found {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN retention_days INTEGER"
                ))
                .map_err(|e| sql_err(&e))?;
            }
        }
        for table in ["tables", "dropped_tables"] {
            for (column, ty) in ADDED_TO_TABLES {
                let found = exists(
                    &conn,
                    "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
                    &[&table, column],
                )?;
                if !found {
                    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}"))
                        .map_err(|e| sql_err(&e))?;
                }
            }
        }
        warn_of_unknown_grantees(&conn)?;
        // The file is there by now, and has one name for each server.
        let path = path.map(|path| {
            path.canonicalize().unwrap_or_else(|e| {
                tracing::warn!("{}: {e}", path.display());
                path.to_path_buf()
            })
        });
        let server = server::Server::new(path);
        streams::open(&conn, &server)?;
        Ok(Self {
            conn: Mutex::new(conn),
            server,
            owner: Mutex::new(None),
            freed: Condvar::new(),
            joint_from: AtomicI64::new(i64::MAX),
            held: Mutex::new(Vec::new()),
            #[cfg(feature = "test-util")]
            hooks: Hooks::default(),
        })
    }

    /// Runs `run` before the `nth` change of the store from now on, the
    /// first being 1, and fails that change when `run` does: a test cuts a
    /// statement there, or looks at what others see meanwhile.
    ///
    /// # Errors
    /// When an earlier function panicked.
    #[cfg(feature = "test-util")]
    pub fn at_change(
        &self,
        nth: u64,
        run: impl FnOnce() -> SfResult<()> + Send + 'static,
    ) -> SfResult<()> {
        *self.hooks.at.lock().map_err(|_| poisoned())? = Some((nth, Box::new(run)));
        Ok(())
    }

    /// The number of calls that wait for another thread's `atomically`.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.hooks.waiting.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Starts one method's changes.
    #[cfg_attr(
        not(feature = "test-util"),
        expect(
            clippy::unused_self,
            reason = "with test-util it reads the hooks of this catalog"
        )
    )]
    fn begin<'c>(&self, conn: &'c Connection) -> SfResult<Transaction<'c>> {
        #[cfg(feature = "test-util")]
        {
            let mut at = self.hooks.at.lock().map_err(|_| poisoned())?;
            if let Some((left, _)) = at.as_mut() {
                *left = left.saturating_sub(1);
            }
            if let Some((_, run)) = at.take_if(|(left, _)| *left == 0) {
                drop(at);
                run()?;
            }
        }
        let mut tx = Transaction::begin(conn)?;
        tx.joint_from = self.joint_from.load(Ordering::Relaxed);
        Ok(tx)
    }

    /// The connection, once no other thread is inside `atomically`.
    fn conn(&self) -> SfResult<std::sync::MutexGuard<'_, Connection>> {
        // Held until the connection is, so that no `atomically` starts between.
        let _owner = self.free()?;
        self.conn.lock().map_err(|_| poisoned())
    }

    fn held(&self) -> SfResult<std::sync::MutexGuard<'_, Vec<streams::Held>>> {
        self.held.lock().map_err(|_| poisoned())
    }

    /// Keeps the entries of an open transaction that aren't in the file.
    fn hold(&self, entries: Vec<streams::Held>) -> SfResult<()> {
        if !entries.is_empty() {
            self.held()?.extend(entries);
        }
        Ok(())
    }

    /// Waits until no other thread is inside `atomically`.
    fn free(&self) -> SfResult<std::sync::MutexGuard<'_, Option<ThreadId>>> {
        let me = thread::current().id();
        let owner = self.owner.lock().map_err(|_| poisoned())?;
        let other = |o: &mut Option<ThreadId>| o.is_some_and(|o| o != me);
        #[cfg(feature = "test-util")]
        let owner = {
            use std::sync::atomic::Ordering::SeqCst;
            let mut owner = owner;
            if other(&mut owner) {
                self.hooks.waiting.fetch_add(1, SeqCst);
                let freed = self.freed.wait_while(owner, other);
                self.hooks.waiting.fetch_sub(1, SeqCst);
                owner = freed.map_err(|_| poisoned())?;
            }
            owner
        };
        self.freed.wait_while(owner, other).map_err(|_| poisoned())
    }
}

fn exists(conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]) -> SfResult<bool> {
    conn.query_row(sql, args, |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
        .map_err(|e| sql_err(&e))
}

fn decide(found: bool, mode: CreateMode, name: &str) -> SfResult<Option<Created>> {
    match (found, mode) {
        (false, _) => Ok(None),
        (true, CreateMode::Fail) => Err(already_exists(name)),
        (true, CreateMode::IfNotExists) => Ok(Some(Created::AlreadyExisted)),
        (true, CreateMode::Replace) => Ok(Some(Created::Replaced)),
    }
}

/// The retention time in column `at`.
fn days_at(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Option<u64>> {
    Ok(r.get::<_, Option<u32>>(at)?.map(u64::from))
}

/// Days as they are stored: they are 90 at most.
fn stored_days(days: Option<u64>) -> Option<u32> {
    days.map(|days| u32::try_from(days).unwrap_or(u32::MAX))
}

fn row_database(r: &rusqlite::Row<'_>) -> rusqlite::Result<Database> {
    Ok(Database {
        name: r.get(0)?,
        created_on: Timestamp::from_micros(r.get(1)?),
        owner: r.get(2)?,
        comment: r.get(3)?,
        transient: r.get(4)?,
        retention_days: days_at(r, 5)?,
    })
}

fn row_schema(r: &rusqlite::Row<'_>) -> rusqlite::Result<Schema> {
    Ok(Schema {
        database: r.get(0)?,
        name: r.get(1)?,
        created_on: Timestamp::from_micros(r.get(2)?),
        owner: r.get(3)?,
        comment: r.get(4)?,
        transient: r.get(5)?,
        retention_days: days_at(r, 6)?,
    })
}

type RawTable = (
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    String,
    (Option<i64>, Option<i64>, Option<String>, Option<String>),
    Option<String>,
);

fn row_table(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawTable> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        (r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?),
        r.get(12)?,
    ))
}

/// The columns of the table `name` from their JSON.
fn stored_columns(json: &str, name: &str) -> SfResult<Vec<ColumnDef>> {
    let stored: Vec<StoredColumn> = serde_json::from_str(json)
        .map_err(|e| SfError::internal(format!("bad column JSON for {name}: {e}")))?;
    let column = |c: StoredColumn| ColumnDef {
        id: c.id,
        ty: SfType::stored(&c.ty),
        name: c.name,
        nullable: c.nullable,
        default: c.default,
        primary_key: c.primary_key,
        unique: c.unique,
        comment: c.comment,
        identity: c.identity,
        declared: c.declared,
        added_to_rows: c.added_to_rows,
    };
    Ok(stored.into_iter().map(column).collect())
}

fn table_from_raw(raw: RawTable) -> SfResult<Table> {
    let (database, schema, name, kind, created_on, owner, comment, columns, changes, settings) =
        raw;
    let (altered_on, ddl_on, ddl_by, constraints) = changes;
    let columns = stored_columns(&columns, &name)?;
    let mut table = Table {
        kind: parse_kind(&kind)?,
        database,
        schema,
        name,
        created_on: Timestamp::from_micros(created_on),
        owner,
        comment,
        columns,
        constraints: Vec::new(),
        settings: match settings {
            Some(json) => serde_json::from_str(&json)
                .map_err(|e| SfError::internal(format!("bad settings JSON for a table: {e}")))?,
            None => TableSettings::default(),
        },
        changed: match (altered_on, ddl_on, ddl_by) {
            (Some(altered_on), Some(ddl_on), ddl_by) => Some(Changed {
                altered_on: Timestamp::from_micros(altered_on),
                ddl_on: Timestamp::from_micros(ddl_on),
                ddl_by,
            }),
            _ => None,
        },
    };
    table.assign_column_ids();
    table.constraints = match constraints {
        Some(json) => serde_json::from_str(&json).map_err(|e| {
            SfError::internal(format!("bad constraint JSON for {}: {e}", table.name))
        })?,
        None => crate::constraint::from_marks(&table),
    };
    Ok(table)
}

fn columns_json(table: &Table) -> SfResult<String> {
    columns_json_of(&table.columns)
}

fn columns_json_of(columns: &[ColumnDef]) -> SfResult<String> {
    let stored: Vec<StoredColumn> = columns
        .iter()
        .map(|c| StoredColumn {
            id: c.id,
            name: c.name.clone(),
            ty: c.ty.to_string(),
            nullable: c.nullable,
            default: c.default.clone(),
            primary_key: c.primary_key,
            unique: c.unique,
            comment: c.comment.clone(),
            identity: c.identity,
            declared: c.declared.clone(),
            added_to_rows: c.added_to_rows,
        })
        .collect();
    serde_json::to_string(&stored).map_err(|e| SfError::internal(e.to_string()))
}

fn constraints_json(table: &Table) -> SfResult<String> {
    serde_json::to_string(&table.constraints).map_err(|e| SfError::internal(e.to_string()))
}

const TABLE_COLUMNS: &str = "database, schema, name, kind, created_on, owner, comment, columns, altered_on, ddl_on, ddl_by, constraints, settings";

fn settings_json(t: &Table) -> SfResult<String> {
    serde_json::to_string(&t.settings).map_err(|e| SfError::internal(e.to_string()))
}

fn insert_table(conn: &Connection, t: &Table) -> SfResult<()> {
    conn.execute(
        &format!("INSERT INTO tables ({TABLE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"),
        params![
            t.database,
            t.schema,
            t.name,
            t.kind.as_show_kind(),
            t.created_on.as_micros(),
            t.owner,
            t.comment,
            columns_json(t)?,
            t.changed.as_ref().map(|c| c.altered_on.as_micros()),
            t.changed.as_ref().map(|c| c.ddl_on.as_micros()),
            t.changed.as_ref().and_then(|c| c.ddl_by.as_deref()),
            constraints_json(t)?,
            settings_json(t)?
        ],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

type RawObject = (
    (String, Option<String>, Option<String>, String, String),
    Option<String>,
    i64,
    String,
    Option<String>,
    String,
    Option<String>,
);

fn row_object(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawObject> {
    Ok((
        (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
    ))
}

fn object_from_raw(raw: RawObject) -> SfResult<CatalogObject> {
    let (
        (kind, database, schema, name, signature),
        subtype,
        created_on,
        owner,
        comment,
        props,
        definition,
    ) = raw;
    Ok(CatalogObject {
        properties: serde_json::from_str(&props)
            .map_err(|e| SfError::internal(format!("bad properties JSON for {name}: {e}")))?,
        key: ObjectKey {
            kind,
            database,
            schema,
            name,
            signature,
        },
        subtype,
        created_on: Timestamp::from_micros(created_on),
        owner,
        comment,
        definition,
    })
}

fn key_params(k: &ObjectKey) -> [&dyn rusqlite::ToSql; 5] {
    [&k.kind, &k.database, &k.schema, &k.name, &k.signature]
}

fn live_object(conn: &Connection, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
    let raw = conn
        .query_row(
            &format!("SELECT {OBJECT_COLUMNS} FROM objects WHERE {OBJECT_KEY_MATCH} AND dropped_on IS NULL"),
            key_params(key).as_slice(),
            row_object,
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    raw.map(object_from_raw).transpose()
}

fn check_parent(conn: &Connection, key: &ObjectKey) -> SfResult<()> {
    let Some(db) = key.database.as_deref() else {
        return Ok(());
    };
    if !exists(conn, "SELECT 1 FROM databases WHERE name = ?1", &[&db])? {
        return Err(does_not_exist("Database", db));
    }
    if let Some(schema) = key.schema.as_deref()
        && !exists(
            conn,
            "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
            &[&db, &schema],
        )?
    {
        return Err(does_not_exist("Schema", &format!("{db}.{schema}")));
    }
    Ok(())
}

fn insert_object(conn: &Connection, o: &CatalogObject) -> SfResult<()> {
    let props =
        serde_json::to_string(&o.properties).map_err(|e| SfError::internal(e.to_string()))?;
    conn.execute(
        &format!("INSERT INTO objects ({OBJECT_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"),
        params![
            o.key.kind,
            o.key.database,
            o.key.schema,
            o.key.name,
            o.key.signature,
            o.subtype,
            o.created_on.as_micros(),
            o.owner,
            o.comment,
            props,
            o.definition
        ],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// The rows of the grant tables that this version reads and writes: `ROLE` and
/// `USER` are the grantees it knows. It leaves any other row as it is, rather
/// than take it for a grant to a role of that name (`KNOWN_GRANTEES` must list
/// the kinds of [`Grantee`]).
const KNOWN_GRANTEES: &str = "grantee_kind IN ('ROLE', 'USER')";
/// [`KNOWN_GRANTEES`] of the tables for database roles.
const KNOWN_IN_TWIN: &str = "grantee_kind IN ('ROLE', 'USER', 'DATABASE ROLE')";

/// The `grantee_kind` a grantee is stored with.
fn stored_kind(grantee: &Grantee) -> &'static str {
    match grantee {
        Grantee::Role(_) => grant::ROLE,
        Grantee::User(_) => grant::USER,
        Grantee::DatabaseRole { .. } => grant::DATABASE_ROLE,
    }
}

/// Says so once when the file has grants that this version leaves alone.
fn warn_of_unknown_grantees(conn: &Connection) -> SfResult<()> {
    let count: i64 = conn
        .query_row(
            &format!("SELECT count(*) FROM grants WHERE NOT ({KNOWN_GRANTEES})"),
            [],
            |r| r.get(0),
        )
        .map_err(|e| sql_err(&e))?;
    if count > 0 {
        tracing::warn!(
            count,
            "the data directory holds grants to a kind of grantee that this version \
             doesn't know; they are ignored"
        );
    }
    Ok(())
}

/// The grants, or those kept with a `dropped` version of an object.
fn load_grants(conn: &Connection, dropped: Option<Kept>) -> SfResult<Vec<Grant>> {
    let table = dropped.map_or("grants", |d| d.place().0);
    let mut grants = load_from(conn, table, "NULL", KNOWN_GRANTEES, dropped)?;
    grants.extend(load_from(
        conn,
        &database_role_twin(table),
        "grantee_database",
        KNOWN_IN_TWIN,
        dropped,
    )?);
    grants.extend(load_from(
        conn,
        &future_owner_twin(table),
        "NULL",
        KNOWN_GRANTEES,
        dropped,
    )?);
    Ok(grants)
}

/// [`load_grants`] from one table.
fn load_from(
    conn: &Connection,
    table: &str,
    grantee_database: &str,
    known: &str,
    dropped: Option<Kept>,
) -> SfResult<Vec<Grant>> {
    let kept = if dropped.is_some() {
        "dropped = ?1 AND "
    } else {
        ""
    };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT privilege, scope, kind, database, schema, name, signature, grantee_kind, \
             grantee, grant_option, granted_by, created_on, {grantee_database} \
             FROM {table} WHERE {kept}{known} ORDER BY id",
        ))
        .map_err(|e| sql_err(&e))?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(dropped.map(|d| d.place().1)),
            |r| {
                let scope: String = r.get(1)?;
                let key = ObjectKey {
                    kind: r.get(2)?,
                    database: r.get(3)?,
                    schema: r.get(4)?,
                    name: r.get(5)?,
                    signature: r.get(6)?,
                };
                let on = match scope.as_str() {
                    "ACCOUNT" => Securable::Account,
                    "FUTURE" => Securable::Future {
                        kind: key.kind,
                        database: key.database.unwrap_or_default(),
                        schema: key.schema,
                    },
                    _ => Securable::Object(key),
                };
                let grantee_kind: String = r.get(7)?;
                let grantee: String = r.get(8)?;
                Ok(Grant {
                    privilege: r.get(0)?,
                    on,
                    grantee: match grantee_kind.as_str() {
                        grant::USER => Grantee::User(grantee),
                        grant::DATABASE_ROLE => Grantee::DatabaseRole {
                            database: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
                            name: grantee,
                        },
                        _ => Grantee::Role(grantee),
                    },
                    grant_option: r.get(9)?,
                    granted_by: r.get(10)?,
                    created_on: Timestamp::from_micros(r.get(11)?),
                })
            },
        )
        .map_err(|e| sql_err(&e))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| sql_err(&e))
}

/// Changes the list of grants with one of the functions of `grant.rs`, and
/// writes it back when it is not the same afterwards. The list is short, and
/// one code path for every change keeps this store and the memory store alike.
/// It takes a transaction, not a connection, so that a failure half-way
/// through the rewrite loses no grant.
fn change_grants<T>(
    tx: &Transaction<'_>,
    change: impl FnOnce(&mut Vec<Grant>) -> T,
) -> SfResult<T> {
    let before = load_grants(tx, None)?;
    let mut grants = before.clone();
    let out = change(&mut grants);
    if grants == before {
        return Ok(out);
    }
    write_grants(tx, &grants, None)?;
    Ok(out)
}

/// Replaces the grants, or those kept with a `dropped` version of an object.
fn write_grants(tx: &Transaction<'_>, grants: &[Grant], dropped: Option<Kept>) -> SfResult<()> {
    let table = dropped.map_or("grants", |d| d.place().0);
    let twin = database_role_twin(table);
    let owners = future_owner_twin(table);
    // An id of the store itself, so it can be part of the text.
    let (kept, column, version) = match dropped.map(|d| d.place().1) {
        None => (String::new(), "", String::new()),
        Some(id) => (
            format!("dropped = {id} AND "),
            "dropped, ",
            format!("{id}, "),
        ),
    };
    for (table, known) in [
        (table, KNOWN_GRANTEES),
        (twin.as_str(), KNOWN_IN_TWIN),
        (owners.as_str(), KNOWN_GRANTEES),
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE {kept}{known}"), [])
            .map_err(|e| sql_err(&e))?;
    }
    let columns = "privilege, scope, kind, database, schema, name, signature, \
                   grantee_kind, grantee, grant_option, granted_by, created_on";
    let values = "?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12";
    let insert = format!("INSERT INTO {table} ({column}{columns}) VALUES ({version}{values})");
    let insert_twin = format!(
        "INSERT INTO {twin} ({column}{columns}, grantee_database) \
         VALUES ({version}{values}, ?13)"
    );
    let insert_owner = format!(
        "INSERT INTO {owners} ({column}{columns}, grantee_database) VALUES ({version}{values}, NULL)"
    );
    for g in grants {
        let (scope, key) = match &g.on {
            Securable::Account => ("ACCOUNT", grant::account_key("ACCOUNT", "")),
            Securable::Object(key) => ("OBJECT", key.clone()),
            Securable::Future {
                kind,
                database,
                schema,
            } => (
                "FUTURE",
                ObjectKey {
                    database: Some(database.clone()),
                    schema: schema.clone(),
                    ..grant::account_key(kind, "")
                },
            ),
        };
        // In the order of the columns.
        let row = params![
            g.privilege,
            scope,
            key.kind,
            key.database,
            key.schema,
            key.name,
            key.signature,
            stored_kind(&g.grantee),
            g.grantee.name(),
            g.grant_option,
            g.granted_by,
            g.created_on.as_micros()
        ];
        if g.of_a_database_role() {
            let database = match &g.grantee {
                Grantee::DatabaseRole { database, .. } => Some(database),
                Grantee::Role(_) | Grantee::User(_) => None,
            };
            let mut row = row.to_vec();
            row.push(&database);
            tx.execute(&insert_twin, row.as_slice())
        } else if g.of_a_future_owner() {
            tx.execute(&insert_owner, row)
        } else {
            tx.execute(&insert, row)
        }
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// The role, database role or user `key` is gone, or has the name `new` now: it can hold grants on
/// dropped objects.
fn grantee_changed(tx: &Transaction<'_>, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
    if !grant::is_grantee_kind(&key.kind) {
        return Ok(());
    }
    let versions = |table: &str| -> SfResult<Vec<i64>> {
        let (twin, owners) = (database_role_twin(table), future_owner_twin(table));
        tx.prepare(&format!(
            "SELECT dropped FROM {table} UNION SELECT dropped FROM {twin} \
             UNION SELECT dropped FROM {owners}"
        ))
        .and_then(|mut stmt| stmt.query_map([], |r| r.get(0)).and_then(Iterator::collect))
        .map_err(|e| sql_err(&e))
    };
    let kept = versions("dropped_grants")?
        .into_iter()
        .map(Kept::Object)
        .chain(
            versions("dropped_table_grants")?
                .into_iter()
                .map(Kept::Table),
        )
        .chain(
            versions("dropped_container_grants")?
                .into_iter()
                .map(Kept::Container),
        );
    for version in kept {
        let mut grants = load_grants(tx, Some(version))?;
        match new {
            Some(new) => grant::renamed(&mut grants, key, new),
            None => grant::dropped(&mut grants, key),
        }
        write_grants(tx, &grants, Some(version))?;
    }
    Ok(())
}

/// Drops the live version of an object, which keeps the grants on it for `UNDROP`; false
/// if there is none.
fn drop_live(tx: &Transaction<'_>, key: &ObjectKey, at: Timestamp) -> SfResult<bool> {
    let live = format!("SELECT id FROM objects WHERE {OBJECT_KEY_MATCH} AND dropped_on IS NULL");
    let id: Option<i64> = tx
        .query_row(&live, key_params(key).as_slice(), |r| r.get(0))
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some(id) = id else {
        return Ok(false);
    };
    tx.execute(
        "UPDATE objects SET dropped_on = ?2 WHERE id = ?1",
        [id, at.as_micros()],
    )
    .map_err(|e| sql_err(&e))?;
    streams::end(tx, id)?;
    let kept = change_grants(tx, |g| grant::set_aside(g, key))?;
    write_grants(tx, &kept, Some(Kept::Object(id)))?;
    grantee_changed(tx, key, None)?;
    Ok(true)
}

/// Takes a table out and keeps it for `UNDROP`, unless its retention time is
/// 0; false if there is none. The grants on it go with it.
fn set_aside_table(
    tx: &Transaction<'_>,
    server: &server::Server,
    name: [&str; 3],
    at: Timestamp,
) -> SfResult<bool> {
    let [database, schema, table] = name;
    let place = "database = ?1 AND schema = ?2 AND name = ?3";
    let found: Option<Option<String>> = tx
        .query_row(
            &format!("SELECT settings FROM tables WHERE {place}"),
            name,
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let kept = change_grants(tx, |g| {
        grant::set_aside(g, &grant::table_key(database, schema, table))
    })?;
    let Some(settings) = found else {
        return Ok(false);
    };
    let settings = settings
        .and_then(|json| serde_json::from_str::<crate::TableSettings>(&json).ok())
        .unwrap_or_default();
    // What a table without a value of its own has.
    let inherited: Option<u32> = tx
        .query_row(
            "SELECT coalesce(s.retention_days, d.retention_days) FROM schemas s \
             JOIN databases d ON d.name = s.database WHERE s.database = ?1 AND s.name = ?2",
            [database, schema],
            |r| r.get(0),
        )
        .map_err(|e| sql_err(&e))?;
    if settings.retention_days.or(inherited.map(u64::from)) == Some(0) {
        history::set_aside(tx, server, (database, schema, table), None)?;
    } else {
        tx.execute(
            &format!(
                "INSERT INTO dropped_tables (dropped_on, {TABLE_COLUMNS}) \
                 SELECT ?4, {TABLE_COLUMNS} FROM tables WHERE {place}"
            ),
            params![database, schema, table, at.as_micros()],
        )
        .map_err(|e| sql_err(&e))?;
        let id = tx.last_insert_rowid();
        for (from, to, columns) in [
            ("partitions", "dropped_partitions", PARTITION_COLUMNS),
            ("loads", "dropped_loads", LOAD_COLUMNS),
        ] {
            tx.execute(
                &format!(
                    "INSERT INTO {to} (dropped, {columns}) SELECT {id}, {columns} FROM {from} \
                     WHERE database = ?1 AND schema = ?2 AND tbl = ?3 ORDER BY id"
                ),
                name,
            )
            .map_err(|e| sql_err(&e))?;
        }
        write_grants(tx, &kept, Some(Kept::Table(id)))?;
        streams::set_aside(tx, (database, schema, table), id)?;
        history::set_aside(tx, server, (database, schema, table), Some(id))?;
    }
    tx.execute(&format!("DELETE FROM tables WHERE {place}"), name)
        .map_err(|e| sql_err(&e))?;
    Ok(true)
}

/// The kept version of a table that was dropped last and whose days aren't over, and when
/// that was.
fn last_dropped(conn: &Connection, name: [&str; 3]) -> SfResult<Option<(i64, Timestamp)>> {
    let sql = format!(
        "SELECT {TABLE_COLUMNS}, id AS found, dropped_on AS gone FROM dropped_tables \
         WHERE database = ?1 AND schema = ?2 AND name = ?3 ORDER BY id DESC"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| sql_err(&e))?;
    let rows = stmt.query_map(name, |r| {
        let gone = Timestamp::from_micros(r.get("gone")?);
        Ok((r.get("found")?, gone, row_table(r)?))
    });
    let (database, schema) = (read_database(conn, name[0])?, read_schema(conn, name)?);
    for row in rows.map_err(|e| sql_err(&e))? {
        let (id, gone, raw) = row.map_err(|e| sql_err(&e))?;
        let table = table_from_raw(raw)?;
        let days = retention::of_table_in(database.as_ref(), schema.as_ref(), &table);
        if !retention::is_over(gone, days) {
            return Ok(Some((id, gone)));
        }
    }
    Ok(None)
}

fn read_database(conn: &Connection, name: &str) -> SfResult<Option<Database>> {
    conn.query_row(
        "SELECT name, created_on, owner, comment, transient, retention_days FROM databases WHERE name = ?1",
        [name],
        row_database,
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// The schema that the first two of `name` say.
fn read_schema(conn: &Connection, [database, name, ..]: [&str; 3]) -> SfResult<Option<Schema>> {
    conn.query_row(
        "SELECT database, name, created_on, owner, comment, transient, retention_days FROM schemas WHERE database = ?1 AND name = ?2",
        [database, name],
        row_schema,
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// The partitions that `from` selects, in the order they were added.
fn read_partitions(
    conn: &Connection,
    from: &str,
    args: impl rusqlite::Params,
) -> SfResult<Vec<PartitionMeta>> {
    let mut stmt = conn
        .prepare(&format!("SELECT {PARTITION_COLUMNS} {from} ORDER BY id"))
        .map_err(|e| sql_err(&e))?;
    let raws: Vec<RawPartition> = stmt
        .query_map(args, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .and_then(Iterator::collect)
        .map_err(|e| sql_err(&e))?;
    raws.into_iter().map(partition).collect()
}

/// The [`PARTITION_COLUMNS`] of a row.
type RawPartition = (String, i64, i64, i64, String);

fn partition((path, rows, bytes, created, columns): RawPartition) -> SfResult<PartitionMeta> {
    let columns: Vec<ColumnStats> = serde_json::from_str(&columns)
        .map_err(|e| SfError::internal(format!("bad partition stats JSON: {e}")))?;
    Ok(PartitionMeta {
        path,
        row_count: u64::try_from(rows).unwrap_or_default(),
        bytes: u64::try_from(bytes).unwrap_or_default(),
        created_on: Timestamp::from_micros(created),
        columns,
    })
}

/// The load history that `from` selects, in the order it was recorded.
fn read_loads(
    conn: &Connection,
    from: &str,
    args: impl rusqlite::Params,
) -> SfResult<Vec<LoadedFile>> {
    let mut stmt = conn
        .prepare(&format!("SELECT {LOAD_COLUMNS} {from} ORDER BY id"))
        .map_err(|e| sql_err(&e))?;
    stmt.query_map(args, |r| {
        Ok(LoadedFile {
            file: r.get(0)?,
            md5: r.get(1)?,
            rows: u64::try_from(r.get::<_, i64>(2)?).unwrap_or_default(),
            loaded_on: Timestamp::from_micros(r.get(3)?),
        })
    })
    .and_then(Iterator::collect)
    .map_err(|e| sql_err(&e))
}

/// Takes a database, or one schema of it, out of sight for `UNDROP`, with
/// everything in it and the grants on it and on that. False if there is none.
fn hide(tx: &Transaction<'_>, database: &str, schema: Option<&str>) -> SfResult<bool> {
    let found = match schema {
        None => exists(tx, "SELECT 1 FROM databases WHERE name = ?1", &[&database])?,
        Some(name) => exists(
            tx,
            "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
            &[&database, &name],
        )?,
    };
    if !found {
        return Ok(false);
    }
    let name = schema.unwrap_or(database);
    tx.execute(
        "INSERT INTO dropped_containers (database, schema, name) VALUES (?1, ?2, ?3)",
        params![database, schema, name],
    )
    .map_err(|e| sql_err(&e))?;
    let id = tx.last_insert_rowid();
    if let Some(author) = Author::current() {
        tx.execute(
            "INSERT INTO dropped_container_times (container, dropped_on) VALUES (?1, ?2)",
            [id, author.clock.now().as_micros()],
        )
        .map_err(|e| sql_err(&e))?;
    }
    // With a part that can't be guessed: a quoted name can hold any character.
    let random: String = tx
        .query_row("SELECT hex(randomblob(16))", [], |r| r.get(0))
        .map_err(|e| sql_err(&e))?;
    let hidden = format!("{HIDDEN}{id}-{random}");
    match schema {
        None => rename_database(tx, database, &hidden)?,
        Some(name) => rename_schema(tx, database, name, &hidden)?,
    }
    tx.execute(
        &format!(
            "UPDATE dropped_containers SET {} = ?1 WHERE id = ?2",
            if schema.is_none() {
                "database"
            } else {
                "schema"
            }
        ),
        params![hidden, id],
    )
    .map_err(|e| sql_err(&e))?;
    let kept = change_grants(tx, |g| grant::set_aside_container(g, database, schema))?;
    write_grants(tx, &kept, Some(Kept::Container(id)))?;
    Ok(true)
}

/// Puts back the database, or the schema of it, that [`hide`] took last under
/// this name and whose days aren't over.
fn restore(tx: &Transaction<'_>, database: &str, schema: Option<&str>) -> SfResult<()> {
    let name = schema.unwrap_or(database);
    // For a schema, `database` of the kept one is the one it is in; for a
    // database it is the hidden name.
    let mut stmt = tx
        .prepare(
            "SELECT id, coalesce(schema, database), dropped_on FROM dropped_containers \
             LEFT JOIN dropped_container_times ON container = id \
             WHERE name = ?2 AND (schema IS NULL) = ?3 AND (?3 OR database = ?1) \
             ORDER BY id DESC",
        )
        .map_err(|e| sql_err(&e))?;
    let kept: Vec<(i64, String, Option<i64>)> = stmt
        .query_map(params![database, name, schema.is_none()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .and_then(Iterator::collect)
        .map_err(|e| sql_err(&e))?;
    let mut found = None;
    for (id, hidden, gone) in kept {
        let days = if schema.is_none() {
            read_database(tx, &hidden)?.map_or(0, |database| retention::of_database(&database))
        } else {
            let above = read_database(tx, database)?;
            read_schema(tx, [database, &hidden, ""])?
                .map_or(0, |schema| retention::of_schema(above.as_ref(), &schema))
        };
        if !gone.is_some_and(|on| retention::is_over(Timestamp::from_micros(on), days)) {
            found = Some((id, hidden));
            break;
        }
    }
    let kind = if schema.is_none() {
        "Database"
    } else {
        "Schema"
    };
    let (id, hidden) = found.ok_or_else(|| not_to_restore(kind, name))?;
    match schema {
        None => rename_database(tx, &hidden, database)?,
        Some(name) => rename_schema(tx, database, &hidden, name)?,
    }
    let kept = load_grants(tx, Some(Kept::Container(id)))?;
    change_grants(tx, |g| {
        grant::dropped_container(g, database, schema);
        grant::add_all(g, kept);
    })?;
    tx.execute("DELETE FROM dropped_containers WHERE id = ?1", [id])
        .map_err(|e| sql_err(&e))?;
    Ok(())
}

fn rename_database(tx: &Transaction<'_>, from: &str, to: &str) -> SfResult<()> {
    // The rows that refer to each other are renamed one table at a time.
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")
        .map_err(|e| sql_err(&e))?;
    for (table, column) in [
        ("databases", "name"),
        ("schemas", "database"),
        ("tables", "database"),
        ("dropped_tables", "database"),
        ("objects", "database"),
        ("dropped_containers", "database"),
    ] {
        tx.execute(
            &format!("UPDATE {table} SET {column} = ?2 WHERE {column} = ?1"),
            [from, to],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

fn rename_schema(tx: &Transaction<'_>, database: &str, from: &str, to: &str) -> SfResult<()> {
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")
        .map_err(|e| sql_err(&e))?;
    for (table, column) in [
        ("schemas", "name"),
        ("tables", "schema"),
        ("dropped_tables", "schema"),
        ("objects", "schema"),
    ] {
        tx.execute(
            &format!("UPDATE {table} SET {column} = ?3 WHERE database = ?1 AND {column} = ?2"),
            [database, from, to],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// What the log has of a change from one list of partitions to another, unless they
/// are the same.
fn entry_of(before: &[PartitionMeta], after: &[PartitionMeta]) -> Option<history::Entry> {
    let (added, removed) = crate::history::difference(before, after);
    (!added.is_empty() || !removed.is_empty()).then(|| history::Entry {
        added,
        removed,
        ..history::Entry::default()
    })
}

/// Amends the kept version `id` of a table.
fn amend_kept(
    tx: &Transaction<'_>,
    server: &server::Server,
    id: i64,
    amend: &mut dyn FnMut(&mut DroppedVersion),
) -> SfResult<bool> {
    let raw = tx
        .query_row(
            &format!("SELECT {TABLE_COLUMNS} FROM dropped_tables WHERE id = ?1"),
            [id],
            row_table,
        )
        .map_err(|e| sql_err(&e))?;
    let mut version = DroppedVersion {
        table: table_from_raw(raw)?,
        partitions: read_partitions(tx, "FROM dropped_partitions WHERE dropped = ?1", [id])?,
        loads: read_loads(tx, "FROM dropped_loads WHERE dropped = ?1", [id])?,
    };
    let before = version.partitions.clone();
    amend(&mut version);
    if let Some(entry) = entry_of(&before, &version.partitions) {
        history::log_kept(tx, server, id, &entry)?;
    }
    // Only what a statement's writes change: the sequences of identity
    // columns, the partitions and the load history.
    tx.execute(
        "UPDATE dropped_tables SET columns = ?1 WHERE id = ?2",
        params![columns_json(&version.table)?, id],
    )
    .map_err(|e| sql_err(&e))?;
    for table in ["dropped_partitions", "dropped_loads"] {
        tx.execute(&format!("DELETE FROM {table} WHERE dropped = ?1"), [id])
            .map_err(|e| sql_err(&e))?;
    }
    for p in version.partitions {
        let columns =
            serde_json::to_string(&p.columns).map_err(|e| SfError::internal(e.to_string()))?;
        tx.execute(
            &format!(
                "INSERT INTO dropped_partitions (dropped, {PARTITION_COLUMNS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ),
            params![
                id,
                p.path,
                i64::try_from(p.row_count).unwrap_or(i64::MAX),
                i64::try_from(p.bytes).unwrap_or(i64::MAX),
                p.created_on.as_micros(),
                columns
            ],
        )
        .map_err(|e| sql_err(&e))?;
    }
    for f in version.loads {
        tx.execute(
            &format!(
                "INSERT INTO dropped_loads (dropped, {LOAD_COLUMNS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5)"
            ),
            params![
                id,
                f.file,
                f.md5,
                i64::try_from(f.rows).unwrap_or(i64::MAX),
                f.loaded_on.as_micros()
            ],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(true)
}

/// Amends the table of a hidden schema or database that was made at
/// `created_on`, if there is one.
fn amend_hidden(
    tx: &Transaction<'_>,
    server: &server::Server,
    name: &str,
    created_on: Timestamp,
    amend: &mut dyn FnMut(&mut DroppedVersion),
) -> SfResult<bool> {
    let found: Option<(String, String, String)> = tx
        .query_row(
            "SELECT database, schema, name FROM tables WHERE created_on = ?1 \
             AND (substr(database, 1, 1) = char(1) OR substr(schema, 1, 1) = char(1)) \
             ORDER BY (name = ?2) DESC LIMIT 1",
            params![created_on.as_micros(), name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some((database, schema, name)) = found else {
        return Ok(false);
    };
    let place = "database = ?1 AND schema = ?2 AND name = ?3";
    let of = "database = ?1 AND schema = ?2 AND tbl = ?3";
    let at = [&*database, &*schema, &*name];
    let raw = tx
        .query_row(
            &format!("SELECT {TABLE_COLUMNS} FROM tables WHERE {place}"),
            at,
            row_table,
        )
        .map_err(|e| sql_err(&e))?;
    let mut version = DroppedVersion {
        table: table_from_raw(raw)?,
        partitions: read_partitions(tx, &format!("FROM partitions WHERE {of}"), at)?,
        loads: read_loads(tx, &format!("FROM loads WHERE {of}"), at)?,
    };
    let before = version.partitions.clone();
    amend(&mut version);
    let count = streams::Count::of(tx, (&database, &schema, &name))?;
    tx.execute(
        &format!("UPDATE tables SET columns = ?4 WHERE {place}"),
        params![database, schema, name, columns_json(&version.table)?],
    )
    .map_err(|e| sql_err(&e))?;
    count.put_back(tx)?;
    for table in ["partitions", "loads"] {
        tx.execute(&format!("DELETE FROM {table} WHERE {of}"), at)
            .map_err(|e| sql_err(&e))?;
    }
    insert_partitions(tx, (&database, &schema, &name), &version.partitions)?;
    if let Some(entry) = entry_of(&before, &version.partitions) {
        history::log_hidden(tx, server, (&database, &schema, &name), &entry)?;
    }
    insert_loads(tx, (&database, &schema, &name), version.loads)?;
    Ok(true)
}

/// Gives one object of any kind a new owner and returns the old one, or `None`
/// if the object does not exist.
fn set_owner(tx: &Transaction<'_>, key: &ObjectKey, owner: &str) -> SfResult<Option<String>> {
    let live = format!("{OBJECT_KEY_MATCH} AND dropped_on IS NULL");
    let (table, place, mut args): (&str, &str, Vec<&dyn rusqlite::ToSql>) = match key.kind.as_str()
    {
        grant::DATABASE => ("databases", "name = ?1", vec![&key.name]),
        grant::SCHEMA => (
            "schemas",
            "database = ?1 AND name = ?2",
            vec![&key.database, &key.name],
        ),
        grant::TABLE => (
            "tables",
            "database = ?1 AND schema = ?2 AND name = ?3",
            vec![&key.database, &key.schema, &key.name],
        ),
        _ => ("objects", &live, key_params(key).to_vec()),
    };
    let old = tx
        .query_row(
            &format!("SELECT owner FROM {table} WHERE {place}"),
            args.as_slice(),
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    args.push(&owner);
    tx.execute(
        &format!("UPDATE {table} SET owner = ?{} WHERE {place}", args.len()),
        args.as_slice(),
    )
    .map_err(|e| sql_err(&e))?;
    Ok(old)
}

/// Everything `from` owns goes to `to`, dropped objects included.
fn reassign_all(tx: &Transaction<'_>, from: &str, to: &str) -> SfResult<()> {
    for table in [
        "databases",
        "schemas",
        "tables",
        "dropped_tables",
        "objects",
    ] {
        tx.execute(
            &format!("UPDATE {table} SET owner = ?2 WHERE owner = ?1"),
            [from, to],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

impl MetadataStore for SqliteStore {
    fn keeps_all_or_nothing(&self) -> bool {
        true
    }

    fn atomically(&self, work: &mut dyn FnMut() -> SfResult<()>) -> SfResult<()> {
        let mut owner = self.free()?;
        if owner.is_some() {
            // Inside one already: the outer one keeps or drops all.
            drop(owner);
            return work();
        }
        self.conn
            .lock()
            .map_err(|_| poisoned())?
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| sql_err(&e))?;
        *owner = Some(thread::current().id());
        drop(owner);
        let _alone = Alone(self);
        let last = history::last(&*self.conn()?)?.version;
        let last = i64::try_from(last).unwrap_or(i64::MAX);
        self.joint_from.store(last, Ordering::Relaxed);
        let held = self.held()?.clone();
        let done = work().and_then(|()| {
            self.conn()?
                .execute_batch("COMMIT")
                .map_err(|e| sql_err(&e))
        });
        if done.is_err() {
            *self.held()? = held;
        }
        done
    }

    fn rewrite_object_texts(&self, change: &mut TextChange<'_>) -> SfResult<Option<SfError>> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let mut changed = Vec::new();
        {
            let mut read = tx
                .prepare("SELECT id, kind, properties, definition FROM objects")
                .map_err(|e| sql_err(&e))?;
            let mut rows = read.query([]).map_err(|e| sql_err(&e))?;
            while let Some(row) = rows.next().map_err(|e| sql_err(&e))? {
                let id: i64 = row.get(0).map_err(|e| sql_err(&e))?;
                let kind: String = row.get(1).map_err(|e| sql_err(&e))?;
                let written: String = row.get(2).map_err(|e| sql_err(&e))?;
                let mut definition: Option<String> = row.get(3).map_err(|e| sql_err(&e))?;
                let read = serde_json::from_str(&written).ok();
                let readable = read.is_some();
                let mut properties = read.unwrap_or_default();
                if change(&kind, &mut properties, &mut definition) {
                    // What can't be read stays as it is.
                    let properties = if readable {
                        serde_json::to_string(&properties)
                            .map_err(|e| SfError::internal(e.to_string()))?
                    } else {
                        written
                    };
                    changed.push((id, properties, definition));
                }
            }
        }
        for (id, properties, definition) in &changed {
            tx.execute(
                "UPDATE objects SET properties = ?1, definition = ?2 WHERE id = ?3",
                rusqlite::params![properties, definition, id],
            )
            .map_err(|e| sql_err(&e))?;
        }
        tx.commit().map_err(|e| sql_err(&e))?;
        // SQLite leaves old values in the pages it frees, also those of objects
        // that were replaced or removed before, or by an older version that used
        // the file in between; `VACUUM` writes the file anew, each time.
        Ok(conn.execute_batch("VACUUM").err().map(|e| sql_err(&e)))
    }

    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let found = exists(&tx, "SELECT 1 FROM databases WHERE name = ?1", &[&db.name])?;
        let outcome = decide(found, mode, &db.name)?;
        match outcome {
            Some(Created::AlreadyExisted) => return Ok(Created::AlreadyExisted),
            Some(Created::Replaced) => {
                hide(&tx, &db.name, None)?;
            }
            _ => {}
        }
        // What was granted on the name before there was anything goes.
        change_grants(&tx, |g| grant::dropped_container(g, &db.name, None))?;
        tx.execute(
            "INSERT INTO databases (name, created_on, owner, comment, transient, retention_days) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                db.name,
                db.created_on.as_micros(),
                db.owner,
                db.comment,
                db.transient,
                stored_days(db.retention_days)
            ],
        )
        .map_err(|e| sql_err(&e))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_database(&self, name: &str) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let existed = hide(&tx, name, None)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(existed)
    }

    fn undrop_database(&self, name: &str) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if exists(&tx, "SELECT 1 FROM databases WHERE name = ?1", &[&name])? {
            return Err(already_exists(name));
        }
        restore(&tx, name, None)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn undrop_schema(&self, database: &str, name: &str) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if !exists(&tx, "SELECT 1 FROM databases WHERE name = ?1", &[&database])? {
            return Err(does_not_exist("Database", database));
        }
        if exists(
            &tx,
            "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
            &[&database, &name],
        )? {
            return Err(already_exists(name));
        }
        restore(&tx, database, Some(name))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn database(&self, name: &str) -> SfResult<Option<Database>> {
        read_database(&*self.conn()?, name)
    }

    fn databases(&self) -> SfResult<Vec<Database>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT name, created_on, owner, comment, transient, retention_days FROM databases \
                 WHERE substr(name, 1, 1) <> char(1) ORDER BY name",
            )
            .map_err(|e| sql_err(&e))?;
        stmt.query_map([], row_database)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))
    }

    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if !exists(
            &tx,
            "SELECT 1 FROM databases WHERE name = ?1",
            &[&schema.database],
        )? {
            return Err(does_not_exist("Database", &schema.database));
        }
        let found = exists(
            &tx,
            "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
            &[&schema.database, &schema.name],
        )?;
        let outcome = decide(found, mode, &format!("{}.{}", schema.database, schema.name))?;
        match outcome {
            Some(Created::AlreadyExisted) => return Ok(Created::AlreadyExisted),
            Some(Created::Replaced) => {
                hide(&tx, &schema.database, Some(&schema.name))?;
            }
            _ => {}
        }
        change_grants(&tx, |g| {
            grant::dropped_container(g, &schema.database, Some(&schema.name));
            let key = grant::schema_key(&schema.database, &schema.name);
            grant::created(g, &key, schema.created_on);
        })?;
        tx.execute(
            "INSERT INTO schemas (database, name, created_on, owner, comment, transient, retention_days) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                schema.database,
                schema.name,
                schema.created_on.as_micros(),
                schema.owner,
                schema.comment,
                schema.transient,
                stored_days(schema.retention_days)
            ],
        )
        .map_err(|e| sql_err(&e))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(outcome.unwrap_or(Created::New))
    }

    fn set_comment(&self, database: &str, schema: Option<&str>, comment: &str) -> SfResult<bool> {
        let conn = self.conn()?;
        let changed = match schema {
            Some(schema) => conn.execute(
                "UPDATE schemas SET comment = ?3 WHERE database = ?1 AND name = ?2",
                params![database, schema, comment],
            ),
            None => conn.execute(
                "UPDATE databases SET comment = ?2 WHERE name = ?1",
                params![database, comment],
            ),
        };
        Ok(changed.map_err(|e| sql_err(&e))? > 0)
    }

    fn set_retention(
        &self,
        database: &str,
        schema: Option<&str>,
        days: Option<u64>,
    ) -> SfResult<bool> {
        let conn = self.conn()?;
        let changed = match schema {
            Some(schema) => conn.execute(
                "UPDATE schemas SET retention_days = ?3 WHERE database = ?1 AND name = ?2",
                params![database, schema, stored_days(days)],
            ),
            None => conn.execute(
                "UPDATE databases SET retention_days = ?2 WHERE name = ?1",
                params![database, stored_days(days)],
            ),
        };
        Ok(changed.map_err(|e| sql_err(&e))? > 0)
    }

    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let existed = hide(&tx, database, Some(name))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(existed)
    }

    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>> {
        read_schema(&*self.conn()?, [database, name, ""])
    }

    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT database, name, created_on, owner, comment, transient, retention_days FROM schemas \
                 WHERE (?1 IS NULL OR database = ?1) AND substr(database, 1, 1) <> char(1) \
                 AND substr(name, 1, 1) <> char(1) ORDER BY database, name",
            )
            .map_err(|e| sql_err(&e))?;
        stmt.query_map([database], row_schema)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))
    }

    fn create_table(&self, mut table: Table, mode: CreateMode) -> SfResult<Created> {
        table.assign_column_ids();
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if !exists(
            &tx,
            "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
            &[&table.database, &table.schema],
        )? {
            return Err(does_not_exist(
                "Schema",
                &format!("{}.{}", table.database, table.schema),
            ));
        }
        let found = exists(
            &tx,
            "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
            &[&table.database, &table.schema, &table.name],
        )?;
        let outcome = decide(found, mode, &table.name)?;
        if outcome == Some(Created::AlreadyExisted) {
            return Ok(Created::AlreadyExisted);
        }
        let mut held = self.held()?;
        let rest = streams::flush_made(&tx, &self.server, table.created_on, &held)?;
        if outcome == Some(Created::Replaced) {
            let name = [&*table.database, &*table.schema, &*table.name];
            set_aside_table(&tx, &self.server, name, table.created_on)?;
        }
        let key = grant::table_key(&table.database, &table.schema, &table.name);
        if let Some(owner) = grant::future_owner(&load_grants(&tx, None)?, &key) {
            table.owner = owner;
        }
        insert_table(&tx, &table)?;
        history::made(&tx, (&table.database, &table.schema, &table.name))?;
        change_grants(&tx, |g| grant::created(g, &key, table.created_on))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        if let Some(rest) = rest {
            *held = rest;
        }
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_table(
        &self,
        database: &str,
        schema: &str,
        name: &str,
        at: Timestamp,
    ) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let existed = set_aside_table(&tx, &self.server, [database, schema, name], at)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(existed)
    }

    fn dropped_on(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Timestamp>> {
        let conn = self.conn()?;
        Ok(last_dropped(&conn, [database, schema, name])?.map(|(_, at)| at))
    }

    fn amend_dropped(
        &self,
        (database, schema, name): (&str, &str, &str),
        created_on: Timestamp,
        amend: &mut dyn FnMut(&mut DroppedVersion),
    ) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        // The kept version of a table, or else a table that is out of sight
        // with its schema or database.
        let kept: Option<i64> = tx
            .query_row(
                "SELECT id FROM dropped_tables WHERE created_on = ?1 \
                 ORDER BY (database = ?2 AND schema = ?3 AND name = ?4) DESC, id DESC LIMIT 1",
                params![created_on.as_micros(), database, schema, name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| sql_err(&e))?;
        let found = match kept {
            Some(id) => amend_kept(&tx, &self.server, id, amend)?,
            None => amend_hidden(&tx, &self.server, name, created_on, amend)?,
        };
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(found)
    }

    fn undrop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if !exists(
            &tx,
            "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
            &[&database, &schema],
        )? {
            return Err(does_not_exist("Schema", &format!("{database}.{schema}")));
        }
        if require_table(&tx, (database, schema, name)).is_ok() {
            return Err(already_exists(name));
        }
        let (id, _) = last_dropped(&tx, [database, schema, name])?
            .ok_or_else(|| not_to_restore("Table", name))?;
        // Ids of the store itself, so they can be part of the text.
        tx.execute_batch(&format!(
            "INSERT INTO tables ({TABLE_COLUMNS}) \
                 SELECT {TABLE_COLUMNS} FROM dropped_tables WHERE id = {id};"
        ))
        .map_err(|e| sql_err(&e))?;
        for (to, from, columns) in [
            ("partitions", "dropped_partitions", PARTITION_COLUMNS),
            ("loads", "dropped_loads", LOAD_COLUMNS),
        ] {
            tx.execute(
                &format!(
                    "INSERT INTO {to} (database, schema, tbl, {columns}) \
                     SELECT ?1, ?2, ?3, {columns} FROM {from} WHERE dropped = {id} ORDER BY id"
                ),
                [database, schema, name],
            )
            .map_err(|e| sql_err(&e))?;
        }
        let kept = load_grants(&tx, Some(Kept::Table(id)))?;
        change_grants(&tx, |g| {
            grant::restored(g, &grant::table_key(database, schema, name), kept);
        })?;
        streams::restore(&tx, (database, schema, name), id)?;
        history::restore(&tx, &self.server, (database, schema, name), id)?;
        tx.execute("DELETE FROM dropped_tables WHERE id = ?1", [id])
            .map_err(|e| sql_err(&e))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        let table = self.listed_table(database, schema, name)?;
        if let Some(table) = &table {
            table.check_types()?;
        }
        Ok(table)
    }

    fn listed_table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
        let raw = self
            .conn()?
            .query_row(
                &format!(
                    "SELECT {TABLE_COLUMNS} FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3"
                ),
                [database, schema, name],
                row_table,
            )
            .optional()
            .map_err(|e| sql_err(&e))?;
        raw.map(table_from_raw).transpose()
    }

    fn tables(&self, database: Option<&str>, schema: Option<&str>) -> SfResult<Vec<Table>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {TABLE_COLUMNS} FROM tables \
                 WHERE (?1 IS NULL OR database = ?1) AND (?2 IS NULL OR schema = ?2) \
                 AND substr(database, 1, 1) <> char(1) AND substr(schema, 1, 1) <> char(1) \
                 ORDER BY database, schema, name"
            ))
            .map_err(|e| sql_err(&e))?;
        let raws: Vec<RawTable> = stmt
            .query_map(params![database, schema], row_table)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))?;
        raws.into_iter().map(table_from_raw).collect()
    }

    fn table_versions(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<TableVersion>> {
        let conn = self.conn()?;
        // One read: another server can drop or restore a table in between.
        let tx = conn.unchecked_transaction().map_err(|e| sql_err(&e))?;
        let select = |from: &str, id: &str, dropped_on: &str| {
            format!(
                "SELECT {TABLE_COLUMNS}, {id} AS version, {dropped_on} AS dropped_at FROM {from} \
                 WHERE (?1 IS NULL OR database = ?1) AND (?2 IS NULL OR schema = ?2) \
                 AND substr(database, 1, 1) <> char(1) AND substr(schema, 1, 1) <> char(1)"
            )
        };
        let raws: Vec<(RawTable, Option<i64>, Option<i64>)> = tx
            .prepare(&format!(
                "SELECT * FROM ({} UNION ALL {}) \
                 ORDER BY database, schema, name, version IS NULL, version",
                select("dropped_tables", "id", "dropped_on"),
                select("tables", "NULL", "NULL"),
            ))
            .and_then(|mut stmt| {
                stmt.query_map(params![database, schema], |r| {
                    Ok((row_table(r)?, r.get("version")?, r.get("dropped_at")?))
                })
                .and_then(Iterator::collect)
            })
            .map_err(|e| sql_err(&e))?;
        raws.into_iter()
            .map(|(raw, kept, at)| {
                let table = table_from_raw(raw)?;
                let partitions = match kept {
                    Some(id) => {
                        let from = "FROM dropped_partitions WHERE dropped = ?1";
                        read_partitions(&tx, from, [id])?
                    }
                    None => read_partitions(
                        &tx,
                        "FROM partitions WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
                        [&table.database, &table.schema, &table.name],
                    )?,
                };
                Ok(TableVersion {
                    table,
                    dropped_on: at.map(Timestamp::from_micros),
                    partitions,
                })
            })
            .collect()
    }

    fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        for from in ["tables", "dropped_tables"] {
            // Each row with its place, which a name is not among dropped ones.
            let raws: Vec<(RawTable, i64)> = tx
                .prepare(&format!("SELECT {TABLE_COLUMNS}, rowid FROM {from}"))
                .and_then(|mut stmt| {
                    stmt.query_map([], |r| Ok((row_table(r)?, r.get(13)?)))
                        .and_then(Iterator::collect)
                })
                .map_err(|e| sql_err(&e))?;
            for (raw, row) in raws {
                let mut table = table_from_raw(raw)?;
                let mut changed = false;
                for column in &mut table.columns {
                    if column.default.as_deref() == Some(old) {
                        column.default = Some(new.to_string());
                        changed = true;
                    }
                }
                if changed {
                    let name = (&*table.database, &*table.schema, &*table.name);
                    let count = streams::Count::of(&tx, name)?;
                    tx.execute(
                        &format!("UPDATE {from} SET columns = ?1 WHERE rowid = ?2"),
                        params![columns_json(&table)?, row],
                    )
                    .map_err(|e| sql_err(&e))?;
                    count.put_back(&tx)?;
                }
            }
        }
        history::replace_defaults(&tx, old, new)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let raws: Vec<RawTable> = tx
            .prepare(&format!("SELECT {TABLE_COLUMNS} FROM tables"))
            .and_then(|mut stmt| stmt.query_map([], row_table).and_then(Iterator::collect))
            .map_err(|e| sql_err(&e))?;
        for raw in raws {
            let mut table = table_from_raw(raw)?;
            if follow(&mut table.constraints, renamed) {
                tx.execute(
                    "UPDATE tables SET constraints = ?1 \
                     WHERE database = ?2 AND schema = ?3 AND name = ?4",
                    params![
                        constraints_json(&table)?,
                        table.database,
                        table.schema,
                        table.name
                    ],
                )
                .map_err(|e| sql_err(&e))?;
            }
        }
        history::follow_renamed(&tx, renamed)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn touch_table(&self, table: (&str, &str, &str), at: Timestamp) -> SfResult<()> {
        let (db, sc, name) = table;
        self.conn()?
            .execute(
                "UPDATE tables SET altered_on = max(altered_on, ?4) WHERE database = ?1 AND schema = ?2 \
                 AND name = ?3 AND altered_on IS NOT NULL",
                params![db, sc, name, at.as_micros()],
            )
            .map_err(|e| sql_err(&e))?;
        Ok(())
    }

    fn update_table(&self, old: (&str, &str, &str), mut table: Table) -> SfResult<()> {
        table.assign_column_ids();
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let (db, sc, name) = old;
        let before = tx
            .query_row(
                &format!(
                    "SELECT {TABLE_COLUMNS} FROM tables \
                     WHERE database = ?1 AND schema = ?2 AND name = ?3"
                ),
                [db, sc, name],
                row_table,
            )
            .optional()
            .map_err(|e| sql_err(&e))?
            .ok_or_else(|| does_not_exist("Table", name))?;
        let before = Definition::of(&table_from_raw(before)?);
        let renamed = (
            table.database.as_str(),
            table.schema.as_str(),
            table.name.as_str(),
        ) != old;
        if renamed {
            if !exists(
                &tx,
                "SELECT 1 FROM schemas WHERE database = ?1 AND name = ?2",
                &[&table.database, &table.schema],
            )? {
                return Err(does_not_exist(
                    "Schema",
                    &format!("{}.{}", table.database, table.schema),
                ));
            }
            if exists(
                &tx,
                "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
                &[&table.database, &table.schema, &table.name],
            )? {
                return Err(already_exists(&table.name));
            }
        }
        let count = streams::Count::of(&tx, old)?;
        // UPDATE (not delete + insert) so the partitions' foreign key follows
        // the table instead of cascading a delete.
        tx.execute(
            "UPDATE tables SET database = ?1, schema = ?2, name = ?3, kind = ?4, created_on = ?5, \
             owner = ?6, comment = ?7, columns = ?8, altered_on = max(?12, ifnull(altered_on, ?12)), ddl_on = ?13, ddl_by = ?14, constraints = ?15, settings = ?16 \
             WHERE database = ?9 AND schema = ?10 AND name = ?11",
            params![
                table.database,
                table.schema,
                table.name,
                table.kind.as_show_kind(),
                table.created_on.as_micros(),
                table.owner,
                table.comment,
                columns_json(&table)?,
                db,
                sc,
                name,
                table.changed.as_ref().map(|c| c.altered_on.as_micros()),
                table.changed.as_ref().map(|c| c.ddl_on.as_micros()),
                table.changed.as_ref().and_then(|c| c.ddl_by.as_deref()),
                constraints_json(&table)?,
                settings_json(&table)?
            ],
        )
        .map_err(|e| sql_err(&e))?;
        count.put_back(&tx)?;
        if before.differs(&table) {
            let entry = history::Entry {
                before: Some(before),
                ..history::Entry::default()
            };
            let now = (&*table.database, &*table.schema, &*table.name);
            history::log(&tx, &self.server, now, &entry)?;
        }
        if renamed {
            change_grants(&tx, |g| {
                let new = grant::table_key(&table.database, &table.schema, &table.name);
                grant::renamed(g, &grant::table_key(db, sc, name), &new);
            })?;
        }
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn create_object(&self, object: CatalogObject, mode: CreateMode) -> SfResult<Created> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        check_parent(&tx, &object.key)?;
        let found = live_object(&tx, &object.key)?.is_some();
        let outcome = decide(found, mode, &object.key.qualified())?;
        match outcome {
            Some(Created::AlreadyExisted) => return Ok(Created::AlreadyExisted),
            Some(Created::Replaced) => {
                drop_live(&tx, &object.key, object.created_on)?;
            }
            _ => {}
        }
        insert_object(&tx, &object)?;
        change_grants(&tx, |g| {
            grant::created(g, &object.key, object.created_on);
        })?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(outcome.unwrap_or(Created::New))
    }

    fn object(&self, key: &ObjectKey) -> SfResult<Option<CatalogObject>> {
        live_object(&*self.conn()?, key)
    }

    fn objects(
        &self,
        kind: &str,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> SfResult<Vec<CatalogObject>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {OBJECT_COLUMNS} FROM objects \
                 WHERE kind = ?1 AND dropped_on IS NULL \
                 AND (?2 IS NULL OR database = ?2) AND (?3 IS NULL OR schema = ?3) \
                 AND substr(ifnull(database, ''), 1, 1) <> char(1) \
                 AND substr(ifnull(schema, ''), 1, 1) <> char(1) \
                 ORDER BY database, schema, name, signature"
            ))
            .map_err(|e| sql_err(&e))?;
        let raws: Vec<RawObject> = stmt
            .query_map(params![kind, database, schema], row_object)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))?;
        raws.into_iter().map(object_from_raw).collect()
    }

    fn object_pasts(
        &self,
        kind: &str,
        database: &str,
        schema: &str,
    ) -> SfResult<Vec<(CatalogObject, Option<Timestamp>)>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {OBJECT_COLUMNS}, dropped_on AS gone FROM objects \
                 WHERE kind = ?1 AND database = ?2 AND schema = ?3 ORDER BY id"
            ))
            .map_err(|e| sql_err(&e))?;
        let raws: Vec<(RawObject, Option<i64>)> = stmt
            .query_map([kind, database, schema], |r| {
                Ok((row_object(r)?, r.get("gone")?))
            })
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))?;
        let past = |(raw, gone): (RawObject, Option<i64>)| {
            Ok((object_from_raw(raw)?, gone.map(Timestamp::from_micros)))
        };
        raws.into_iter().map(past).collect()
    }

    fn drop_object(&self, key: &ObjectKey, at: Timestamp) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let existed = drop_live(&tx, key, at)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(existed)
    }

    fn undrop_object(&self, key: &ObjectKey) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if live_object(&tx, key)?.is_some() {
            return Err(already_exists(&key.qualified()));
        }
        let id: Option<i64> = tx
            .query_row(
                &format!(
                    "SELECT id FROM objects WHERE {OBJECT_KEY_MATCH} AND dropped_on IS NOT NULL \
                     ORDER BY dropped_on DESC, id DESC LIMIT 1"
                ),
                key_params(key).as_slice(),
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| sql_err(&e))?;
        let id = id.ok_or_else(|| does_not_exist("Object", &key.qualified()))?;
        tx.execute("UPDATE objects SET dropped_on = NULL WHERE id = ?1", [id])
            .map_err(|e| sql_err(&e))?;
        let kept = load_grants(&tx, Some(Kept::Object(id)))?;
        write_grants(&tx, &[], Some(Kept::Object(id)))?;
        change_grants(&tx, |g| grant::restored(g, key, kept))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn update_object(&self, old: &ObjectKey, object: CatalogObject) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        check_parent(&tx, &object.key)?;
        let row: Option<i64> = tx
            .query_row(
                &format!("SELECT id FROM objects WHERE {OBJECT_KEY_MATCH} AND dropped_on IS NULL"),
                key_params(old).as_slice(),
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| sql_err(&e))?;
        let Some(row) = row else {
            return Err(does_not_exist("Object", &old.qualified()));
        };
        // A stream's offset goes with the row, which is written anew.
        let offset = streams::Kept::of(&tx, row)?;
        if &object.key != old && live_object(&tx, &object.key)?.is_some() {
            return Err(already_exists(&object.key.qualified()));
        }
        tx.execute(
            &format!("DELETE FROM objects WHERE {OBJECT_KEY_MATCH} AND dropped_on IS NULL"),
            key_params(old).as_slice(),
        )
        .map_err(|e| sql_err(&e))?;
        insert_object(&tx, &object)?;
        let written = tx.last_insert_rowid();
        offset.give_to(&tx, written)?;
        streams::follow(&tx, row, written)?;
        if &object.key != old {
            change_grants(&tx, |g| grant::renamed(g, old, &object.key))?;
            grantee_changed(&tx, old, Some(&object.key))?;
        }
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn add_partitions(
        &self,
        table: (&str, &str, &str),
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        require_table(&tx, table)?;
        append_partitions(&tx, &self.server, table, &parts)?;
        let held = streams::log(&tx, table, &parts, &added, &self.server)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        self.hold(held)
    }

    fn replace_partitions(
        &self,
        table: (&str, &str, &str),
        expected: Option<&[String]>,
        parts: Vec<PartitionMeta>,
        added: Added,
    ) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        require_table(&tx, table)?;
        if !swap_partitions(&tx, &self.server, table, expected, &parts)? {
            return Ok(false);
        }
        let held = streams::log(&tx, table, &parts, &added, &self.server)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        self.hold(held)?;
        Ok(true)
    }

    fn write_table(
        &self,
        table: (&str, &str, &str),
        partitions: Partitions<'_>,
        history: History,
    ) -> SfResult<bool> {
        let (db, sc, name) = table;
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        require_table(&tx, table)?;
        let held = match partitions {
            Partitions::Append { parts, added } => {
                append_partitions(&tx, &self.server, table, &parts)?;
                streams::log(&tx, table, &parts, &added, &self.server)?
            }
            Partitions::Replace {
                expected,
                parts,
                added,
            } => {
                if !swap_partitions(&tx, &self.server, table, expected, &parts)? {
                    return Ok(false);
                }
                streams::log(&tx, table, &parts, &added, &self.server)?
            }
        };
        let files = match history {
            History::Add(files) => files,
            History::Replace(files) => {
                delete_loads(&tx, (db, sc, name))?;
                files
            }
        };
        insert_loads(&tx, table, files)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        self.hold(held)?;
        Ok(true)
    }

    fn partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        let (db, sc, name) = table;
        read_partitions(
            &*self.conn()?,
            "FROM partitions WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
            params![db, sc, name],
        )
    }

    fn start_stream(
        &self,
        stream: &ObjectKey,
        table: (&str, &str, &str),
        at: Timestamp,
    ) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        require_table(&tx, table)?;
        streams::start(&tx, stream_name(stream), table, at)?;
        // The server can stop before the transactions that have rows for it end.
        let mut held = self.held()?;
        let rest = streams::flush(&tx, &self.server, table, &held)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        *held = rest;
        Ok(())
    }

    fn stream_offset(&self, stream: &ObjectKey) -> SfResult<Option<StreamOffset>> {
        streams::offset(&*self.conn()?, stream_name(stream))
    }

    fn stream_rows(
        &self,
        stream: &ObjectKey,
        until: Option<u64>,
        transaction: Option<u32>,
    ) -> SfResult<StreamRows> {
        let until = until.map(|at| i64::try_from(at).unwrap_or(i64::MAX));
        streams::rows(&*self.conn()?, stream_name(stream), until, transaction)
    }

    fn consume_stream(
        &self,
        read: &StreamRead,
        at: Timestamp,
        transaction: Option<u32>,
    ) -> SfResult<bool> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let moved = streams::consume(&tx, read, at, transaction)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(moved)
    }

    fn settle_streams(&self, mark: u32, back: &[StreamId]) -> SfResult<Vec<StreamId>> {
        let conn = self.conn()?;
        if !streams::has_moved(&conn, mark)? {
            return Ok(Vec::new());
        }
        let tx = self.begin(&conn)?;
        let left = streams::settle_moves(&tx, mark, back)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(left)
    }

    fn log_end(&self) -> SfResult<u64> {
        streams::last_position(&*self.conn()?)
    }

    fn logged_partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        let conn = self.conn()?;
        streams::logged(&conn, table, &self.held()?)
    }

    fn settle_added(&self, mark: u32, undone: &[String]) -> SfResult<()> {
        let conn = self.conn()?;
        let mut held = self.held()?;
        let own: Vec<_> = held.iter().filter(|h| h.of(mark)).collect();
        // Nearly every transaction has nothing in the file, and its end costs
        // nothing then.
        if streams::to_settle(&conn, &self.server, mark, &own)? {
            let tx = self.begin(&conn)?;
            streams::settle(&tx, &self.server, mark, undone, &own)?;
            tx.commit().map_err(|e| sql_err(&e))?;
        }
        held.retain(|h| !h.of(mark));
        Ok(())
    }

    fn begin_histories(&self, at: Timestamp) -> SfResult<()> {
        let conn = self.conn()?;
        // What an older release dropped counts from here on.
        let kept = "SELECT id FROM dropped_containers \
                    WHERE id NOT IN (SELECT container FROM dropped_container_times)";
        if exists(&conn, kept, &[])? {
            let tx = self.begin(&conn)?;
            tx.execute(
                &format!(
                    "INSERT INTO dropped_container_times (container, dropped_on) \
                     SELECT id, ?1 FROM ({kept})"
                ),
                [at.as_micros()],
            )
            .map_err(|e| sql_err(&e))?;
            tx.commit().map_err(|e| sql_err(&e))?;
        }
        if !history::to_begin(&conn, at)? {
            return Ok(());
        }
        let tx = self.begin(&conn)?;
        history::begin_all(&tx, &self.server, at)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn past(&self, table: (&str, &str, &str)) -> SfResult<Option<TablePast>> {
        let conn = self.conn()?;
        // One read: a commit in between would mix two versions.
        let tx = Transaction::reading(&conn)?;
        let (database, schema, name) = table;
        let raw = tx
            .query_row(
                &format!(
                    "SELECT {TABLE_COLUMNS} FROM tables \
                     WHERE database = ?1 AND schema = ?2 AND name = ?3"
                ),
                [database, schema, name],
                row_table,
            )
            .optional()
            .map_err(|e| sql_err(&e))?;
        let Some(raw) = raw else { return Ok(None) };
        let of = "FROM partitions WHERE database = ?1 AND schema = ?2 AND tbl = ?3";
        Ok(Some(TablePast {
            table: table_from_raw(raw)?,
            partitions: read_partitions(&tx, of, [database, schema, name])?,
            history: history::read(&tx, &self.server, table)?,
        }))
    }

    fn schema_pasts(&self, database: &str, schema: &str) -> SfResult<Vec<SchemaPast>> {
        let conn = self.conn()?;
        let tx = Transaction::reading(&conn)?;
        let was_in = |link: &str| {
            format!(
                "EXISTS (SELECT 1 FROM table_histories h JOIN table_changes c ON c.history = h.id \
                 WHERE {link} AND c.old_database = ?1 AND c.old_schema = ?2)"
            )
        };
        let shown = "char(1) NOT IN (substr(t.database, 1, 1), substr(t.schema, 1, 1))";
        let here = "t.database = ?1 AND t.schema = ?2";
        let read = |sql: &str| -> SfResult<Vec<(i64, Option<i64>, RawTable)>> {
            let mut stmt = tx.prepare(sql).map_err(|e| sql_err(&e))?;
            let rows = stmt.query_map([database, schema], |r| {
                Ok((r.get("found")?, r.get("gone")?, row_table(r)?))
            });
            rows.and_then(Iterator::collect).map_err(|e| sql_err(&e))
        };
        let mut found = Vec::new();
        let linked = was_in("h.database = t.database AND h.schema = t.schema AND h.tbl = t.name");
        let live = format!(
            "SELECT {TABLE_COLUMNS}, 0 AS found, NULL AS gone FROM tables t \
             WHERE {shown} AND ({here} OR {linked}) ORDER BY t.database, t.schema, t.name"
        );
        for (_, _, raw) in read(&live)? {
            let table = table_from_raw(raw)?;
            let name = (&*table.database, &*table.schema, &*table.name);
            let of = "FROM partitions WHERE database = ?1 AND schema = ?2 AND tbl = ?3";
            found.push(SchemaPast {
                past: TablePast {
                    partitions: read_partitions(&tx, of, [name.0, name.1, name.2])?,
                    history: history::read(&tx, &self.server, name)?,
                    table,
                },
                dropped_on: None,
            });
        }
        let linked = was_in("h.dropped = t.id");
        let kept = format!(
            "SELECT {TABLE_COLUMNS}, t.id AS found, dropped_on AS gone FROM dropped_tables t \
             WHERE {shown} AND ({here} OR {linked}) ORDER BY t.id"
        );
        for (id, gone, raw) in read(&kept)? {
            found.push(SchemaPast {
                past: TablePast {
                    table: table_from_raw(raw)?,
                    partitions: read_partitions(
                        &tx,
                        "FROM dropped_partitions WHERE dropped = ?1",
                        [id],
                    )?,
                    history: history::read_kept(&tx, &self.server, id)?,
                },
                dropped_on: gone.map(Timestamp::from_micros),
            });
        }
        Ok(found)
    }

    fn settle_changes(
        &self,
        mark: u32,
        clock: &dyn Clock,
        end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>> {
        let conn = self.conn()?;
        if !history::has_open(&conn, &self.server, mark)? {
            return Ok(None);
        }
        let tx = self.begin(&conn)?;
        let committed = history::settle(&tx, &self.server, mark, clock, &end)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(committed)
    }

    fn named_change(&self, statement: &str) -> SfResult<Option<NamedChange>> {
        history::named(&*self.conn()?, statement)
    }

    fn last_moment(&self) -> SfResult<Moment> {
        history::last(&*self.conn()?)
    }

    fn record_loads(&self, table: (&str, &str, &str), files: Vec<LoadedFile>) -> SfResult<()> {
        let (db, sc, name) = table;
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if !exists(
            &tx,
            "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
            &[&db, &sc, &name],
        )? {
            return Err(does_not_exist("Table", &format!("{db}.{sc}.{name}")));
        }
        insert_loads(&tx, table, files)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn clear_loads(&self, table: (&str, &str, &str)) -> SfResult<()> {
        let (db, sc, name) = table;
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        if !exists(
            &tx,
            "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
            &[&db, &sc, &name],
        )? {
            return Err(does_not_exist("Table", &format!("{db}.{sc}.{name}")));
        }
        delete_loads(&tx, table)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn loads(&self, table: (&str, &str, &str)) -> SfResult<Vec<LoadedFile>> {
        let (db, sc, name) = table;
        read_loads(
            &*self.conn()?,
            "FROM loads WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
            params![db, sc, name],
        )
    }

    fn set_grants_on(&self, key: &ObjectKey, grants: Vec<Grant>) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        change_grants(&tx, |g| grant::set_on(g, key, grants))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn grant(&self, grants: Vec<Grant>) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        change_grants(&tx, |g| grant::add_all(g, grants))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn revoke(&self, revokes: &[Revoke]) -> SfResult<Vec<usize>> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let changed = change_grants(&tx, |g| grant::remove_all(g, revokes))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(changed)
    }

    fn transfer(&self, transfers: &[NewOwner]) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        let mut old_owners = Vec::with_capacity(transfers.len());
        for t in transfers {
            let old = set_owner(&tx, &t.key, &t.owner)?;
            old_owners.push(old.ok_or_else(|| does_not_exist("Object", &t.key.qualified()))?);
        }
        change_grants(&tx, |g| {
            for (t, old) in transfers.iter().zip(&old_owners) {
                grant::transferred(g, t, old);
            }
        })?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        let conn = self.conn()?;
        let tx = self.begin(&conn)?;
        reassign_all(&tx, from, to)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn grants(&self) -> SfResult<Vec<Grant>> {
        load_grants(&*self.conn()?, None)
    }
}

/// `002003` unless `table` exists.
fn require_table(tx: &Transaction<'_>, table: (&str, &str, &str)) -> SfResult<()> {
    let (db, sc, name) = table;
    if exists(
        tx,
        "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
        &[&db, &sc, &name],
    )? {
        Ok(())
    } else {
        Err(does_not_exist("Table", &format!("{db}.{sc}.{name}")))
    }
}

/// Appends `parts` to `table`'s partitions, in the log too.
fn append_partitions(
    tx: &Transaction<'_>,
    server: &server::Server,
    table: (&str, &str, &str),
    parts: &[PartitionMeta],
) -> SfResult<()> {
    insert_partitions(tx, table, parts)?;
    if parts.is_empty() {
        return Ok(());
    }
    let entry = history::Entry {
        added: parts.iter().map(|p| p.path.clone()).collect(),
        ..history::Entry::default()
    };
    history::log(tx, server, table, &entry)
}

/// Puts `parts` in the place of `table`'s partitions; false, with nothing
/// done, when `expected` isn't what it has.
fn swap_partitions(
    tx: &Transaction<'_>,
    server: &server::Server,
    table: (&str, &str, &str),
    expected: Option<&[String]>,
    parts: &[PartitionMeta],
) -> SfResult<bool> {
    let (db, sc, name) = table;
    let current: Vec<(i64, String)> = tx
        .prepare(
            "SELECT id, path FROM partitions \
             WHERE database = ?1 AND schema = ?2 AND tbl = ?3 ORDER BY id",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![db, sc, name], |r| Ok((r.get(0)?, r.get(1)?)))
                .and_then(Iterator::collect)
        })
        .map_err(|e| sql_err(&e))?;
    if let Some(expected) = expected
        && !current.iter().map(|(_, path)| path).eq(expected)
    {
        return Ok(false);
    }
    let after: BTreeSet<&str> = parts.iter().map(|p| p.path.as_str()).collect();
    let before: BTreeSet<&str> = current.iter().map(|(_, path)| path.as_str()).collect();
    let going = current.iter().enumerate();
    let going = going.filter(|(_, (_, path))| !after.contains(path.as_str()));
    let new = parts.iter().map(|p| &p.path);
    let entry = history::Entry {
        added: new
            .filter(|p| !before.contains(p.as_str()))
            .cloned()
            .collect(),
        going: going.map(|(place, (id, _))| (place, *id)).collect(),
        ..history::Entry::default()
    };
    // While those that go are there: the log copies them.
    if !entry.added.is_empty() || !entry.going.is_empty() {
        history::log(tx, server, table, &entry)?;
    }
    tx.execute(
        "DELETE FROM partitions WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
        params![db, sc, name],
    )
    .map_err(|e| sql_err(&e))?;
    insert_partitions(tx, table, parts)?;
    Ok(true)
}

/// Empties `table`'s load history.
fn delete_loads(tx: &Transaction<'_>, (db, sc, name): (&str, &str, &str)) -> SfResult<()> {
    tx.execute(
        "DELETE FROM loads WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
        params![db, sc, name],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Adds `files` to `table`'s load history.
fn insert_loads(
    tx: &Transaction<'_>,
    (db, sc, name): (&str, &str, &str),
    files: Vec<LoadedFile>,
) -> SfResult<()> {
    for f in files {
        tx.execute(
            "INSERT INTO loads (database, schema, tbl, file, md5, row_count, loaded_on) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                db,
                sc,
                name,
                f.file,
                f.md5,
                i64::try_from(f.rows).unwrap_or(i64::MAX),
                f.loaded_on.as_micros()
            ],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// Appends `parts` to `table`'s partitions.
fn insert_partitions(
    tx: &Transaction<'_>,
    table: (&str, &str, &str),
    parts: &[PartitionMeta],
) -> SfResult<()> {
    let (db, sc, name) = table;
    let count = streams::Count::of(tx, table)?;
    for p in parts {
        let columns =
            serde_json::to_string(&p.columns).map_err(|e| SfError::internal(e.to_string()))?;
        tx.execute(
            "INSERT INTO partitions (database, schema, tbl, path, row_count, bytes, created_on, columns) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                db,
                sc,
                name,
                p.path,
                i64::try_from(p.row_count).unwrap_or(i64::MAX),
                i64::try_from(p.bytes).unwrap_or(i64::MAX),
                p.created_on.as_micros(),
                columns
            ],
        )
        .map_err(|e| sql_err(&e))?;
    }
    count.put_back(tx)
}

/// The database, the schema and the name of a stream.
fn stream_name(key: &ObjectKey) -> [&str; 3] {
    [
        key.database.as_deref().unwrap_or_default(),
        key.schema.as_deref().unwrap_or_default(),
        &key.name,
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    fn databases(store: &SqliteStore) -> Vec<String> {
        store
            .databases()
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect()
    }

    fn database(name: &str) -> Database {
        Database {
            name: name.into(),
            created_on: Timestamp::from_micros(0),
            owner: "R".into(),
            comment: None,
            transient: false,
            retention_days: None,
        }
    }

    /// A reader of the file keeps a commit from happening. The store is as
    /// before then, and writes again once the reader has gone.
    #[test]
    fn a_failed_commit_ends_its_transaction() {
        let dir = std::env::temp_dir().join(format!("snowmock-busy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("metadata.sqlite3");
        let store = SqliteStore::open(&file).unwrap();
        store
            .conn()
            .unwrap()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let reader = Connection::open(&file).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM databases")
            .unwrap();
        store
            .create_database(database("A"), CreateMode::Fail)
            .unwrap_err();
        store
            .atomically(&mut || {
                store.create_database(database("B"), CreateMode::Fail)?;
                Ok(())
            })
            .unwrap_err();
        reader.execute_batch("COMMIT").unwrap();
        store
            .create_database(database("C"), CreateMode::Fail)
            .unwrap();
        store.atomically(&mut || Ok(())).unwrap();
        assert_eq!(databases(&SqliteStore::open(&file).unwrap()), ["C"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn atomically_keeps_all_or_nothing() {
        let dir = std::env::temp_dir().join(format!("snowmock-atomically-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("metadata.sqlite3");
        let store = SqliteStore::open(&file).unwrap();
        let failed = store.atomically(&mut || {
            store.create_database(database("A"), CreateMode::Fail)?;
            // One that fails inside leaves the others of the work to it.
            store.create_database(database("A"), CreateMode::Fail)?;
            Ok(())
        });
        assert_eq!(failed.unwrap_err().code, "002002");
        assert_eq!(databases(&store), [""; 0]);
        store
            .atomically(&mut || {
                // As when the process ends here: the file doesn't have it.
                store.create_database(database("B"), CreateMode::Fail)?;
                let other = Connection::open(&file).unwrap();
                assert!(!exists(&other, "SELECT 1 FROM databases", &[])?);
                store.atomically(&mut || {
                    store.create_database(database("C"), CreateMode::Fail)?;
                    Ok(())
                })
            })
            .unwrap();
        assert_eq!(databases(&SqliteStore::open(&file).unwrap()), ["B", "C"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use super::*;

    #[test]
    fn columns_stored_without_ids_load_with_positional_ids() {
        // Tables written before column ids existed have none in their JSON.
        let raw = (
            "D".to_string(),
            "S".to_string(),
            "T".to_string(),
            "TABLE".to_string(),
            0,
            "SYSADMIN".to_string(),
            None,
            r#"[{"name":"A","type":"NUMBER(38,0)","nullable":true,"default":null,"primary_key":false,"unique":false,"comment":null},
                {"name":"B","type":"VARCHAR(5)","nullable":false,"default":"'x'","primary_key":false,"unique":false,"comment":null}]"#
                .to_string(),
            (None, None, None, None),
            None,
        );
        let table = table_from_raw(raw).unwrap();
        let ids: Vec<(u32, &str)> = table
            .columns
            .iter()
            .map(|c| (c.id, c.name.as_str()))
            .collect();
        assert_eq!(ids, [(1, "A"), (2, "B")]);
        // Stored ids are kept as they are.
        let again = table_from_raw((
            "D".into(),
            "S".into(),
            "T".into(),
            "TABLE".into(),
            0,
            "SYSADMIN".into(),
            None,
            columns_json(&table)
                .unwrap()
                .replace("\"id\":1", "\"id\":7"),
            (Some(1), Some(1), None, None),
            None,
        ))
        .unwrap();
        assert_eq!(again.columns[0].id, 7);
        assert_eq!(again.columns[1].id, 2);
    }

    /// The list of grants is deleted and written again: a failure in the
    /// middle must leave the old list, and none of a statement's grants.
    #[test]
    fn a_failed_change_keeps_every_grant() {
        let grant = |privilege: &str| Grant {
            privilege: privilege.into(),
            on: Securable::table("D", "S", "T"),
            grantee: Grantee::Role("R".into()),
            grant_option: false,
            granted_by: "SYSADMIN".into(),
            created_on: Timestamp::from_micros(1),
        };
        let store = SqliteStore::in_memory().unwrap();
        store.grant(vec![grant("SELECT")]).unwrap();
        store
            .conn()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON grants WHEN NEW.privilege = 'DELETE' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END",
            )
            .unwrap();
        store
            .grant(vec![grant("INSERT"), grant("DELETE")])
            .unwrap_err();
        assert_eq!(store.grants().unwrap(), [grant("SELECT")]);
    }

    /// A grantee kind of a later version is neither read as a role nor lost.
    #[test]
    fn a_grant_of_an_unknown_kind_of_grantee_is_left_alone() {
        let grant = |privilege: &str| Grant {
            privilege: privilege.into(),
            on: Securable::table("D", "S", "T"),
            grantee: Grantee::Role("R".into()),
            grant_option: false,
            granted_by: "SYSADMIN".into(),
            created_on: Timestamp::from_micros(1),
        };
        let store = SqliteStore::in_memory().unwrap();
        store.grant(vec![grant("SELECT")]).unwrap();
        store
            .conn()
            .unwrap()
            .execute_batch("UPDATE grants SET grantee_kind = 'DATABASE ROLE'")
            .unwrap();
        assert_eq!(store.grants().unwrap(), []);
        store.grant(vec![grant("INSERT")]).unwrap();
        assert_eq!(store.grants().unwrap(), [grant("INSERT")]);
        let kept: Vec<String> = {
            let conn = store.conn().unwrap();
            let mut stmt = conn
                .prepare("SELECT privilege || ' ' || grantee_kind FROM grants ORDER BY id")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        assert_eq!(kept, ["SELECT DATABASE ROLE", "INSERT ROLE"]);
    }

    #[test]
    fn future_ownership_stays_out_of_the_old_tables() {
        let rule = Grant {
            privilege: grant::OWNERSHIP.into(),
            on: Securable::Future {
                kind: grant::TABLE.into(),
                database: "D".into(),
                schema: Some("S".into()),
            },
            grantee: Grantee::Role("R".into()),
            grant_option: false,
            granted_by: "SYSADMIN".into(),
            created_on: Timestamp::from_micros(1),
        };
        let store = SqliteStore::in_memory().unwrap();
        store.grant(vec![rule.clone()]).unwrap();
        assert_eq!(store.grants().unwrap(), [rule]);
        let count = |table: &str| -> i64 {
            let conn = store.conn().unwrap();
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("grants"), 0);
        assert_eq!(count("future_owner_grants"), 1);
    }

    /// Versions up to v0.17.0 read `grants`, and would take a database role in
    /// it for an account role.
    #[test]
    fn grants_of_database_roles_stay_out_of_the_old_tables() {
        let grant = |on: Securable, grantee: Grantee| Grant {
            privilege: "USAGE".into(),
            on,
            grantee,
            grant_option: false,
            granted_by: "SYSADMIN".into(),
            created_on: Timestamp::from_micros(1),
        };
        let held = grant(
            Securable::table("D", "S", "T"),
            Grantee::database_role("D", "DR"),
        );
        let given = grant(
            Securable::database_role("D", "DR"),
            Grantee::Role("R".into()),
        );
        let plain = grant(Securable::table("D", "S", "T"), Grantee::Role("R".into()));
        let store = SqliteStore::in_memory().unwrap();
        store
            .grant(vec![held.clone(), given.clone(), plain.clone()])
            .unwrap();
        assert_eq!(store.grants().unwrap(), [plain, held, given]);
        let count = |table: &str| -> i64 {
            let conn = store.conn().unwrap();
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("grants"), 1);
        assert_eq!(count("database_role_grants"), 2);
    }
}
