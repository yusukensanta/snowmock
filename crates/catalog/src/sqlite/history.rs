//! The log of the tables' changes (ADR 0022).

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension as _, params};
use snowmock_core::{Clock, SfError, SfResult, Timestamp};

use super::server::{Server, number_of};
use super::{
    StoredColumn, Transaction, columns_json_of, exists, partition, sql_err, stored_columns,
};
use crate::constraint::{Constraint, Renamed, follow};
use crate::history::{
    Author, Cleaning, Definition, Moment, NamedChange, TableChange, TableEvent, TableHistory,
    TransactionEnd,
};
use crate::{PartitionMeta, TableSettings};

/// The triggers run in an older version too, which has no log: SQLite keeps them in
/// the file. This version puts the counter back with each of its own transactions
/// ([`Counted`]), so one that has moved tells of a write that isn't in the log.
///
/// A history has the name of its table, or while that is dropped the kept version.
/// The names that `DROP SCHEMA` and `DROP DATABASE` hide, which begin with a control
/// character, are no change of a table.
///
/// `open` is as in `stream_rows` the mark of the transaction that is open. A
/// partition with a `place` was taken out, and one without was added.
pub(super) const HISTORY_SQL: &str = "
CREATE TABLE IF NOT EXISTS history_clock (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL,
    time    INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS table_histories (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    database      TEXT,
    schema        TEXT,
    tbl           TEXT,
    dropped       INTEGER REFERENCES dropped_tables(id) ON DELETE CASCADE,
    since_version INTEGER NOT NULL,
    since_time    INTEGER NOT NULL,
    unlogged      INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (database, schema, tbl) REFERENCES tables(database, schema, name)
        ON DELETE SET NULL ON UPDATE CASCADE
);
CREATE UNIQUE INDEX IF NOT EXISTS table_histories_of ON table_histories (database, schema, tbl);
CREATE INDEX IF NOT EXISTS table_histories_dropped ON table_histories (dropped);
CREATE INDEX IF NOT EXISTS table_histories_unlogged ON table_histories (id) WHERE unlogged > 0;
CREATE TABLE IF NOT EXISTS table_changes (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    history         INTEGER NOT NULL REFERENCES table_histories(id) ON DELETE CASCADE,
    version         INTEGER,
    committed_on    INTEGER,
    made_on         INTEGER NOT NULL,
    statement       TEXT,
    nameable        INTEGER NOT NULL,
    open            INTEGER,
    event           TEXT,
    old_database    TEXT,
    old_schema      TEXT,
    old_name        TEXT,
    old_columns     TEXT,
    old_constraints TEXT
);
CREATE INDEX IF NOT EXISTS table_changes_of ON table_changes (history, id);
CREATE INDEX IF NOT EXISTS table_changes_defined ON table_changes (id) WHERE old_name IS NOT NULL;
CREATE INDEX IF NOT EXISTS table_changes_by ON table_changes (statement) WHERE statement IS NOT NULL;
CREATE INDEX IF NOT EXISTS table_changes_open ON table_changes (open) WHERE open IS NOT NULL;
CREATE TABLE IF NOT EXISTS changed_partitions (
    id         INTEGER PRIMARY KEY,
    change     INTEGER NOT NULL REFERENCES table_changes(id) ON DELETE CASCADE,
    place      INTEGER,
    path       TEXT NOT NULL,
    row_count  INTEGER,
    bytes      INTEGER,
    created_on INTEGER,
    columns    TEXT
);
CREATE INDEX IF NOT EXISTS changed_partitions_of ON changed_partitions (change);
CREATE TRIGGER IF NOT EXISTS history_unlogged_added AFTER INSERT ON partitions BEGIN
    UPDATE table_histories SET unlogged = unlogged + 1
        WHERE database = NEW.database AND schema = NEW.schema AND tbl = NEW.tbl;
END;
CREATE TRIGGER IF NOT EXISTS history_unlogged_removed AFTER DELETE ON partitions BEGIN
    UPDATE table_histories SET unlogged = unlogged + 1
        WHERE database = OLD.database AND schema = OLD.schema AND tbl = OLD.tbl;
END;
CREATE TRIGGER IF NOT EXISTS history_unlogged_table
    AFTER UPDATE OF database, schema, name, columns, constraints ON tables
    WHEN (NEW.columns IS NOT OLD.columns OR NEW.constraints IS NOT OLD.constraints
            OR NEW.database <> OLD.database OR NEW.schema <> OLD.schema OR NEW.name <> OLD.name)
        AND char(1) NOT IN (substr(NEW.database, 1, 1), substr(OLD.database, 1, 1),
            substr(NEW.schema, 1, 1), substr(OLD.schema, 1, 1))
    BEGIN
    UPDATE table_histories SET unlogged = unlogged + 1
        WHERE database = NEW.database AND schema = NEW.schema AND tbl = NEW.name;
END;
";

type Name<'a> = (&'a str, &'a str, &'a str);

