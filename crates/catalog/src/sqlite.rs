//! SQLite-backed metadata store, used when the server has a data directory.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use snowmock_core::{SfError, SfResult, SfType, Timestamp};

use crate::constraint::{Renamed, follow};
use crate::grant::{self, Grant, Grantee, NewOwner, Revoke, Securable};
use crate::load::LoadedFile;
use crate::model::{
    Changed, ColumnDef, CreateMode, Created, Database, Schema, Table, TableSettings,
    already_exists, does_not_exist, parse_kind,
};
use crate::object::{CatalogObject, ObjectKey};
use crate::partition::{ColumnStats, PartitionMeta};
use crate::store::MetadataStore;

const SCHEMA_SQL: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS databases (
    name       TEXT PRIMARY KEY,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    transient  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS schemas (
    database   TEXT NOT NULL REFERENCES databases(name) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_on INTEGER NOT NULL,
    owner      TEXT NOT NULL,
    comment    TEXT,
    transient  INTEGER NOT NULL,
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
}

fn sql_err(e: &rusqlite::Error) -> SfError {
    SfError::internal(format!("metadata store: {e}"))
}

/// A [`MetadataStore`] in a SQLite database file (or in memory, for tests).
#[derive(Debug)]
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Opens (or creates) the store at `path`.
    ///
    /// # Errors
    /// When the file cannot be opened or initialised.
    pub fn open(path: &Path) -> SfResult<Self> {
        Self::init(Connection::open(path).map_err(|e| sql_err(&e))?)
    }

    /// A private in-memory SQLite database (for tests).
    ///
    /// # Errors
    /// When SQLite cannot be initialised.
    pub fn in_memory() -> SfResult<Self> {
        Self::init(Connection::open_in_memory().map_err(|e| sql_err(&e))?)
    }

    fn init(conn: Connection) -> SfResult<Self> {
        conn.execute_batch(SCHEMA_SQL).map_err(|e| sql_err(&e))?;
        // A file of an older version.
        for (column, ty) in ADDED_TO_TABLES {
            let found = exists(
                &conn,
                "SELECT 1 FROM pragma_table_info('tables') WHERE name = ?1",
                &[column],
            )?;
            if !found {
                conn.execute_batch(&format!("ALTER TABLE tables ADD COLUMN {column} {ty}"))
                    .map_err(|e| sql_err(&e))?;
            }
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> SfResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| SfError::internal("metadata store poisoned"))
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

fn row_database(r: &rusqlite::Row<'_>) -> rusqlite::Result<Database> {
    Ok(Database {
        name: r.get(0)?,
        created_on: Timestamp::from_micros(r.get(1)?),
        owner: r.get(2)?,
        comment: r.get(3)?,
        transient: r.get(4)?,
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

fn table_from_raw(raw: RawTable) -> SfResult<Table> {
    let (database, schema, name, kind, created_on, owner, comment, columns, changes, settings) =
        raw;
    let (altered_on, ddl_on, ddl_by, constraints) = changes;
    let stored: Vec<StoredColumn> = serde_json::from_str(&columns)
        .map_err(|e| SfError::internal(format!("bad column JSON for {name}: {e}")))?;
    let columns = stored
        .into_iter()
        .map(|c| {
            Ok(ColumnDef {
                id: c.id,
                ty: c.ty.parse::<SfType>().map_err(SfError::internal)?,
                name: c.name,
                nullable: c.nullable,
                default: c.default,
                primary_key: c.primary_key,
                unique: c.unique,
                comment: c.comment,
                identity: c.identity,
                declared: c.declared,
            })
        })
        .collect::<SfResult<Vec<_>>>()?;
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
    let stored: Vec<StoredColumn> = table
        .columns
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

/// The grants, or those kept with a `dropped` version of an object.
fn load_grants(conn: &Connection, dropped: Option<i64>) -> SfResult<Vec<Grant>> {
    let from = match dropped {
        None => "grants",
        Some(_) => "dropped_grants WHERE dropped = ?1",
    };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT privilege, scope, kind, database, schema, name, signature, grantee_kind, \
             grantee, grant_option, granted_by, created_on FROM {from} ORDER BY id",
        ))
        .map_err(|e| sql_err(&e))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(dropped), |r| {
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
                grantee: if grantee_kind == grant::USER {
                    Grantee::User(grantee)
                } else {
                    Grantee::Role(grantee)
                },
                grant_option: r.get(9)?,
                granted_by: r.get(10)?,
                created_on: Timestamp::from_micros(r.get(11)?),
            })
        })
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
fn write_grants(tx: &Transaction<'_>, grants: &[Grant], dropped: Option<i64>) -> SfResult<()> {
    // An id of the store itself, so it can be part of the text.
    let (clear, table, version) = match dropped {
        None => ("DELETE FROM grants".to_string(), "grants (", String::new()),
        Some(id) => (
            format!("DELETE FROM dropped_grants WHERE dropped = {id}"),
            "dropped_grants (dropped, ",
            format!("{id}, "),
        ),
    };
    tx.execute(&clear, []).map_err(|e| sql_err(&e))?;
    let insert = format!(
        "INSERT INTO {table}privilege, scope, kind, database, schema, name, signature, \
         grantee_kind, grantee, grant_option, granted_by, created_on) \
         VALUES ({version}?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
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
        tx.execute(
            &insert,
            params![
                g.privilege,
                scope,
                key.kind,
                key.database,
                key.schema,
                key.name,
                key.signature,
                g.grantee.kind(),
                g.grantee.name(),
                g.grant_option,
                g.granted_by,
                g.created_on.as_micros()
            ],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// The role or user `key` is gone, or has the name `new` now: it can hold grants on
/// dropped objects.
fn grantee_changed(tx: &Transaction<'_>, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
    if !matches!(key.kind.as_str(), grant::ROLE | grant::USER) {
        return Ok(());
    }
    let mut stmt = tx
        .prepare("SELECT DISTINCT dropped FROM dropped_grants")
        .map_err(|e| sql_err(&e))?;
    let versions: Vec<i64> = stmt
        .query_map([], |r| r.get(0))
        .and_then(Iterator::collect)
        .map_err(|e| sql_err(&e))?;
    for version in versions {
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
    let kept = change_grants(tx, |g| grant::set_aside(g, key))?;
    write_grants(tx, &kept, Some(id))?;
    grantee_changed(tx, key, None)?;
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
    for table in ["databases", "schemas", "tables", "objects"] {
        tx.execute(
            &format!("UPDATE {table} SET owner = ?2 WHERE owner = ?1"),
            [from, to],
        )
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

impl MetadataStore for SqliteStore {
    fn create_database(&self, db: Database, mode: CreateMode) -> SfResult<Created> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let found = exists(&tx, "SELECT 1 FROM databases WHERE name = ?1", &[&db.name])?;
        let outcome = decide(found, mode, &db.name)?;
        match outcome {
            Some(Created::AlreadyExisted) => return Ok(Created::AlreadyExisted),
            Some(Created::Replaced) => {
                tx.execute("DELETE FROM databases WHERE name = ?1", [&db.name])
                    .map_err(|e| sql_err(&e))?;
            }
            _ => {}
        }
        change_grants(&tx, |g| grant::dropped_container(g, &db.name, None))?;
        tx.execute(
            "INSERT INTO databases (name, created_on, owner, comment, transient) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![db.name, db.created_on.as_micros(), db.owner, db.comment, db.transient],
        )
        .map_err(|e| sql_err(&e))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_database(&self, name: &str) -> SfResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let n = tx
            .execute("DELETE FROM databases WHERE name = ?1", [name])
            .map_err(|e| sql_err(&e))?;
        change_grants(&tx, |g| grant::dropped_container(g, name, None))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(n > 0)
    }

    fn database(&self, name: &str) -> SfResult<Option<Database>> {
        self.conn()?
            .query_row(
                "SELECT name, created_on, owner, comment, transient FROM databases WHERE name = ?1",
                [name],
                row_database,
            )
            .optional()
            .map_err(|e| sql_err(&e))
    }

    fn databases(&self) -> SfResult<Vec<Database>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT name, created_on, owner, comment, transient FROM databases ORDER BY name",
            )
            .map_err(|e| sql_err(&e))?;
        stmt.query_map([], row_database)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))
    }

    fn create_schema(&self, schema: Schema, mode: CreateMode) -> SfResult<Created> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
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
                tx.execute(
                    "DELETE FROM schemas WHERE database = ?1 AND name = ?2",
                    [&schema.database, &schema.name],
                )
                .map_err(|e| sql_err(&e))?;
            }
            _ => {}
        }
        change_grants(&tx, |g| {
            grant::dropped_container(g, &schema.database, Some(&schema.name));
            let key = grant::schema_key(&schema.database, &schema.name);
            grant::created(g, &key, schema.created_on);
        })?;
        tx.execute(
            "INSERT INTO schemas (database, name, created_on, owner, comment, transient) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                schema.database,
                schema.name,
                schema.created_on.as_micros(),
                schema.owner,
                schema.comment,
                schema.transient
            ],
        )
        .map_err(|e| sql_err(&e))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_schema(&self, database: &str, name: &str) -> SfResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let n = tx
            .execute(
                "DELETE FROM schemas WHERE database = ?1 AND name = ?2",
                [database, name],
            )
            .map_err(|e| sql_err(&e))?;
        change_grants(&tx, |g| {
            grant::dropped_container(g, database, Some(name));
        })?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(n > 0)
    }

    fn schema(&self, database: &str, name: &str) -> SfResult<Option<Schema>> {
        self.conn()?
            .query_row(
                "SELECT database, name, created_on, owner, comment, transient FROM schemas WHERE database = ?1 AND name = ?2",
                [database, name],
                row_schema,
            )
            .optional()
            .map_err(|e| sql_err(&e))
    }

    fn schemas(&self, database: Option<&str>) -> SfResult<Vec<Schema>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT database, name, created_on, owner, comment, transient FROM schemas \
                 WHERE ?1 IS NULL OR database = ?1 ORDER BY database, name",
            )
            .map_err(|e| sql_err(&e))?;
        stmt.query_map([database], row_schema)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))
    }

    fn create_table(&self, mut table: Table, mode: CreateMode) -> SfResult<Created> {
        table.assign_column_ids();
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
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
        match outcome {
            Some(Created::AlreadyExisted) => return Ok(Created::AlreadyExisted),
            Some(Created::Replaced) => {
                tx.execute(
                    "DELETE FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
                    [&table.database, &table.schema, &table.name],
                )
                .map_err(|e| sql_err(&e))?;
            }
            _ => {}
        }
        insert_table(&tx, &table)?;
        change_grants(&tx, |g| {
            let key = grant::table_key(&table.database, &table.schema, &table.name);
            if outcome == Some(Created::Replaced) {
                grant::dropped(g, &key);
            }
            grant::created(g, &key, table.created_on);
        })?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(outcome.unwrap_or(Created::New))
    }

    fn drop_table(&self, database: &str, schema: &str, name: &str) -> SfResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let n = tx
            .execute(
                "DELETE FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
                [database, schema, name],
            )
            .map_err(|e| sql_err(&e))?;
        change_grants(&tx, |g| {
            grant::dropped(g, &grant::table_key(database, schema, name));
        })?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(n > 0)
    }

    fn table(&self, database: &str, schema: &str, name: &str) -> SfResult<Option<Table>> {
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
                 ORDER BY database, schema, name"
            ))
            .map_err(|e| sql_err(&e))?;
        let raws: Vec<RawTable> = stmt
            .query_map(params![database, schema], row_table)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))?;
        raws.into_iter().map(table_from_raw).collect()
    }

    fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let raws: Vec<RawTable> = tx
            .prepare(&format!("SELECT {TABLE_COLUMNS} FROM tables"))
            .and_then(|mut stmt| stmt.query_map([], row_table).and_then(Iterator::collect))
            .map_err(|e| sql_err(&e))?;
        for raw in raws {
            let mut table = table_from_raw(raw)?;
            let mut changed = false;
            for column in &mut table.columns {
                if column.default.as_deref() == Some(old) {
                    column.default = Some(new.to_string());
                    changed = true;
                }
            }
            if changed {
                tx.execute(
                    "UPDATE tables SET columns = ?1 \
                     WHERE database = ?2 AND schema = ?3 AND name = ?4",
                    params![
                        columns_json(&table)?,
                        table.database,
                        table.schema,
                        table.name
                    ],
                )
                .map_err(|e| sql_err(&e))?;
            }
        }
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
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
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let (db, sc, name) = old;
        if !exists(
            &tx,
            "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
            &[&db, &sc, &name],
        )? {
            return Err(does_not_exist("Table", name));
        }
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
        if renamed {
            change_grants(&tx, |g| {
                let new = grant::table_key(&table.database, &table.schema, &table.name);
                grant::renamed(g, &grant::table_key(db, sc, name), &new);
            })?;
        }
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn create_object(&self, object: CatalogObject, mode: CreateMode) -> SfResult<Created> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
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
                 ORDER BY database, schema, name, signature"
            ))
            .map_err(|e| sql_err(&e))?;
        let raws: Vec<RawObject> = stmt
            .query_map(params![kind, database, schema], row_object)
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))?;
        raws.into_iter().map(object_from_raw).collect()
    }

    fn drop_object(&self, key: &ObjectKey, at: Timestamp) -> SfResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let existed = drop_live(&tx, key, at)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(existed)
    }

    fn undrop_object(&self, key: &ObjectKey) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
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
        let kept = load_grants(&tx, Some(id))?;
        write_grants(&tx, &[], Some(id))?;
        change_grants(&tx, |g| grant::restored(g, key, kept))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn update_object(&self, old: &ObjectKey, object: CatalogObject) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        check_parent(&tx, &object.key)?;
        if live_object(&tx, old)?.is_none() {
            return Err(does_not_exist("Object", &old.qualified()));
        }
        if &object.key != old && live_object(&tx, &object.key)?.is_some() {
            return Err(already_exists(&object.key.qualified()));
        }
        tx.execute(
            &format!("DELETE FROM objects WHERE {OBJECT_KEY_MATCH} AND dropped_on IS NULL"),
            key_params(old).as_slice(),
        )
        .map_err(|e| sql_err(&e))?;
        insert_object(&tx, &object)?;
        if &object.key != old {
            change_grants(&tx, |g| grant::renamed(g, old, &object.key))?;
            grantee_changed(&tx, old, Some(&object.key))?;
        }
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn add_partitions(&self, table: (&str, &str, &str), parts: Vec<PartitionMeta>) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        require_table(&tx, table)?;
        insert_partitions(&tx, table, parts)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn replace_partitions(
        &self,
        table: (&str, &str, &str),
        expected: Option<&[String]>,
        parts: Vec<PartitionMeta>,
    ) -> SfResult<bool> {
        let (db, sc, name) = table;
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        require_table(&tx, table)?;
        if let Some(expected) = expected {
            let current: Vec<String> = tx
                .prepare(
                    "SELECT path FROM partitions \
                     WHERE database = ?1 AND schema = ?2 AND tbl = ?3 ORDER BY id",
                )
                .and_then(|mut stmt| {
                    stmt.query_map(params![db, sc, name], |r| r.get(0))
                        .and_then(Iterator::collect)
                })
                .map_err(|e| sql_err(&e))?;
            if current != expected {
                return Ok(false);
            }
        }
        tx.execute(
            "DELETE FROM partitions WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
            params![db, sc, name],
        )
        .map_err(|e| sql_err(&e))?;
        insert_partitions(&tx, table, parts)?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(true)
    }

    fn partitions(&self, table: (&str, &str, &str)) -> SfResult<Vec<PartitionMeta>> {
        let (db, sc, name) = table;
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT path, row_count, bytes, created_on, columns FROM partitions \
                 WHERE database = ?1 AND schema = ?2 AND tbl = ?3 ORDER BY id",
            )
            .map_err(|e| sql_err(&e))?;
        let raws: Vec<(String, i64, i64, i64, String)> = stmt
            .query_map(params![db, sc, name], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .and_then(Iterator::collect)
            .map_err(|e| sql_err(&e))?;
        raws.into_iter()
            .map(|(path, rows, bytes, created, columns)| {
                let columns: Vec<ColumnStats> = serde_json::from_str(&columns)
                    .map_err(|e| SfError::internal(format!("bad partition stats JSON: {e}")))?;
                Ok(PartitionMeta {
                    path,
                    row_count: u64::try_from(rows).unwrap_or_default(),
                    bytes: u64::try_from(bytes).unwrap_or_default(),
                    created_on: Timestamp::from_micros(created),
                    columns,
                })
            })
            .collect()
    }

    fn record_loads(&self, table: (&str, &str, &str), files: Vec<LoadedFile>) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        if !exists(
            &tx,
            "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
            &[&db, &sc, &name],
        )? {
            return Err(does_not_exist("Table", &format!("{db}.{sc}.{name}")));
        }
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
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn clear_loads(&self, table: (&str, &str, &str)) -> SfResult<()> {
        let (db, sc, name) = table;
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        if !exists(
            &tx,
            "SELECT 1 FROM tables WHERE database = ?1 AND schema = ?2 AND name = ?3",
            &[&db, &sc, &name],
        )? {
            return Err(does_not_exist("Table", &format!("{db}.{sc}.{name}")));
        }
        tx.execute(
            "DELETE FROM loads WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
            params![db, sc, name],
        )
        .map_err(|e| sql_err(&e))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn loads(&self, table: (&str, &str, &str)) -> SfResult<Vec<LoadedFile>> {
        let (db, sc, name) = table;
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT file, md5, row_count, loaded_on FROM loads \
                 WHERE database = ?1 AND schema = ?2 AND tbl = ?3 ORDER BY id",
            )
            .map_err(|e| sql_err(&e))?;
        stmt.query_map(params![db, sc, name], |r| {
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

    fn set_grants_on(&self, key: &ObjectKey, grants: Vec<Grant>) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        change_grants(&tx, |g| grant::set_on(g, key, grants))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn grant(&self, grants: Vec<Grant>) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        change_grants(&tx, |g| grant::add_all(g, grants))?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn revoke(&self, revokes: &[Revoke]) -> SfResult<Vec<usize>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        let changed = change_grants(&tx, |g| grant::remove_all(g, revokes))?;
        tx.commit().map_err(|e| sql_err(&e))?;
        Ok(changed)
    }

    fn transfer(&self, transfers: &[NewOwner]) -> SfResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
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
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(|e| sql_err(&e))?;
        reassign_all(&tx, from, to)?;
        tx.commit().map_err(|e| sql_err(&e))
    }

    fn grants(&self) -> SfResult<Vec<Grant>> {
        load_grants(&*self.conn()?, None)
    }
}

/// `002003` unless `table` exists.
fn require_table(tx: &rusqlite::Transaction<'_>, table: (&str, &str, &str)) -> SfResult<()> {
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

/// Appends `parts` to `table`'s partitions.
fn insert_partitions(
    tx: &rusqlite::Transaction<'_>,
    table: (&str, &str, &str),
    parts: Vec<PartitionMeta>,
) -> SfResult<()> {
    let (db, sc, name) = table;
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
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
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
}