/// The histories that miss a write of an older version, when a transaction of this
/// one begins. What the triggers count in it is logged, and is no miss.
#[derive(Debug, Default)]
pub(super) struct Counted(Vec<i64>);

impl Counted {
    pub(super) fn of(conn: &Connection) -> rusqlite::Result<Self> {
        conn.prepare_cached("SELECT id FROM table_histories WHERE unlogged > 0")
            .and_then(|mut stmt| stmt.query_map([], |r| r.get(0))?.collect())
            .map(Self)
    }

    /// At the end of the transaction.
    pub(super) fn put_back(&self, conn: &Connection) -> rusqlite::Result<()> {
        if self.0.is_empty() {
            return conn
                .prepare_cached("UPDATE table_histories SET unlogged = 0 WHERE unlogged > 0")
                .and_then(|mut stmt| stmt.execute([]))
                .map(drop);
        }
        for id in Self::of(conn)?.0 {
            if !self.0.contains(&id) {
                conn.execute(
                    "UPDATE table_histories SET unlogged = 0 WHERE id = ?1",
                    [id],
                )?;
            }
        }
        Ok(())
    }

    fn misses(&self, history: i64) -> bool {
        self.0.contains(&history)
    }
}

/// What is logged of a change.
#[derive(Debug, Default)]
pub(super) struct Entry {
    pub added: Vec<String>,
    pub removed: Vec<(usize, PartitionMeta)>,
    /// Those that are still in `partitions`, as `removed` by their ids there.
    pub going: Vec<(usize, i64)>,
    pub before: Option<Definition>,
    pub event: Option<TableEvent>,
}

fn moment(version: i64, time: i64) -> Moment {
    Moment {
        version: u64::try_from(version).unwrap_or_default(),
        time: Timestamp::from_micros(time),
    }
}

/// The last moment that was given.
pub(super) fn last(conn: &Connection) -> SfResult<Moment> {
    let found = conn
        .prepare_cached("SELECT version, time FROM history_clock")
        .and_then(|mut stmt| {
            stmt.query_row([], |r| Ok(moment(r.get(0)?, r.get(1)?)))
                .optional()
        })
        .map_err(|e| sql_err(&e))?;
    Ok(found.unwrap_or_default())
}

/// Gives the next moment. The write lock that it takes holds until the commit, so
/// the moments of two servers are in the order of their commits.
fn tick(conn: &Connection, at: Timestamp) -> SfResult<Moment> {
    conn.prepare_cached(
        "INSERT INTO history_clock (id, version, time) VALUES (1, 1, ?1) \
         ON CONFLICT (id) DO UPDATE SET version = version + 1, time = max(time, excluded.time) \
         RETURNING version, time",
    )
    .and_then(|mut stmt| stmt.query_row([at.as_micros()], |r| Ok(moment(r.get(0)?, r.get(1)?))))
    .map_err(|e| sql_err(&e))
}

fn stored(version: u64) -> i64 {
    i64::try_from(version).unwrap_or(i64::MAX)
}

fn find(conn: &Connection, (database, schema, table): Name<'_>) -> SfResult<Option<i64>> {
    conn.prepare_cached(
        "SELECT id FROM table_histories WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
    )
    .and_then(|mut stmt| {
        stmt.query_row([database, schema, table], |r| r.get(0))
            .optional()
    })
    .map_err(|e| sql_err(&e))
}

/// Begins the history of a table, which is known from `since` on.
fn begin(conn: &Connection, (database, schema, table): Name<'_>, since: Moment) -> SfResult<i64> {
    forget(conn, (database, schema, table))?;
    conn.execute(
        "INSERT INTO table_histories (database, schema, tbl, since_version, since_time) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            database,
            schema,
            table,
            stored(since.version),
            since.time.as_micros()
        ],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(conn.last_insert_rowid())
}

/// Begins the history of a table that was just made.
pub(super) fn made(conn: &Connection, table: Name<'_>) -> SfResult<()> {
    let Some(author) = Author::current() else {
        return Ok(());
    };
    let since = tick(conn, author.clock.now())?;
    begin(conn, table, since).map(drop)
}

/// Forgets the history of a table.
fn forget(conn: &Connection, (database, schema, table): Name<'_>) -> SfResult<()> {
    conn.prepare_cached(
        "DELETE FROM table_histories WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
    )
    .and_then(|mut stmt| stmt.execute([database, schema, table]))
    .map(drop)
    .map_err(|e| sql_err(&e))
}

/// Begins the histories of the tables that have none, or whose history misses a
/// write of an older version, and forgets those without a table. What a stopped
/// server left open is in the tables, and is committed now: at the time when it was
/// made, versions were read without it. What one that runs has open is left alone.
/// Then the log is cleaned, also of tables that nobody writes.
pub(super) fn begin_all(tx: &Transaction<'_>, server: &Server, at: Timestamp) -> SfResult<()> {
    let marks: Vec<i64> = tx
        .prepare(
            "SELECT open FROM table_changes WHERE open IS NOT NULL GROUP BY open ORDER BY min(id)",
        )
        .and_then(|mut stmt| stmt.query_map([], |r| r.get(0))?.collect())
        .map_err(|e| sql_err(&e))?;
    if !marks.is_empty() {
        let running = server.running(&marks.iter().copied().map(number_of).collect());
        for mark in marks {
            if !running.contains(&number_of(mark)) {
                commit(tx, mark, at)?;
            }
        }
    }
    let run = |sql: &str| tx.execute(sql, []).map_err(|e| sql_err(&e));
    run("DELETE FROM table_histories WHERE unlogged > 0 OR (tbl IS NULL AND dropped IS NULL)")?;
    for history in all_to_clean(tx, at)? {
        clean(tx, history, at)?;
    }
    let without = "FROM tables t WHERE NOT EXISTS (SELECT 1 FROM table_histories h \
                   WHERE h.database = t.database AND h.schema = t.schema AND h.tbl = t.name)";
    if !exists(tx, &format!("SELECT 1 {without} LIMIT 1"), &[])? {
        return Ok(());
    }
    let since = tick(tx, at)?;
    tx.execute(
        &format!(
            "INSERT INTO table_histories (database, schema, tbl, since_version, since_time) \
             SELECT t.database, t.schema, t.name, ?1, ?2 {without}"
        ),
        params![stored(since.version), since.time.as_micros()],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Whether [`begin_all`] has something to do.
pub(super) fn to_begin(conn: &Connection, at: Timestamp) -> SfResult<bool> {
    if !all_to_clean(conn, at)?.is_empty() {
        return Ok(true);
    }
    exists(
        conn,
        "SELECT 1 FROM table_histories WHERE unlogged > 0 OR (tbl IS NULL AND dropped IS NULL) \
         UNION ALL SELECT 1 FROM table_changes WHERE open IS NOT NULL \
         UNION ALL SELECT 1 FROM tables t WHERE NOT EXISTS (SELECT 1 FROM table_histories h \
             WHERE h.database = t.database AND h.schema = t.schema AND h.tbl = t.name) LIMIT 1",
        &[],
    )
}

/// Logs a change of a live table, which has the name `table` now. Call it in the
/// transaction that makes the change.
pub(super) fn log(
    tx: &Transaction<'_>,
    server: &Server,
    table: Name<'_>,
    entry: &Entry,
) -> SfResult<()> {
    let Some(author) = Author::current() else {
        return forget(tx, table);
    };
    let history = match find(tx, table)? {
        Some(history) if !tx.counted.misses(history) => history,
        // Known from before this change: that is undone, and what was before isn't.
        _ => {
            let since = tick(tx, author.clock.now())?;
            begin(tx, table, since)?
        }
    };
    enter(tx, server, history, entry, &author)?;
    // A table that goes or comes back is left alone.
    match entry.event {
        None => clean(tx, history, author.clock.now()),
        Some(_) => Ok(()),
    }
}

/// Takes the changes of a live table out of the log that are older than its retention
/// period: its own, or that of what it is in. The history is known from the last of them
/// on. Those of an open transaction stay.
fn clean(conn: &Connection, history: i64, now: Timestamp) -> SfResult<()> {
    let Some(until) = to_clean(conn, history, now)? else {
        return Ok(());
    };
    // Before the changes go. An open one has no time.
    conn.execute(
        "UPDATE table_histories SET (since_version, since_time) = \
             (SELECT max(version), max(committed_on) FROM table_changes \
              WHERE history = ?1 AND committed_on < ?2) WHERE id = ?1",
        [history, until.as_micros()],
    )
    .and_then(|_| {
        conn.execute(
            "DELETE FROM table_changes WHERE history = ?1 AND committed_on < ?2",
            [history, until.as_micros()],
        )
    })
    .map(drop)
    .map_err(|e| sql_err(&e))
}

/// Until when [`clean`] would take changes out of a history, if it is time for it.
fn to_clean(conn: &Connection, history: i64, now: Timestamp) -> SfResult<Option<Timestamp>> {
    let first: Option<i64> = conn
        .prepare_cached(
            "SELECT committed_on FROM table_changes \
             WHERE history = ?1 AND committed_on IS NOT NULL ORDER BY id LIMIT 1",
        )
        .and_then(|mut stmt| stmt.query_row([history], |r| r.get(0)).optional())
        .map_err(|e| sql_err(&e))?;
    let is_due = |cleaning: Cleaning| first.is_some_and(|at| at < cleaning.due.as_micros());
    // Nearly always, and without a look at the periods.
    if !is_due(Cleaning::at(now, None)) {
        return Ok(None);
    }
    let found: Option<(Option<String>, Option<u32>)> = conn
        .query_row(
            "SELECT t.settings, coalesce(s.retention_days, d.retention_days) \
             FROM table_histories h \
             JOIN tables t ON t.database = h.database AND t.schema = h.schema AND t.name = h.tbl \
             JOIN schemas s ON s.database = t.database AND s.name = t.schema \
             JOIN databases d ON d.name = t.database WHERE h.id = ?1",
            [history],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some((settings, above)) = found else {
        return Ok(None);
    };
    let settings = settings.and_then(|json| serde_json::from_str::<TableSettings>(&json).ok());
    let own = settings.and_then(|settings| settings.retention_days);
    let cleaning = Cleaning::at(now, own.or(above.map(u64::from)));
    Ok(is_due(cleaning).then_some(cleaning.until))
}

/// The live tables' histories that are to be cleaned. Those in a dropped schema or
/// database, whose hidden name begins with a control character, aren't.
fn all_to_clean(conn: &Connection, now: Timestamp) -> SfResult<Vec<i64>> {
    let live: Vec<i64> = conn
        .prepare(
            "SELECT id FROM table_histories WHERE tbl IS NOT NULL \
             AND char(1) NOT IN (substr(database, 1, 1), substr(schema, 1, 1))",
        )
        .and_then(|mut stmt| stmt.query_map([], |r| r.get(0))?.collect())
        .map_err(|e| sql_err(&e))?;
    let mut found = Vec::new();
    for history in live {
        if to_clean(conn, history, now)?.is_some() {
            found.push(history);
        }
    }
    Ok(found)
}

/// Logs a change of a table that is out of sight, if it has a history: the kept
/// version `dropped`.
pub(super) fn log_kept(
    tx: &Transaction<'_>,
    server: &Server,
    dropped: i64,
    entry: &Entry,
) -> SfResult<()> {
    let found = tx
        .query_row(
            "SELECT id FROM table_histories WHERE dropped = ?1",
            [dropped],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    log_gone(tx, server, found, entry)
}

/// The same for a table in a hidden schema or database.
pub(super) fn log_hidden(
    tx: &Transaction<'_>,
    server: &Server,
    table: Name<'_>,
    entry: &Entry,
) -> SfResult<()> {
    log_gone(tx, server, find(tx, table)?, entry)
}

fn log_gone(
    tx: &Transaction<'_>,
    server: &Server,
    history: Option<i64>,
    entry: &Entry,
) -> SfResult<()> {
    match (history, Author::current()) {
        (Some(history), Some(author)) => enter(tx, server, history, entry, &author),
        (Some(history), None) => tx
            .execute("DELETE FROM table_histories WHERE id = ?1", [history])
            .map(drop)
            .map_err(|e| sql_err(&e)),
        (None, _) => Ok(()),
    }
}

fn enter(
    tx: &Transaction<'_>,
    server: &Server,
    history: i64,
    entry: &Entry,
    author: &Author,
) -> SfResult<()> {
    let now = author.clock.now();
    // DDL doesn't wait for the commit of the transaction.
    let of_rows = entry.before.is_none() && entry.event.is_none();
    let open = match author.transaction.filter(|_| of_rows) {
        Some(mark) => Some(server.mark_to_write(tx, mark)?),
        None => None,
    };
    let committed = match open {
        Some(_) => None,
        None => match joined(tx, author)? {
            Some(moment) => Some(moment),
            None => Some(tick(tx, now)?),
        },
    };
    let before = entry.before.as_ref();
    let old = |at: usize| before.map(|b| b.name[at].as_str());
    let constraints = before.map(|b| serde_json::to_string(&b.constraints));
    let constraints = constraints
        .transpose()
        .map_err(|e| SfError::internal(e.to_string()))?;
    let columns = before.map(|b| columns_json_of(&b.columns)).transpose()?;
    tx.prepare_cached(
        "INSERT INTO table_changes (history, version, committed_on, made_on, statement, nameable, \
             open, event, old_database, old_schema, old_name, old_columns, old_constraints) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )
    .and_then(|mut stmt| {
        stmt.execute(params![
            history,
            committed.map(|m| stored(m.version)),
            committed.map(|m| m.time.as_micros()),
            now.as_micros(),
            author.statement,
            author.nameable,
            open,
            entry.event.map(TableEvent::stored),
            old(0),
            old(1),
            old(2),
            columns,
            constraints
        ])
    })
    .map_err(|e| sql_err(&e))?;
    let change = tx.last_insert_rowid();
    let mut add = tx
        .prepare_cached("INSERT INTO changed_partitions (change, path) VALUES (?1, ?2)")
        .map_err(|e| sql_err(&e))?;
    for path in &entry.added {
        add.execute(params![change, path])
            .map_err(|e| sql_err(&e))?;
    }
    let mut remove = tx
        .prepare_cached(
            "INSERT INTO changed_partitions \
                 (change, place, path, row_count, bytes, created_on, columns) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(|e| sql_err(&e))?;
    for (place, p) in &entry.removed {
        let columns =
            serde_json::to_string(&p.columns).map_err(|e| SfError::internal(e.to_string()))?;
        remove
            .execute(params![
                change,
                i64::try_from(*place).unwrap_or(i64::MAX),
                p.path,
                stored(p.row_count),
                stored(p.bytes),
                p.created_on.as_micros(),
                columns
            ])
            .map_err(|e| sql_err(&e))?;
    }
    let mut take = tx
        .prepare_cached(
            "INSERT INTO changed_partitions \
                 (change, place, path, row_count, bytes, created_on, columns) \
             SELECT ?1, ?2, path, row_count, bytes, created_on, columns \
             FROM partitions WHERE id = ?3",
        )
        .map_err(|e| sql_err(&e))?;
    for (place, id) in &entry.going {
        take.execute(params![
            change,
            i64::try_from(*place).unwrap_or(i64::MAX),
            id
        ])
        .map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// The last version, if the same statement has made it in the same commit: then all that
/// it writes there is one version, as the tables of an `INSERT ALL`.
fn joined(tx: &Transaction<'_>, author: &Author) -> SfResult<Option<Moment>> {
    let Some(statement) = author.statement.as_deref() else {
        return Ok(None);
    };
    tx.prepare_cached(
        "SELECT version, committed_on FROM table_changes \
         WHERE statement = ?1 AND version = (SELECT version FROM history_clock) AND version > ?2 \
         LIMIT 1",
    )
    .and_then(|mut stmt| {
        stmt.query_row(params![statement, tx.joint_from], |r| {
            Ok(moment(r.get(0)?, r.get(1)?))
        })
        .optional()
    })
    .map_err(|e| sql_err(&e))
}

/// Takes the history of a table along when it is dropped: to the kept version
/// `dropped`, or away. Call it before the row of the table goes.
pub(super) fn set_aside(
    tx: &Transaction<'_>,
    server: &Server,
    table: Name<'_>,
    dropped: Option<i64>,
) -> SfResult<()> {
    let (database, schema, name) = table;
    let Some(dropped) = dropped else {
        return forget(tx, table);
    };
    let event = Entry {
        event: Some(TableEvent::Dropped),
        ..Entry::default()
    };
    log(tx, server, table, &event)?;
    // Without the name from here on: the partitions go with the table, and that is
    // no change of it.
    tx.execute(
        "UPDATE table_histories SET dropped = ?4, database = NULL, schema = NULL, tbl = NULL \
         WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
        params![database, schema, name, dropped],
    )
    .map(drop)
    .map_err(|e| sql_err(&e))
}

/// Links the history of the kept version `dropped` to the table that it is again.
/// Call it when that has its partitions, and before the kept version goes.
pub(super) fn restore(
    tx: &Transaction<'_>,
    server: &Server,
    table: Name<'_>,
    dropped: i64,
) -> SfResult<()> {
    let (database, schema, name) = table;
    tx.execute(
        "UPDATE table_histories SET database = ?1, schema = ?2, tbl = ?3, dropped = NULL \
         WHERE dropped = ?4",
        params![database, schema, name, dropped],
    )
    .map_err(|e| sql_err(&e))?;
    let event = Entry {
        event: Some(TableEvent::Restored),
        ..Entry::default()
    };
    log(tx, server, table, &event)
}

/// Has the definitions in the log refer to a renamed table, key or sequence too:
/// `change` says whether it has changed one.
fn rewrite(
    conn: &Connection,
    change: &mut dyn FnMut(&mut Vec<StoredColumn>, &mut Vec<Constraint>) -> bool,
) -> SfResult<()> {
    let found: Vec<(i64, String, String)> = conn
        .prepare(
            "SELECT id, old_columns, old_constraints FROM table_changes WHERE old_name IS NOT NULL",
        )
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .map_err(|e| sql_err(&e))?;
    let bad = |e: serde_json::Error| SfError::internal(format!("bad JSON in the log: {e}"));
    for (id, columns, constraints) in found {
        let mut columns: Vec<StoredColumn> = serde_json::from_str(&columns).map_err(bad)?;
        let mut constraints: Vec<Constraint> = serde_json::from_str(&constraints).map_err(bad)?;
        if change(&mut columns, &mut constraints) {
            conn.execute(
                "UPDATE table_changes SET old_columns = ?2, old_constraints = ?3 WHERE id = ?1",
                params![
                    id,
                    serde_json::to_string(&columns).map_err(bad)?,
                    serde_json::to_string(&constraints).map_err(bad)?
                ],
            )
            .map_err(|e| sql_err(&e))?;
        }
    }
    Ok(())
}

pub(super) fn follow_renamed(conn: &Connection, renamed: &Renamed) -> SfResult<()> {
    rewrite(conn, &mut |_, constraints| follow(constraints, renamed))
}

pub(super) fn replace_defaults(conn: &Connection, old: &str, new: &str) -> SfResult<()> {
    rewrite(conn, &mut |columns, _| {
        let mut changed = false;
        for column in columns {
            if column.default.as_deref() == Some(old) {
                column.default = Some(new.to_string());
                changed = true;
            }
        }
        changed
    })
}

/// Whether the log has a change of the open transaction with this mark.
pub(super) fn has_open(conn: &Connection, server: &Server, mark: u32) -> SfResult<bool> {
    let Some(mark) = server.mark(mark)? else {
        return Ok(false);
    };
    exists(
        conn,
        "SELECT 1 FROM table_changes WHERE open = ?1 LIMIT 1",
        &[&mark],
    )
}

/// Ends a transaction in the log.
pub(super) fn settle(
    conn: &Connection,
    server: &Server,
    mark: u32,
    clock: &dyn Clock,
    end: &TransactionEnd<'_>,
) -> SfResult<Option<Moment>> {
    let mark = server.mark_to_write(conn, mark)?;
    if let TransactionEnd::RolledBack { kept } = end {
        // What undid the changes has the mark too, and is no change beside them.
        let histories: Vec<(i64, i64)> = conn
            .prepare(
                "SELECT h.id, coalesce(t.created_on, d.created_on, 0) FROM table_histories h \
                 LEFT JOIN tables t ON t.database = h.database AND t.schema = h.schema \
                     AND t.name = h.tbl \
                 LEFT JOIN dropped_tables d ON d.id = h.dropped \
                 WHERE h.id IN (SELECT history FROM table_changes WHERE open = ?1)",
            )
            .and_then(|mut stmt| {
                stmt.query_map([mark], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .map_err(|e| sql_err(&e))?;
        for (history, made) in histories {
            if !kept.contains(&Timestamp::from_micros(made)) {
                conn.execute(
                    "DELETE FROM table_changes WHERE open = ?1 AND history = ?2",
                    [mark, history],
                )
                .map_err(|e| sql_err(&e))?;
            }
        }
    }
    commit(conn, mark, clock.now())
}

/// Gives the changes with this mark a version.
fn commit(conn: &Connection, mark: i64, at: Timestamp) -> SfResult<Option<Moment>> {
    if !exists(
        conn,
        "SELECT 1 FROM table_changes WHERE open = ?1 LIMIT 1",
        &[&mark],
    )? {
        return Ok(None);
    }
    let committed = tick(conn, at)?;
    conn.execute(
        "UPDATE table_changes SET open = NULL, version = ?2, committed_on = ?3 WHERE open = ?1",
        params![mark, stored(committed.version), committed.time.as_micros()],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(Some(committed))
}

/// What is known of a live table's past; `None` when it has no history or one that
/// misses a write of an older version.
pub(super) fn read(
    conn: &Connection,
    server: &Server,
    table: Name<'_>,
) -> SfResult<Option<TableHistory>> {
    let (database, schema, name) = table;
    let of = "database = ?1 AND schema = ?2 AND tbl = ?3";
    read_where(conn, server, of, &[&database, &schema, &name])
}

/// The same for the kept version `dropped`.
pub(super) fn read_kept(
    conn: &Connection,
    server: &Server,
    dropped: i64,
) -> SfResult<Option<TableHistory>> {
    read_where(conn, server, "dropped = ?1", &[&dropped])
}

fn read_where(
    conn: &Connection,
    server: &Server,
    of: &str,
    args: &[&dyn rusqlite::ToSql],
) -> SfResult<Option<TableHistory>> {
    let found: Option<(i64, Moment)> = conn
        .query_row(
            &format!(
                "SELECT id, since_version, since_time FROM table_histories \
                 WHERE {of} AND unlogged = 0"
            ),
            args,
            |r| Ok((r.get(0)?, moment(r.get(1)?, r.get(2)?))),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some((history, since)) = found else {
        return Ok(None);
    };
    let mut partitions = changed_partitions(conn, history)?;
    let mut changes = Vec::new();
    for raw in raw_changes(conn, history)? {
        let of_it = partitions.remove(&raw.id).unwrap_or_default();
        changes.push(raw.read(server, of_it)?);
    }
    Ok(Some(TableHistory { since, changes }))
}

/// What a change added, and what it took out with the places.
type Changed = (Vec<String>, Vec<(usize, PartitionMeta)>);

/// The partitions of every change of a history, by the change.
fn changed_partitions(conn: &Connection, history: i64) -> SfResult<BTreeMap<i64, Changed>> {
    let mut stmt = conn
        .prepare(
            "SELECT change, place, path, row_count, bytes, created_on, columns \
             FROM changed_partitions \
             WHERE change IN (SELECT id FROM table_changes WHERE history = ?1) ORDER BY id",
        )
        .map_err(|e| sql_err(&e))?;
    let mut rows = stmt.query([history]).map_err(|e| sql_err(&e))?;
    let mut all: BTreeMap<i64, Changed> = BTreeMap::new();
    while let Some(row) = rows.next().map_err(|e| sql_err(&e))? {
        let read = || -> rusqlite::Result<_> {
            let place: Option<i64> = row.get(1)?;
            let path: String = row.get(2)?;
            let Some(place) = place else {
                return Ok((row.get(0)?, path, None));
            };
            let rest = (row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?);
            Ok((row.get(0)?, path, Some((place, rest))))
        };
        let (change, path, taken) = read().map_err(|e| sql_err(&e))?;
        let (added, removed) = all.entry(change).or_default();
        match taken {
            None => added.push(path),
            Some((place, (rows, bytes, made, columns))) => {
                let part = partition((path, rows, bytes, made, columns))?;
                removed.push((usize::try_from(place).unwrap_or(0), part));
            }
        }
    }
    Ok(all)
}

/// What the log has of a statement.
pub(super) fn named(conn: &Connection, statement: &str) -> SfResult<Option<NamedChange>> {
    conn.prepare_cached(
        "SELECT max(nameable), count(*) = count(version), min(version), max(version), \
         max(committed_on) FROM table_changes WHERE statement = ?1 HAVING count(*) > 0",
    )
    .and_then(|mut stmt| {
        stmt.query_row([statement], |r| {
            let all = r.get::<_, bool>(1)?;
            let committed = match (r.get::<_, Option<i64>>(2)?, r.get(3)?, r.get(4)?) {
                (Some(first), Some(last), Some(time)) if all => {
                    Some((moment(first, time).version, moment(last, time)))
                }
                _ => None,
            };
            Ok(NamedChange {
                nameable: r.get(0)?,
                committed,
            })
        })
        .optional()
    })
    .map_err(|e| sql_err(&e))
}

/// A row of `table_changes`.
struct Raw {
    id: i64,
    committed: Option<Moment>,
    made_on: i64,
    statement: Option<String>,
    nameable: bool,
    open: Option<i64>,
    event: Option<String>,
    before: Option<([String; 3], String, String)>,
}

fn raw_changes(conn: &Connection, history: i64) -> SfResult<Vec<Raw>> {
    conn.prepare(
        "SELECT id, version, committed_on, made_on, statement, nameable, open, event, \
             old_database, old_schema, old_name, old_columns, old_constraints \
         FROM table_changes WHERE history = ?1 ORDER BY id",
    )
    .and_then(|mut stmt| {
        stmt.query_map([history], |r| {
            let committed = match (r.get(1)?, r.get(2)?) {
                (Some(version), Some(time)) => Some(moment(version, time)),
                _ => None,
            };
            let old: Option<String> = r.get(10)?;
            Ok(Raw {
                id: r.get(0)?,
                committed,
                made_on: r.get(3)?,
                statement: r.get(4)?,
                nameable: r.get(5)?,
                open: r.get(6)?,
                event: r.get(7)?,
                before: match old {
                    Some(name) => Some(([r.get(8)?, r.get(9)?, name], r.get(11)?, r.get(12)?)),
                    None => None,
                },
            })
        })?
        .collect()
    })
    .map_err(|e| sql_err(&e))
}

impl Raw {
    fn read(self, server: &Server, (added, removed): Changed) -> SfResult<TableChange> {
        let before = self.before.map(|(name, columns, constraints)| {
            let constraints = serde_json::from_str(&constraints)
                .map_err(|e| SfError::internal(format!("bad JSON in the log: {e}")))?;
            Ok::<_, SfError>(Definition {
                columns: stored_columns(&columns, &name[2])?,
                name,
                constraints,
            })
        });
        Ok(TableChange {
            made_on: Timestamp::from_micros(self.made_on),
            committed: self.committed,
            transaction: match self.open {
                Some(mark) => server.transaction_of(mark)?,
                None => None,
            },
            statement: self.statement,
            nameable: self.nameable,
            added,
            removed,
            before: before.transpose()?,
            event: self.event.as_deref().and_then(TableEvent::read),
        })
    }
}
