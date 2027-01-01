//! The log of added rows, its sources and the offsets of streams (ADR 0020).

use rusqlite::{
    Connection, OptionalExtension as _, Transaction as Immediate, TransactionBehavior, params,
};
use snowmock_core::{SfError, SfResult, Timestamp};

use super::server::{Server, number_of, take_write_lock};
use super::{HIDDEN, PARTITION_COLUMNS, exists, read_partitions, sql_err};
use crate::object::ObjectKey;
use crate::partition::PartitionMeta;
use crate::stream_log::{Added, StreamId, StreamOffset, StreamRead, StreamRows};

/// The triggers run in an older version too, which has no log: SQLite keeps
/// them in the file. This version puts the counter back ([`Count`]).
///
/// `dropped` is emptied with the kept version of the table, whose id SQLite
/// can give to another one afterwards.
///
/// `open` is the mark of the open transaction that wrote an entry, with the
/// number of its server in the upper half ([`Server::mark`]).
pub(super) const STREAMS_SQL: &str = "
CREATE TABLE IF NOT EXISTS stream_sources (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    database TEXT,
    schema   TEXT,
    tbl      TEXT,
    dropped  INTEGER REFERENCES dropped_tables(id) ON DELETE SET NULL,
    unlogged INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (database, schema, tbl) REFERENCES tables(database, schema, name)
        ON DELETE SET NULL ON UPDATE CASCADE
);
CREATE UNIQUE INDEX IF NOT EXISTS stream_sources_of ON stream_sources (database, schema, tbl);
CREATE INDEX IF NOT EXISTS stream_sources_dropped ON stream_sources (dropped);
CREATE TABLE IF NOT EXISTS stream_rows (
    position   INTEGER PRIMARY KEY AUTOINCREMENT,
    source     INTEGER NOT NULL REFERENCES stream_sources(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    row_count  INTEGER NOT NULL,
    bytes      INTEGER NOT NULL,
    created_on INTEGER NOT NULL,
    columns    TEXT NOT NULL,
    open       INTEGER
);
CREATE INDEX IF NOT EXISTS stream_rows_of ON stream_rows (source, position);
CREATE INDEX IF NOT EXISTS stream_rows_open ON stream_rows (open) WHERE open IS NOT NULL;
CREATE TABLE IF NOT EXISTS stream_offsets (
    stream   INTEGER PRIMARY KEY REFERENCES objects(id) ON DELETE CASCADE,
    source   INTEGER NOT NULL REFERENCES stream_sources(id),
    position INTEGER NOT NULL,
    unlogged INTEGER NOT NULL,
    moved_on INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS stream_offsets_of ON stream_offsets (source, position);
CREATE INDEX IF NOT EXISTS tables_made ON tables (created_on);
CREATE INDEX IF NOT EXISTS dropped_tables_made ON dropped_tables (created_on);
CREATE TRIGGER IF NOT EXISTS stream_unlogged_rows AFTER INSERT ON partitions BEGIN
    UPDATE stream_sources SET unlogged = unlogged + 1
        WHERE database = NEW.database AND schema = NEW.schema AND tbl = NEW.tbl;
END;
CREATE TRIGGER IF NOT EXISTS stream_unlogged_columns AFTER UPDATE OF columns ON tables
    WHEN NEW.columns IS NOT OLD.columns BEGIN
    UPDATE stream_sources SET unlogged = unlogged + 1
        WHERE database = NEW.database AND schema = NEW.schema AND tbl = NEW.name;
END;
";

/// The offsets that open transactions of this server have moved, with what is
/// needed to put them back, and the entries that such a transaction still
/// reads. They are the connection's: they go with it, and an offset that a
/// stopped server moved stays where it is, as the rows do that it was moved
/// for (ADR 0020).
///
/// The entries are here too because another server on the directory doesn't
/// know that they are needed.
pub(super) const MOVED_SQL: &str = "
CREATE TEMP TABLE stream_moves (
    id       INTEGER PRIMARY KEY,
    mark     INTEGER NOT NULL,
    stream   INTEGER NOT NULL,
    database TEXT NOT NULL,
    schema   TEXT NOT NULL,
    name     TEXT NOT NULL,
    made     INTEGER NOT NULL,
    source   INTEGER NOT NULL,
    old      INTEGER NOT NULL,
    new      INTEGER NOT NULL,
    moved_on INTEGER NOT NULL
);
CREATE TEMP TABLE stream_moved_rows (
    move       INTEGER NOT NULL,
    position   INTEGER NOT NULL,
    path       TEXT NOT NULL,
    row_count  INTEGER NOT NULL,
    bytes      INTEGER NOT NULL,
    created_on INTEGER NOT NULL,
    columns    TEXT NOT NULL
);
";

type Name<'a> = (&'a str, &'a str, &'a str);

fn source_of(conn: &Connection, (database, schema, table): Name<'_>) -> SfResult<Option<i64>> {
    conn.prepare_cached(
        "SELECT id FROM stream_sources WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
    )
    .and_then(|mut stmt| {
        stmt.query_row([database, schema, table], |r| r.get(0))
            .optional()
    })
    .map_err(|e| sql_err(&e))
}

/// The source of a table, made if there is none.
fn make_source(conn: &Connection, table: Name<'_>) -> SfResult<i64> {
    if let Some(id) = source_of(conn, table)? {
        return Ok(id);
    }
    let (database, schema, name) = table;
    conn.execute(
        "INSERT INTO stream_sources (database, schema, tbl) VALUES (?1, ?2, ?3)",
        [database, schema, name],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(conn.last_insert_rowid())
}

/// The counter of a source before a change of this version, which raises it as
/// one of an older version does.
#[must_use]
pub(super) struct Count(Option<(i64, i64)>);

impl Count {
    pub(super) fn of(conn: &Connection, (database, schema, table): Name<'_>) -> SfResult<Self> {
        conn.prepare_cached(
            "SELECT id, unlogged FROM stream_sources \
             WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
        )
        .and_then(|mut stmt| {
            stmt.query_row([database, schema, table], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
        })
        .map(Self)
        .map_err(|e| sql_err(&e))
    }

    /// To what it was, and not to what a stream has: that would hide what an
    /// older version wrote.
    pub(super) fn put_back(self, conn: &Connection) -> SfResult<()> {
        if let Some((id, unlogged)) = self.0 {
            conn.execute(
                "UPDATE stream_sources SET unlogged = ?2 WHERE id = ?1",
                [id, unlogged],
            )
            .map_err(|e| sql_err(&e))?;
        }
        Ok(())
    }
}

/// An entry of an open transaction for a table that has no stream. Nearly
/// every one is, and nobody needs the entry unless a stream is made before the
/// transaction commits. So it is held here, and a `COMMIT` has nothing to
/// write. [`flush`] puts it in the file when one is made.
///
/// It knows its table by the time that was made, as a transaction does: another
/// session or another server can rename the table, or put another one in its
/// place. The time tells nothing once another table was made at the same
/// moment, so the entry is written before that ([`flush_made`]) or at once,
/// and its source follows the table. If another server makes that table, the
/// entry reaches no stream while both are there: a missing row is better than
/// a wrong one. (Only if this one is then dropped without being kept, the other
/// one is taken for it.)
#[derive(Debug, Clone)]
pub(super) struct Held {
    mark: u32,
    made: i64,
    part: PartitionMeta,
}

impl Held {
    /// Whether the transaction with this mark wrote it.
    pub(super) const fn of(&self, mark: u32) -> bool {
        self.mark == mark
    }

    /// What `sql` selects for the table.
    fn find<T>(
        &self,
        conn: &Connection,
        sql: &str,
        read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> SfResult<Option<T>> {
        conn.prepare_cached(sql)
            .and_then(|mut stmt| stmt.query_row([self.made], read).optional())
            .map_err(|e| sql_err(&e))
    }

    /// The name that the table has now, if no other table was made at that
    /// moment.
    fn name(&self, conn: &Connection) -> SfResult<Option<[String; 3]>> {
        self.find(
            conn,
            "SELECT database, schema, name FROM tables WHERE created_on = ?1 \
             AND (SELECT count(*) FROM tables WHERE created_on = ?1) \
                 + (SELECT count(*) FROM dropped_tables WHERE created_on = ?1) = 1",
            |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]),
        )
    }

    /// Whether the table is `table` now.
    fn is_of(&self, conn: &Connection, (database, schema, name): Name<'_>) -> SfResult<bool> {
        let now = self.name(conn)?;
        Ok(now.is_some_and(|now| now == [database, schema, name]))
    }

    /// The source of the table, also of one that was dropped and can come back.
    fn source(&self, conn: &Connection) -> SfResult<Option<i64>> {
        if let Some([database, schema, name]) = self.name(conn)? {
            return source_of(conn, (&database, &schema, &name));
        }
        self.find(
            conn,
            "SELECT s.id FROM stream_sources s JOIN dropped_tables d ON d.id = s.dropped \
             WHERE d.created_on = ?1 \
             AND (SELECT count(*) FROM tables WHERE created_on = ?1) \
                 + (SELECT count(*) FROM dropped_tables WHERE created_on = ?1) = 1",
            |r| r.get(0),
        )
    }
}

/// Enters those of `parts` that `added` names. In a transaction each table is
/// logged, because a stream on it can be made before the transaction commits;
/// what is given back is for a table without one, to be held.
pub(super) fn log(
    conn: &Connection,
    table: Name<'_>,
    parts: &[PartitionMeta],
    added: &Added,
    server: &Server,
) -> SfResult<Vec<Held>> {
    if added.paths().is_empty() {
        return Ok(Vec::new());
    }
    let Some(source) = source_of(conn, table)? else {
        let Some(mark) = added.transaction() else {
            return Ok(Vec::new());
        };
        let (database, schema, name) = table;
        let (made, tables_made): (i64, i64) = conn
            .prepare_cached(
                "SELECT t.created_on, \
                     (SELECT count(*) FROM tables WHERE created_on = t.created_on) \
                     + (SELECT count(*) FROM dropped_tables WHERE created_on = t.created_on) \
                 FROM tables t WHERE t.database = ?1 AND t.schema = ?2 AND t.name = ?3",
            )
            .and_then(|mut stmt| {
                stmt.query_row([database, schema, name], |r| Ok((r.get(0)?, r.get(1)?)))
            })
            .map_err(|e| sql_err(&e))?;
        if tables_made > 1 {
            let open = server.mark_to_write(conn, mark)?;
            let source = make_source(conn, (database, schema, name))?;
            for part in added.among(parts) {
                enter(conn, source, part, Some(open))?;
            }
            return Ok(Vec::new());
        }
        let held = added.among(parts).map(|part| Held {
            mark,
            made,
            part: part.clone(),
        });
        return Ok(held.collect());
    };
    let open = match added.transaction() {
        Some(mark) => Some(server.mark_to_write(conn, mark)?),
        None => None,
    };
    for part in added.among(parts) {
        enter(conn, source, part, open)?;
    }
    Ok(Vec::new())
}

fn enter(conn: &Connection, source: i64, p: &PartitionMeta, open: Option<i64>) -> SfResult<()> {
    let columns =
        serde_json::to_string(&p.columns).map_err(|e| SfError::internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO stream_rows (source, path, row_count, bytes, created_on, columns, open) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            source,
            p.path,
            i64::try_from(p.row_count).unwrap_or(i64::MAX),
            i64::try_from(p.bytes).unwrap_or(i64::MAX),
            p.created_on.as_micros(),
            columns,
            open
        ],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Writes the held entries of `table` to the file, because a stream is made on
/// it. Gives back those of other tables.
pub(super) fn flush(
    conn: &Connection,
    server: &Server,
    table: Name<'_>,
    held: &[Held],
) -> SfResult<Vec<Held>> {
    let mut rest = Vec::new();
    for h in held {
        if h.is_of(conn, table)? {
            let open = server.mark_to_write(conn, h.mark)?;
            let source = make_source(conn, table)?;
            enter(conn, source, &h.part, Some(open))?;
        } else {
            rest.push(h.clone());
        }
    }
    Ok(rest)
}

/// Writes the held entries of the table that was made at `made` to the file,
/// because another one is about to be made with that time. Gives back the
/// others, or nothing when there is no such entry.
pub(super) fn flush_made(
    conn: &Connection,
    server: &Server,
    made: Timestamp,
    held: &[Held],
) -> SfResult<Option<Vec<Held>>> {
    let made = made.as_micros();
    let (same, rest): (Vec<_>, Vec<_>) = held.iter().partition(|h| h.made == made);
    let Some(first) = same.first() else {
        return Ok(None);
    };
    let source = match (first.source(conn)?, first.name(conn)?) {
        (Some(source), _) => Some(source),
        (None, Some([database, schema, name])) => {
            Some(make_source(conn, (&database, &schema, &name))?)
        }
        (None, None) => make_source_of_dropped(conn, made)?,
    };
    // Without one the table is gone for good, or another server has made one
    // with that time already: its rows are for no stream.
    if let Some(source) = source {
        for h in same {
            let open = server.mark_to_write(conn, h.mark)?;
            enter(conn, source, &h.part, Some(open))?;
        }
    }
    Ok(Some(rest.into_iter().cloned().collect()))
}

/// A source for the kept version of the only table that was made at `made`.
fn make_source_of_dropped(conn: &Connection, made: i64) -> SfResult<Option<i64>> {
    let inserted = conn
        .execute(
            "INSERT INTO stream_sources (dropped) SELECT id FROM dropped_tables \
             WHERE created_on = ?1 \
             AND (SELECT count(*) FROM tables WHERE created_on = ?1) \
                 + (SELECT count(*) FROM dropped_tables WHERE created_on = ?1) = 1",
            [made],
        )
        .map_err(|e| sql_err(&e))?;
    Ok((inserted == 1).then(|| conn.last_insert_rowid()))
}

/// The id of a live stream.
fn stream_id(conn: &Connection, [database, schema, name]: [&str; 3]) -> SfResult<Option<i64>> {
    conn.query_row(
        "SELECT id FROM objects WHERE kind = 'STREAM' AND database = ?1 AND schema = ?2 \
         AND name = ?3 AND dropped_on IS NULL",
        [database, schema, name],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// Gives the stream the end of the log as its offset.
pub(super) fn start(
    conn: &Connection,
    stream: [&str; 3],
    table: Name<'_>,
    at: Timestamp,
) -> SfResult<()> {
    let Some(stream) = stream_id(conn, stream)? else {
        return Err(SfError::internal("a stream that isn't there has no offset"));
    };
    let source = make_source(conn, table)?;
    // The last position that was given, also when its entry is gone.
    conn.execute(
        "INSERT OR REPLACE INTO stream_offsets (stream, source, position, unlogged, moved_on) \
         SELECT ?1, id, ifnull((SELECT seq FROM sqlite_sequence WHERE name = 'stream_rows'), 0), \
                unlogged, ?3 \
         FROM stream_sources WHERE id = ?2",
        params![stream, source, at.as_micros()],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// An offset while the row of its stream is written anew.
pub(super) struct Kept(Option<(i64, i64, i64, i64)>);

impl Kept {
    /// The offset of the object with this id, if it has one.
    pub(super) fn of(conn: &Connection, object: i64) -> SfResult<Self> {
        conn.query_row(
            "SELECT source, position, unlogged, moved_on FROM stream_offsets WHERE stream = ?1",
            [object],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map(Self)
        .map_err(|e| sql_err(&e))
    }

    pub(super) fn give_to(self, conn: &Connection, object: i64) -> SfResult<()> {
        if let Some((source, position, unlogged, moved_on)) = self.0 {
            conn.execute(
                "INSERT INTO stream_offsets (stream, source, position, unlogged, moved_on) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                [object, source, position, unlogged, moved_on],
            )
            .map_err(|e| sql_err(&e))?;
        }
        Ok(())
    }
}

/// Deletes the offset of a dropped or replaced stream, whose row stays.
pub(super) fn end(conn: &Connection, object: i64) -> SfResult<()> {
    let Kept(Some((source, ..))) = Kept::of(conn, object)? else {
        return Ok(());
    };
    conn.execute("DELETE FROM stream_offsets WHERE stream = ?1", [object])
        .map_err(|e| sql_err(&e))?;
    purge(conn, source)
}

/// Deletes the entries of a source that no stream and no open transaction
/// needs any more, and the source when nothing is left of it.
fn purge(conn: &Connection, source: i64) -> SfResult<()> {
    for sql in [
        "DELETE FROM stream_rows WHERE source = ?1 AND open IS NULL AND position <= \
             ifnull((SELECT min(position) FROM \
                        (SELECT position FROM stream_offsets WHERE source = ?1 \
                         UNION ALL SELECT old FROM temp.stream_moves WHERE source = ?1)), \
                    9223372036854775807)",
        "DELETE FROM stream_sources WHERE id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM stream_offsets WHERE source = ?1) \
             AND NOT EXISTS (SELECT 1 FROM stream_rows WHERE source = ?1)",
    ] {
        conn.execute(sql, [source]).map_err(|e| sql_err(&e))?;
    }
    Ok(())
}

/// The numbers that `sql` selects.
fn numbers(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> SfResult<Vec<i64>> {
    conn.prepare_cached(sql)
        .and_then(|mut stmt| {
            stmt.query_map(args, |r| r.get(0))
                .and_then(Iterator::collect)
        })
        .map_err(|e| sql_err(&e))
}

/// Whether [`settle`] has anything to do for this transaction.
pub(super) fn to_settle(
    conn: &Connection,
    server: &Server,
    mark: u32,
    held: &[&Held],
) -> SfResult<bool> {
    if let Some(mark) = server.mark(mark)?
        && exists(conn, "SELECT 1 FROM stream_rows WHERE open = ?1", &[&mark])?
    {
        return Ok(true);
    }
    for h in held {
        if h.source(conn)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ends a transaction in the log: the entries of `undone` go, and the others
/// get a new position at the end, behind each offset that was set meanwhile.
///
/// `held` are the entries of the transaction that aren't in the file. They
/// matter only when another server made a stream on their table meanwhile.
pub(super) fn settle(
    conn: &Connection,
    server: &Server,
    mark: u32,
    undone: &[String],
    held: &[&Held],
) -> SfResult<()> {
    take_write_lock(conn)?;
    let mark = server.mark_to_write(conn, mark)?;
    for h in held.iter().filter(|h| !undone.contains(&h.part.path)) {
        if let Some(source) = h.source(conn)? {
            enter(conn, source, &h.part, Some(mark))?;
        }
    }
    let sources = numbers(
        conn,
        "SELECT DISTINCT source FROM stream_rows WHERE open = ?1",
        [mark],
    )?;
    if sources.is_empty() {
        return Ok(());
    }
    for path in undone {
        conn.execute(
            "DELETE FROM stream_rows WHERE open = ?1 AND path = ?2",
            params![mark, path],
        )
        .map_err(|e| sql_err(&e))?;
    }
    add_at_the_end(conn, mark)?;
    sources.into_iter().try_for_each(|id| purge(conn, id))
}

/// Gives the entries with this mark new positions, without it.
fn add_at_the_end(conn: &Connection, mark: i64) -> SfResult<()> {
    let sql = format!(
        "INSERT INTO stream_rows (source, {PARTITION_COLUMNS}) \
         SELECT source, {PARTITION_COLUMNS} FROM stream_rows WHERE open = ?1 ORDER BY position"
    );
    conn.execute(&sql, [mark])
        .and_then(|_| conn.execute("DELETE FROM stream_rows WHERE open = ?1", [mark]))
        .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Puts the log in order when a server starts. What a stopped one left open is
/// in the tables, so it is added now. What one that runs has open is left
/// alone. An older version that dropped or replaced a stream left its offset,
/// which would hold the log for ever.
pub(super) fn open(conn: &Connection, server: &Server) -> SfResult<()> {
    let any = "SELECT 1 FROM stream_rows WHERE open IS NOT NULL \
               UNION ALL SELECT 1 FROM stream_offsets \
                   WHERE stream IN (SELECT id FROM objects WHERE dropped_on IS NOT NULL) \
               UNION ALL SELECT 1 FROM stream_sources \
                   WHERE id NOT IN (SELECT source FROM stream_offsets) \
               UNION ALL SELECT 1 FROM stream_sources s WHERE EXISTS \
                   (SELECT 1 FROM stream_rows WHERE source = s.id AND open IS NULL AND position <= \
                       (SELECT min(position) FROM stream_offsets WHERE source = s.id))";
    // Nearly always there is nothing to do, and nobody is waited for.
    if !server.any_file() && !exists(conn, any, &[])? {
        return Ok(());
    }
    // From the start with the write lock: nobody else writes entries, or makes
    // or takes away the files of servers, until this is done. A transaction
    // that reads first fails at once where this waits.
    let tx =
        Immediate::new_unchecked(conn, TransactionBehavior::Immediate).map_err(|e| sql_err(&e))?;
    let marks = "SELECT open FROM stream_rows WHERE open IS NOT NULL \
                 GROUP BY open ORDER BY min(position)";
    let marks = numbers(&tx, marks, [])?;
    let running = server.running(&marks.iter().copied().map(number_of).collect());
    for mark in marks {
        if !running.contains(&number_of(mark)) {
            add_at_the_end(&tx, mark)?;
        }
    }
    tx.execute(
        "DELETE FROM stream_offsets WHERE stream IN \
             (SELECT id FROM objects WHERE dropped_on IS NOT NULL)",
        [],
    )
    .map_err(|e| sql_err(&e))?;
    for source in numbers(&tx, "SELECT id FROM stream_sources", [])? {
        purge(&tx, source)?;
    }
    tx.commit().map_err(|e| sql_err(&e))
}

/// Remembers with the source of a table which kept version it is. The name goes
/// with the row of the table.
pub(super) fn set_aside(conn: &Connection, table: Name<'_>, version: i64) -> SfResult<()> {
    let (database, schema, name) = table;
    conn.execute(
        "UPDATE stream_sources SET dropped = ?4 WHERE database = ?1 AND schema = ?2 AND tbl = ?3",
        params![database, schema, name, version],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Links the source of a kept version to the table that it is again. Call it
/// when the table has its partitions, and before the kept version goes.
pub(super) fn restore(conn: &Connection, table: Name<'_>, version: i64) -> SfResult<()> {
    let (database, schema, name) = table;
    conn.execute(
        "UPDATE stream_sources SET database = ?1, schema = ?2, tbl = ?3, dropped = NULL \
         WHERE dropped = ?4",
        params![database, schema, name, version],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// The last position that was given, also when its entry is gone.
pub(super) fn last_position(conn: &Connection) -> SfResult<u64> {
    let last: Option<i64> = conn
        .prepare_cached("SELECT seq FROM sqlite_sequence WHERE name = 'stream_rows'")
        .and_then(|mut stmt| stmt.query_row([], |r| r.get(0)).optional())
        .map_err(|e| sql_err(&e))?;
    Ok(last.and_then(|at| u64::try_from(at).ok()).unwrap_or(0))
}

/// What an open transaction has moved.
struct Move {
    id: i64,
    mark: u32,
    /// The id of the stream, which [`follow`] keeps up with it.
    stream: i64,
    /// The stream as the transaction knows it.
    known: StreamId,
    source: i64,
    old: i64,
    new: i64,
    moved_on: i64,
}

impl Move {
    fn all(conn: &Connection, place: &str, args: impl rusqlite::Params) -> SfResult<Vec<Self>> {
        let sql = format!(
            "SELECT id, mark, stream, database, schema, name, made, source, old, new, moved_on \
             FROM temp.stream_moves WHERE {place}"
        );
        conn.prepare_cached(&sql)
            .and_then(|mut stmt| {
                stmt.query_map(args, |r| {
                    let key = ObjectKey {
                        kind: "STREAM".to_string(),
                        database: Some(r.get(3)?),
                        schema: Some(r.get(4)?),
                        name: r.get(5)?,
                        signature: String::new(),
                    };
                    Ok(Self {
                        id: r.get(0)?,
                        mark: r.get(1)?,
                        stream: r.get(2)?,
                        known: StreamId {
                            key,
                            made: Timestamp::from_micros(r.get(6)?),
                        },
                        source: r.get(7)?,
                        old: r.get(8)?,
                        new: r.get(9)?,
                        moved_on: r.get(10)?,
                    })
                })
                .and_then(Iterator::collect)
            })
            .map_err(|e| sql_err(&e))
    }

    /// That of the stream with this id, by the transaction with this mark if it
    /// has moved it, and else by another one.
    fn of(conn: &Connection, mark: Option<u32>, stream: i64) -> SfResult<Option<Self>> {
        for moved in Self::all(conn, "true ORDER BY mark IS NOT ?1, id", [mark])? {
            if moved.stream_now(conn)?.is_some_and(|(id, _)| id == stream) {
                return Ok(Some(moved));
            }
        }
        Ok(None)
    }

    /// The id and the name that its stream has now, if it is still there.
    fn stream_now(&self, conn: &Connection) -> SfResult<Option<(i64, StreamId)>> {
        let found = |id: i64| {
            conn.query_row(
                "SELECT database, schema, name, dropped_on IS NULL FROM objects \
                 WHERE id = ?1 AND kind = 'STREAM' AND created_on = ?2",
                [id, self.known.made.as_micros()],
                |r| {
                    let key = ObjectKey {
                        database: r.get(0)?,
                        schema: r.get(1)?,
                        name: r.get(2)?,
                        ..self.known.key.clone()
                    };
                    Ok((key, r.get(3)?))
                },
            )
            .optional()
            .map_err(|e| sql_err(&e))
        };
        // Another server that alters a stream gives it another id. One that is
        // dropped or replaced keeps its own.
        let (id, row) = match found(self.stream)? {
            Some(row) => (self.stream, Some(row)),
            None => match stream_now(conn, &self.known)? {
                Some(id) => (id, found(id)?),
                None => return Ok(None),
            },
        };
        let made = self.known.made;
        Ok(match row {
            Some((key, true)) => Some((id, StreamId { key, made })),
            _ => None,
        })
    }
}

/// An `ALTER` has written a stream anew, with another id.
pub(super) fn follow(conn: &Connection, old: i64, new: i64) -> SfResult<()> {
    let sql = "UPDATE temp.stream_moves SET stream = ?2 WHERE stream = ?1";
    conn.execute(sql, [old, new]).map_err(|e| sql_err(&e))?;
    Ok(())
}

/// The id of a stream that is still there, under the name it has now.
fn stream_now(conn: &Connection, stream: &StreamId) -> SfResult<Option<i64>> {
    let made = stream.made.as_micros();
    let [database, schema, name] = super::stream_name(&stream.key);
    let named = conn
        .query_row(
            "SELECT id FROM objects WHERE kind = 'STREAM' AND database = ?1 AND schema = ?2 \
             AND name = ?3 AND created_on = ?4 AND dropped_on IS NULL",
            params![database, schema, name, made],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    if named.is_some() {
        return Ok(named);
    }
    let renamed = numbers(
        conn,
        "SELECT id FROM objects WHERE kind = 'STREAM' AND created_on = ?1 AND dropped_on IS NULL",
        [made],
    )?;
    // Of two that were made at once it can't be told which one it is.
    Ok(match renamed[..] {
        [id] => Some(id),
        _ => None,
    })
}

/// Moves the offset of a stream to the end of what was read; false when it is
/// no longer where that began.
pub(super) fn consume(
    conn: &Connection,
    read: &StreamRead,
    at: Timestamp,
    mark: Option<u32>,
) -> SfResult<bool> {
    take_write_lock(conn)?;
    let Some(stream) = stream_now(conn, &read.stream)? else {
        return Ok(true);
    };
    let Kept(Some((source, position, _, moved_on))) = Kept::of(conn, stream)? else {
        return Ok(true);
    };
    // Moved once by a transaction, it is that one's until it ends.
    if let Some(moved) = Move::of(conn, mark, stream)? {
        return Ok(Some(moved.mark) == mark);
    }
    if u64::try_from(position) != Ok(read.from) {
        return Ok(false);
    }
    let new = i64::try_from(read.to).unwrap_or(i64::MAX).max(position);
    if let Some(mark) = mark {
        let [database, schema, name] = super::stream_name(&read.stream.key);
        let made = read.stream.made.as_micros();
        conn.execute(
            "INSERT INTO temp.stream_moves \
                 (mark, stream, database, schema, name, made, source, old, new, moved_on) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                mark, stream, database, schema, name, made, source, position, new, moved_on
            ],
        )
        .and_then(|_| {
            let sql = format!(
                "INSERT INTO temp.stream_moved_rows (move, position, {PARTITION_COLUMNS}) \
                 SELECT ?1, position, {PARTITION_COLUMNS} FROM stream_rows \
                 WHERE source = ?2 AND position > ?3 AND position <= ?4 AND open IS NULL"
            );
            conn.execute(&sql, [conn.last_insert_rowid(), source, position, new])
        })
        .map_err(|e| sql_err(&e))?;
    }
    conn.execute(
        "UPDATE stream_offsets SET position = ?2, moved_on = ?3 WHERE stream = ?1",
        [stream, new, at.as_micros()],
    )
    .map_err(|e| sql_err(&e))?;
    purge(conn, source)?;
    Ok(true)
}

/// Whether [`settle_moves`] has anything to do for this transaction.
pub(super) fn has_moved(conn: &Connection, mark: u32) -> SfResult<bool> {
    let sql = "SELECT 1 FROM temp.stream_moves WHERE mark = ?1";
    exists(conn, sql, &[&mark])
}

/// Ends a transaction for the offsets that it moved: those of `back` go back.
/// Gives those that another server has moved since.
pub(super) fn settle_moves(
    conn: &Connection,
    mark: u32,
    back: &[StreamId],
) -> SfResult<Vec<StreamId>> {
    take_write_lock(conn)?;
    let mut left = Vec::new();
    for moved in Move::all(conn, "mark = ?1", [mark])? {
        // One that is gone, or has no offset any more, has nothing to go back to.
        let Some((id, now)) = moved.stream_now(conn)? else {
            continue;
        };
        if !back.contains(&moved.known) && !back.contains(&now) {
            continue;
        }
        let Kept(Some((source, position, ..))) = Kept::of(conn, id)? else {
            continue;
        };
        if (source, position) != (moved.source, moved.new) {
            left.push(moved.known);
            continue;
        }
        let sql = format!(
            "INSERT OR IGNORE INTO stream_rows (source, position, {PARTITION_COLUMNS}) \
             SELECT ?1, position, {PARTITION_COLUMNS} FROM temp.stream_moved_rows WHERE move = ?2"
        );
        conn.execute(
            "UPDATE stream_offsets SET position = ?2, moved_on = ?3 WHERE stream = ?1",
            [id, moved.old, moved.moved_on],
        )
        // Another server may have taken them for consumed.
        .and_then(|_| conn.execute(&sql, [source, moved.id]))
        .map_err(|e| sql_err(&e))?;
    }
    let sources = numbers(
        conn,
        "SELECT DISTINCT source FROM temp.stream_moves WHERE mark = ?1",
        [mark],
    )?;
    for sql in [
        "DELETE FROM temp.stream_moved_rows \
             WHERE move IN (SELECT id FROM temp.stream_moves WHERE mark = ?1)",
        "DELETE FROM temp.stream_moves WHERE mark = ?1",
    ] {
        conn.execute(sql, [mark]).map_err(|e| sql_err(&e))?;
    }
    sources.into_iter().try_for_each(|id| purge(conn, id))?;
    Ok(left)
}

/// The offset of a stream, from before any open transaction moved it.
pub(super) fn offset(conn: &Connection, name: [&str; 3]) -> SfResult<Option<StreamOffset>> {
    let Some(stream) = stream_id(conn, name)? else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT s.database, s.schema, s.tbl, \
                ifnull((SELECT moved_on FROM temp.stream_moves WHERE stream = o.stream \
                        ORDER BY id LIMIT 1), o.moved_on) \
         FROM stream_offsets o JOIN stream_sources s ON s.id = o.source WHERE o.stream = ?1",
        [stream],
        |r| {
            let table: [Option<String>; 3] = [r.get(0)?, r.get(1)?, r.get(2)?];
            let table = match table {
                // One under the name of a dropped schema or database is dropped.
                [Some(d), Some(s), Some(t)] if !d.starts_with(HIDDEN) && !s.starts_with(HIDDEN) => {
                    Some([d, s, t])
                }
                _ => None,
            };
            Ok(StreamOffset {
                table,
                moved_on: Timestamp::from_micros(r.get(3)?),
            })
        },
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// What the stream has to give, up to the position `until`. One that an open
/// transaction has consumed gives the same as before: to that one, whose mark is
/// `mark`, up to where it has read, and to the others also what came since.
pub(super) fn rows(
    conn: &Connection,
    name: [&str; 3],
    until: Option<i64>,
    mark: Option<u32>,
) -> SfResult<StreamRows> {
    struct Place {
        source: i64,
        position: i64,
        logged: bool,
        table: [Option<String>; 3],
    }
    let Some(stream) = stream_id(conn, name)? else {
        return Ok(StreamRows::NoOffset);
    };
    let found = conn
        .query_row(
            "SELECT o.source, o.position, o.unlogged = s.unlogged, s.database, s.schema, s.tbl \
             FROM stream_offsets o JOIN stream_sources s ON s.id = o.source WHERE o.stream = ?1",
            [stream],
            |r| {
                Ok(Place {
                    source: r.get(0)?,
                    position: r.get(1)?,
                    logged: r.get(2)?,
                    table: [r.get(3)?, r.get(4)?, r.get(5)?],
                })
            },
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some(place) = found else {
        return Ok(StreamRows::NoOffset);
    };
    let [Some(database), Some(schema), Some(table)] = place.table else {
        return Ok(StreamRows::Gone);
    };
    if database.starts_with(HIDDEN) || schema.starts_with(HIDDEN) {
        return Ok(StreamRows::Gone);
    }
    if !place.logged {
        return Ok(StreamRows::Unlogged);
    }
    // Before the entries are read: a later one is not in what is consumed.
    let last = i64::try_from(last_position(conn)?).unwrap_or(i64::MAX);
    let to = until.map_or(last, |until| until.min(last));
    let moved = Move::of(conn, mark, stream)?;
    let (offset, to) = match &moved {
        // To the one that moved it, it still ends where it did.
        Some(moved) if Some(moved.mark) == mark => (moved.old, to.min(moved.new)),
        Some(moved) => (moved.old, to),
        None => (place.position, to),
    };
    // Another server can have taken away what the transaction has read.
    let from = format!(
        "FROM (SELECT position AS id, {PARTITION_COLUMNS} FROM stream_rows \
             WHERE source = ?1 AND position > ?2 AND position <= ?3 AND open IS NULL \
         UNION SELECT position, {PARTITION_COLUMNS} FROM temp.stream_moved_rows \
             WHERE move = ?4 AND position <= ?3)"
    );
    let parts = read_partitions(
        conn,
        &from,
        params![place.source, offset, to, moved.map(|moved| moved.id)],
    )?;
    let position = |at: i64| u64::try_from(at).unwrap_or(0);
    Ok(StreamRows::Since {
        table: [database, schema, table],
        parts,
        from: position(offset),
        to: position(to.max(offset)),
    })
}

/// Every entry of a table, also those of open transactions, and those that a
/// `ROLLBACK` can write again although another server has taken them away.
pub(super) fn logged(
    conn: &Connection,
    table: Name<'_>,
    held: &[Held],
) -> SfResult<Vec<PartitionMeta>> {
    let mut found = match source_of(conn, table)? {
        Some(source) => {
            let from = format!(
                "FROM (SELECT position AS id, {PARTITION_COLUMNS} FROM stream_rows \
                     WHERE source = ?1 \
                 UNION SELECT position, {PARTITION_COLUMNS} FROM temp.stream_moved_rows \
                     WHERE move IN (SELECT id FROM temp.stream_moves WHERE source = ?1))"
            );
            read_partitions(conn, &from, [source])?
        }
        None => Vec::new(),
    };
    for h in held {
        if h.is_of(conn, table)? {
            found.push(h.part.clone());
        }
    }
    Ok(found)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use rusqlite::Connection;
    use snowmock_core::{SfType, Timestamp};

    use crate::{
        Added, CatalogObject, ColumnDef, CreateMode, Database, MetadataStore, ObjectKey,
        PartitionMeta, Schema, SqliteStore, StreamId, StreamRead, StreamRows, Table, TableKind,
        TableSettings,
    };

    const T: (&str, &str, &str) = ("D", "S", "T");

    /// What v0.24.0 runs for an `INSERT`.
    const OLD_INSERT: &str = "INSERT INTO partitions \
         (database, schema, tbl, path, row_count, bytes, created_on, columns) \
         VALUES ('D', 'S', 'T', 'old', 1, 1, 0, '[]')";

    /// A file that is deleted with the test.
    struct File(std::path::PathBuf);

    impl File {
        fn new(name: &str) -> Self {
            let file = format!("snowmock-streams-{name}-{}.sqlite3", std::process::id());
            let file = std::env::temp_dir().join(file);
            let _ = std::fs::remove_file(&file);
            Self(file)
        }

        fn open(&self) -> SqliteStore {
            SqliteStore::open(&self.0).unwrap()
        }

        /// Changes the file as an older version does, which knows nothing of the
        /// log.
        fn older(&self, sql: &str) {
            let conn = Connection::open(&self.0).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
            conn.execute_batch(sql).unwrap();
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn key(name: &str) -> ObjectKey {
        ObjectKey {
            kind: "STREAM".into(),
            database: Some("D".into()),
            schema: Some("S".into()),
            name: name.into(),
            signature: String::new(),
        }
    }

    fn table(name: &str) -> Table {
        Table {
            database: "D".into(),
            schema: "S".into(),
            name: name.into(),
            kind: TableKind::Permanent,
            created_on: Timestamp::from_micros(1),
            owner: "R".into(),
            comment: None,
            columns: vec![ColumnDef::new("ID", SfType::INTEGER)],
            constraints: Vec::new(),
            changed: None,
            settings: TableSettings::default(),
        }
    }

    fn filled(file: &File) -> SqliteStore {
        let store = file.open();
        let database = Database {
            name: "D".into(),
            created_on: Timestamp::from_micros(1),
            owner: "R".into(),
            comment: None,
            transient: false,
            retention_days: None,
        };
        store.create_database(database, CreateMode::Fail).unwrap();
        let schema = Schema {
            database: "D".into(),
            name: "S".into(),
            created_on: Timestamp::from_micros(1),
            owner: "R".into(),
            comment: None,
            transient: false,
            retention_days: None,
        };
        store.create_schema(schema, CreateMode::Fail).unwrap();
        store.create_table(table("T"), CreateMode::Fail).unwrap();
        stream(&store, "A");
        store
    }

    fn stream(store: &SqliteStore, name: &str) {
        stream_on(store, name, T);
    }

    fn stream_on(store: &SqliteStore, name: &str, table: (&str, &str, &str)) {
        let object = CatalogObject {
            key: key(name),
            subtype: None,
            created_on: Timestamp::from_micros(1),
            owner: "R".into(),
            comment: None,
            properties: BTreeMap::new(),
            definition: None,
        };
        store.create_object(object, CreateMode::Replace).unwrap();
        store
            .start_stream(&key(name), table, Timestamp::from_micros(1))
            .unwrap();
    }

    fn insert(store: &SqliteStore, path: &str, mark: Option<u32>) {
        let parts = vec![PartitionMeta {
            path: path.into(),
            row_count: 1,
            bytes: 1,
            created_on: Timestamp::from_micros(1),
            columns: Vec::new(),
        }];
        let added = Added::all(&parts);
        let added = match mark {
            Some(mark) => added.in_transaction(mark),
            None => added,
        };
        store.add_partitions(T, parts, added).unwrap();
    }

    fn given(store: &SqliteStore, name: &str) -> String {
        match store.stream_rows(&key(name), None, None).unwrap() {
            StreamRows::Since { parts, .. } => {
                let paths: Vec<String> = parts.into_iter().map(|p| p.path).collect();
                paths.join(" ")
            }
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn what_an_older_version_writes_is_noticed() {
        let file = File::new("older");
        let store = filled(&file);
        insert(&store, "a", None);
        drop(store);
        // It reads, or empties the table: every added row is in the log.
        file.older("DELETE FROM partitions; UPDATE tables SET comment = 'x', columns = columns");
        let store = file.open();
        insert(&store, "b", None);
        assert_eq!(given(&store, "A"), "a b");
        drop(store);
        file.older(OLD_INSERT);
        let store = file.open();
        assert_eq!(given(&store, "A"), "Unlogged");
        // A write of this version doesn't hide it, and a new stream is fine.
        insert(&store, "c", None);
        stream(&store, "B");
        insert(&store, "d", None);
        assert_eq!(given(&store, "A"), "Unlogged");
        assert_eq!(given(&store, "B"), "d");
        drop(store);
        file.older("UPDATE tables SET columns = replace(columns, 'ID', 'NR')");
        let store = file.open();
        assert_eq!(given(&store, "B"), "Unlogged");
        // Its `ALTER STREAM` writes the row of the stream anew.
        stream(&store, "B");
        drop(store);
        file.older(
            "CREATE TEMP TABLE o AS SELECT * FROM objects WHERE name = 'B' AND dropped_on IS NULL;
             DELETE FROM objects WHERE name = 'B' AND dropped_on IS NULL;
             INSERT INTO objects SELECT * FROM o;",
        );
        assert_eq!(given(&file.open(), "B"), "NoOffset");
    }

    /// SQLite gives the id of a kept version again once it is gone. The new
    /// one with it is another table.
    #[test]
    fn a_kept_version_with_a_used_id_is_another_table() {
        let file = File::new("ids");
        let store = filled(&file);
        insert(&store, "a", None);
        let at = Timestamp::from_micros(5);
        store.drop_table("D", "S", "T", at).unwrap();
        drop(store);
        // An older version restores the table and drops another one.
        file.older(
            "INSERT INTO tables SELECT database, schema, name, kind, created_on, owner, comment, \
                 columns, altered_on, ddl_on, ddl_by, constraints, settings FROM dropped_tables;
             DELETE FROM dropped_tables;",
        );
        let store = file.open();
        store.create_table(table("U"), CreateMode::Fail).unwrap();
        store.drop_table("D", "S", "U", at).unwrap();
        store.undrop_table("D", "S", "U").unwrap();
        assert_eq!(given(&store, "A"), "Gone");
    }

    /// The rows of a transaction that a stopped server left open are in the
    /// table, so they are in the stream, also in one that has gone past them.
    #[test]
    fn a_start_settles_what_was_left_open() {
        let file = File::new("start");
        let store = filled(&file);
        insert(&store, "a", Some(7));
        insert(&store, "b", None);
        stream(&store, "LATE");
        assert_eq!(given(&store, "A"), "b");
        drop(store);
        let store = file.open();
        assert_eq!(given(&store, "A"), "b a");
        assert_eq!(given(&store, "LATE"), "a");
        // Positions are never given again, also when no entry is left.
        for name in ["A", "LATE"] {
            store
                .drop_object(&key(name), Timestamp::from_micros(5))
                .unwrap();
        }
        assert_eq!(store.logged_partitions(T).unwrap(), []);
        drop(store);
        let store = file.open();
        stream(&store, "NEW");
        assert_eq!(given(&store, "NEW"), "");
        insert(&store, "c", None);
        assert_eq!(given(&store, "NEW"), "c");
    }

    /// v0.24.0 only marks the row of a stream that it drops or replaces.
    #[test]
    fn a_stream_that_an_older_version_dropped_holds_nothing() {
        let file = File::new("dropped");
        let store = filled(&file);
        insert(&store, "a", None);
        stream(&store, "B");
        insert(&store, "b", None);
        drop(store);
        let drop_old = |name: &str| {
            file.older(&format!(
                "UPDATE objects SET dropped_on = 9 WHERE name = '{name}'"
            ));
        };
        drop_old("A");
        let store = file.open();
        assert_eq!(given(&store, "B"), "b");
        assert_eq!(store.logged_partitions(T).unwrap().len(), 1);
        drop(store);
        drop_old("B");
        let store = file.open();
        // Nothing is logged for a table without a stream.
        insert(&store, "c", None);
        assert_eq!(store.logged_partitions(T).unwrap(), []);
    }

    /// Each change of the partitions or the columns that is no added row
    /// raises the counter, as one of an older version does, and has to put it
    /// back.
    #[test]
    fn no_change_of_this_version_looks_like_an_older_one() {
        let file = File::new("own");
        let store = filled(&file);
        insert(&store, "a", None);
        let mut changed = store.table("D", "S", "T").unwrap().unwrap();
        changed.columns[0].default = Some("D.S.Q.NEXTVAL".into());
        changed.name = "T2".into();
        store.update_table(T, changed).unwrap();
        assert_eq!(given(&store, "A"), "a");
        let defaults = |old, new| store.replace_defaults(old, new).unwrap();
        defaults("D.S.Q.NEXTVAL", "D.S.R.NEXTVAL");
        assert_eq!(given(&store, "A"), "a");
        let t2 = ("D", "S", "T2");
        let parts = store.partitions(t2).unwrap();
        let none = Added::none();
        assert!(store.replace_partitions(t2, None, parts, none).unwrap());
        assert_eq!(given(&store, "A"), "a");
        // A rollback of a table that is out of sight with its schema.
        store.drop_schema("D", "S").unwrap();
        let mut amend = |version: &mut crate::DroppedVersion| {
            version.table.columns[0].default = None;
            version.partitions.truncate(1);
        };
        let made = Timestamp::from_micros(1);
        assert!(store.amend_dropped(t2, made, &mut amend).unwrap());
        store.undrop_schema("D", "S").unwrap();
        assert_eq!(given(&store, "A"), "a");
        store.drop_table("D", "S", "T2", made).unwrap();
        store.undrop_table("D", "S", "T2").unwrap();
        assert_eq!(given(&store, "A"), "a");
    }

    /// The start of a second server on the directory must not end what the
    /// first one has open.
    #[test]
    fn a_second_server_leaves_an_open_transaction_alone() {
        for with_stream in [true, false] {
            let file = File::new(&format!("alive-{with_stream}"));
            let store = filled(&file);
            if !with_stream {
                let at = Timestamp::from_micros(5);
                store.drop_object(&key("A"), at).unwrap();
            }
            insert(&store, "a", Some(7));
            let second = file.open();
            stream(&second, "LATE");
            assert_eq!(given(&second, "LATE"), "");
            // The same mark in the other server is another transaction.
            insert(&second, "b", Some(7));
            store.settle_added(7, &[]).unwrap();
            assert_eq!(given(&second, "LATE"), "a", "{with_stream}");
            second.settle_added(7, &[]).unwrap();
            assert_eq!(given(&store, "LATE"), "a b", "{with_stream}");
            // A third start, with one server stopped and one running.
            insert(&store, "c", Some(8));
            insert(&second, "d", Some(8));
            drop(store);
            let third = file.open();
            assert_eq!(given(&third, "LATE"), "a b c", "{with_stream}");
            second.settle_added(8, &["d".to_string()]).unwrap();
            assert_eq!(given(&third, "LATE"), "a b c", "{with_stream}");
            drop((second, third));
            // No lock file is left.
            let name = file.0.file_name().unwrap().to_str().unwrap().to_string();
            let left = std::fs::read_dir(file.0.parent().unwrap()).unwrap();
            let left = left.flatten().map(|e| e.file_name());
            let left: Vec<_> = left
                .filter(|n| n.to_str().is_some_and(|n| n.starts_with(&name)))
                .collect();
            assert_eq!(left, [name.as_str()]);
        }
    }

    /// A process that is killed leaves its lock file, but not the lock.
    #[test]
    fn the_file_of_a_killed_server_holds_nothing() {
        let file = File::new("killed");
        let store = filled(&file);
        insert(&store, "a", Some(7));
        let of = |number: i64| {
            let mut name = file.0.file_name().unwrap().to_os_string();
            name.push(format!(".open-{number}"));
            file.0.with_file_name(name)
        };
        let conn = Connection::open(&file.0).unwrap();
        let open = "SELECT open >> 32 FROM stream_rows";
        let number: i64 = conn.query_row(open, [], |r| r.get(0)).unwrap();
        assert!(of(number).exists());
        drop(store);
        std::fs::write(of(number), "").unwrap();
        assert_eq!(given(&file.open(), "A"), "a");
        assert!(!of(number).exists());
    }

    const FILE_OF_CHILD: &str = "SNOWMOCK_TEST_STREAMS_FILE";

    /// Not a test: the server that the next one kills.
    #[test]
    #[ignore = "run by the_lock_goes_with_a_killed_process"]
    fn a_server_to_kill() {
        let Some(file) = std::env::var_os(FILE_OF_CHILD) else {
            return;
        };
        let store = SqliteStore::open(std::path::Path::new(&file)).unwrap();
        insert(&store, "a", Some(7));
        println!("open");
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    #[test]
    fn the_lock_goes_with_a_killed_process() {
        use std::io::{BufRead as _, BufReader};
        use std::process::{Command, Stdio};

        let file = File::new("process");
        drop(filled(&file));
        let test = "sqlite::streams::tests::a_server_to_kill";
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--ignored", "--nocapture"])
            .env(FILE_OF_CHILD, &file.0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let opened = lines.map(Result::unwrap).any(|line| line.contains("open"));
        let while_it_runs = given(&file.open(), "A");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(opened);
        assert_eq!(while_it_runs, "");
        assert_eq!(given(&file.open(), "A"), "a");
    }

    /// Another server that writes makes a start wait, and not fail; a start
    /// that has nothing to do doesn't wait either.
    #[test]
    fn a_start_beside_a_server_that_writes() {
        let file = File::new("busy");
        let store = filled(&file);
        insert(&store, "a", Some(7));
        drop(store);
        let (locked, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let conn = Connection::open(&file.0).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                locked.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
                conn.execute_batch("COMMIT").unwrap();
            });
            wait.recv().unwrap();
            assert_eq!(given(&file.open(), "A"), "a");
        });
        let conn = Connection::open(&file.0).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert_eq!(given(&file.open(), "A"), "a");
    }

    /// So does the end of a transaction.
    #[test]
    fn a_commit_beside_a_server_that_writes() {
        let file = File::new("commit");
        let store = filled(&file);
        insert(&store, "a", Some(7));
        let (locked, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let conn = Connection::open(&file.0).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                locked.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
                conn.execute_batch("COMMIT").unwrap();
            });
            wait.recv().unwrap();
            store.settle_added(7, &[]).unwrap();
        });
        assert_eq!(given(&store, "A"), "a");
    }

    /// The `ALTER STREAM` of an older version takes the offset away.
    #[test]
    fn entries_that_only_a_lost_offset_held_go() {
        let file = File::new("lost");
        let store = filled(&file);
        insert(&store, "a", None);
        stream(&store, "B");
        insert(&store, "b", None);
        drop(store);
        file.older(
            "DELETE FROM stream_offsets WHERE stream = (SELECT id FROM objects WHERE name = 'A')",
        );
        let store = file.open();
        assert_eq!(store.logged_partitions(T).unwrap().len(), 1);
        assert_eq!(given(&store, "B"), "b");
    }

    #[test]
    fn many_starts_at_once_settle_once() {
        let file = File::new("starts");
        let store = filled(&file);
        insert(&store, "a", Some(7));
        let running = file.open();
        insert(&running, "b", Some(7));
        drop(store);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert_eq!(given(&file.open(), "A"), "a"));
            }
        });
        running.settle_added(7, &[]).unwrap();
        assert_eq!(given(&running, "A"), "a b");
    }

    /// The number of entries in the file, whatever the store says.
    fn in_file(file: &File) -> i64 {
        let conn = Connection::open(&file.0).unwrap();
        conn.query_row("SELECT count(*) FROM stream_rows", [], |r| r.get(0))
            .unwrap()
    }

    /// Without a stream on the table, a transaction writes nothing to the log.
    #[test]
    fn a_transaction_on_a_table_without_a_stream_is_held() {
        let file = File::new("held");
        let store = filled(&file);
        let at = Timestamp::from_micros(5);
        store.drop_object(&key("A"), at).unwrap();
        insert(&store, "a", Some(7));
        insert(&store, "b", Some(8));
        assert_eq!(in_file(&file), 0);
        // `ADD COLUMN` has to know them.
        assert_eq!(store.logged_partitions(T).unwrap().len(), 2);
        store.settle_added(7, &[]).unwrap();
        store.settle_added(8, &["b".to_string()]).unwrap();
        assert_eq!(store.logged_partitions(T).unwrap(), []);
        assert_eq!(in_file(&file), 0);

        // A failed step takes back what was held in it, and nothing else.
        insert(&store, "c", Some(9));
        let failed = store.atomically(&mut || {
            insert(&store, "never", Some(9));
            store.create_table(table("T"), CreateMode::Fail).map(drop)
        });
        assert_eq!(failed.unwrap_err().code, "002002");
        // A stream that is made now needs it, also when the server stops here,
        // and also under another name of the table.
        let mut renamed = store.table("D", "S", "T").unwrap().unwrap();
        renamed.name = "T2".into();
        store.update_table(T, renamed.clone()).unwrap();
        renamed.name = "T".into();
        store.update_table(("D", "S", "T2"), renamed).unwrap();
        stream(&store, "B");
        assert_eq!(given(&store, "B"), "");
        assert_eq!(in_file(&file), 1);
        drop(store);
        assert_eq!(given(&file.open(), "B"), "c");
    }

    /// Whatever another server does to the table meanwhile.
    #[test]
    fn held_entries_follow_their_table_and_no_other() {
        type Change = fn(&SqliteStore);
        let renamed = |name: &str, to: &str, store: &SqliteStore| {
            let mut table = store.table("D", "S", name).unwrap().unwrap();
            table.name = to.into();
            store.update_table(("D", "S", name), table).unwrap();
        };
        let away: Change = |store| {
            let mut table = store.table("D", "S", "T").unwrap().unwrap();
            table.name = "AWAY".into();
            store.update_table(T, table).unwrap();
        };
        let replaced: Change = |store| {
            let mut other = table("T");
            other.created_on = Timestamp::from_micros(77);
            store.create_table(other, CreateMode::Replace).unwrap();
        };
        let back: Change = |store| {
            let at = Timestamp::from_micros(78);
            store.drop_table("D", "S", "T", at).unwrap();
            store.undrop_table("D", "S", "T").unwrap();
        };
        for (nth, change, gives) in [(0, away, "a"), (1, replaced, ""), (2, back, "a")] {
            for of_other in [true, false] {
                let file = File::new(&format!("follow-{nth}-{of_other}"));
                let store = filled(&file);
                let at = Timestamp::from_micros(5);
                store.drop_object(&key("A"), at).unwrap();
                insert(&store, "a", Some(7));
                let second = file.open();
                change(&second);
                if nth == 0 {
                    // Another table has the name now.
                    let mut other = table("T");
                    other.created_on = Timestamp::from_micros(79);
                    second.create_table(other, CreateMode::Fail).unwrap();
                    renamed("T", "OTHER", &second);
                    renamed("AWAY", "T", &second);
                }
                stream(if of_other { &second } else { &store }, "B");
                store.settle_added(7, &[]).unwrap();
                assert_eq!(given(&second, "B"), gives, "{nth} {of_other}");
            }
        }
    }

    /// Two tables of one moment: a wrong row is worse than a missing one.
    #[test]
    fn held_entries_of_two_tables_made_at_once() {
        for renamed in [true, false] {
            let file = File::new(&format!("at-once-{renamed}"));
            let store = filled(&file);
            let at = Timestamp::from_micros(5);
            store.drop_object(&key("A"), at).unwrap();
            insert(&store, "a", Some(7));
            // As old as T.
            store.create_table(table("U"), CreateMode::Fail).unwrap();
            if renamed {
                let mut away = store.table("D", "S", "T").unwrap().unwrap();
                away.name = "AWAY".into();
                store.update_table(T, away).unwrap();
            } else {
                store.drop_table("D", "S", "T", at).unwrap();
            }
            let mut other = store.table("D", "S", "U").unwrap().unwrap();
            other.name = "V".into();
            store.update_table(("D", "S", "U"), other).unwrap();
            stream_on(&store, "A", ("D", "S", "V"));
            store.settle_added(7, &[]).unwrap();
            assert_eq!(given(&store, "A"), "", "{renamed}");
        }
    }

    /// Also when the other table has the name by then: it tells nothing.
    #[test]
    fn held_entries_and_a_table_made_at_once_that_takes_the_name() {
        for dropped in [false, true] {
            let file = File::new(&format!("twin-{dropped}"));
            let store = filled(&file);
            let at = Timestamp::from_micros(5);
            store.drop_object(&key("A"), at).unwrap();
            store.create_table(table("U"), CreateMode::Fail).unwrap();
            insert(&store, "a", Some(7));
            let rename = |from: &str, to: &str| {
                let mut table = store.table("D", "S", from).unwrap().unwrap();
                table.name = to.into();
                store.update_table(("D", "S", from), table).unwrap();
            };
            if dropped {
                store.drop_table("D", "S", "T", at).unwrap();
            } else {
                rename("T", "AWAY");
            }
            rename("U", "T");
            stream(&store, "TWIN");
            if !dropped {
                stream_on(&store, "OWN", ("D", "S", "AWAY"));
            }
            store.settle_added(7, &[]).unwrap();
            assert_eq!(given(&store, "TWIN"), "", "{dropped}");
            if !dropped {
                assert_eq!(given(&store, "OWN"), "a", "none is lost either");
            }
        }
    }

    /// The other table is made after the rows, by this server or another one,
    /// or it is only kept as dropped when they are written.
    #[test]
    fn held_entries_and_a_later_table_of_the_same_moment() {
        for how in ["same", "replace", "server", "dropped"] {
            let file = File::new(&format!("later-{how}"));
            let store = filled(&file);
            let at = Timestamp::from_micros(5);
            store.drop_object(&key("A"), at).unwrap();
            if how == "dropped" {
                store.create_table(table("U"), CreateMode::Fail).unwrap();
                store.drop_table("D", "S", "U", at).unwrap();
            }
            insert(&store, "a", Some(7));
            let rename = |from: &str, to: &str| {
                let mut table = store.table("D", "S", from).unwrap().unwrap();
                table.name = to.into();
                store.update_table(("D", "S", from), table).unwrap();
            };
            match how {
                "dropped" => store.undrop_table("D", "S", "U").unwrap(),
                "server" => {
                    let second = file.open();
                    second.create_table(table("U"), CreateMode::Fail).unwrap();
                }
                "replace" => {
                    store.create_table(table("T"), CreateMode::Replace).unwrap();
                }
                _ => {
                    store.create_table(table("U"), CreateMode::Fail).unwrap();
                }
            }
            if how == "replace" {
                rename("T", "U");
                store.undrop_table("D", "S", "T").unwrap();
            }
            rename("T", "AWAY");
            rename("U", "T");
            stream(&store, "TWIN");
            stream_on(&store, "OWN", ("D", "S", "AWAY"));
            store.settle_added(7, &[]).unwrap();
            assert_eq!(given(&store, "TWIN"), "", "{how}");
            // This server can't know of the other one's table in time.
            let own = if how == "server" { "" } else { "a" };
            assert_eq!(given(&store, "OWN"), own, "{how}");
        }
    }

    /// The table of the rows is dropped when the other one is made.
    #[test]
    fn held_entries_of_a_dropped_table_and_a_later_one_of_the_same_moment() {
        for kept in [true, false] {
            let file = File::new(&format!("dropped-first-{kept}"));
            let store = filled(&file);
            let at = Timestamp::from_micros(5);
            store.drop_object(&key("A"), at).unwrap();
            let mut settings = store.table("D", "S", "T").unwrap().unwrap();
            settings.settings.retention_days = Some(u64::from(kept));
            store.update_table(T, settings).unwrap();
            insert(&store, "a", Some(7));
            store.drop_table("D", "S", "T", at).unwrap();
            store.create_table(table("U"), CreateMode::Fail).unwrap();
            stream_on(&store, "TWIN", ("D", "S", "U"));
            if kept {
                store.undrop_table("D", "S", "T").unwrap();
                stream(&store, "OWN");
            }
            store.settle_added(7, &[]).unwrap();
            assert_eq!(given(&store, "TWIN"), "", "{kept}");
            if kept {
                assert_eq!(given(&store, "OWN"), "a");
            }
        }
    }

    /// A stream of the other server whose table is dropped at the commit.
    #[test]
    fn held_entries_reach_a_dropped_table() {
        let file = File::new("dropped-table");
        let store = filled(&file);
        let at = Timestamp::from_micros(5);
        store.drop_object(&key("A"), at).unwrap();
        insert(&store, "a", Some(7));
        let second = file.open();
        stream(&second, "B");
        second.drop_table("D", "S", "T", at).unwrap();
        store.settle_added(7, &[]).unwrap();
        assert_eq!(given(&second, "B"), "Gone");
        second.undrop_table("D", "S", "T").unwrap();
        assert_eq!(given(&second, "B"), "a");
    }

    /// The stream of another server on the directory gets them at the commit.
    #[test]
    fn what_is_held_reaches_the_stream_of_another_server() {
        let file = File::new("other");
        let store = filled(&file);
        store
            .drop_object(&key("A"), Timestamp::from_micros(5))
            .unwrap();
        insert(&store, "a", Some(7));
        insert(&store, "b", Some(7));
        let second = file.open();
        stream(&second, "B");
        store.settle_added(7, &["b".to_string()]).unwrap();
        assert_eq!(given(&second, "B"), "a");
    }

    /// What the statement of a transaction reads of the stream, and consumes.
    fn consume(store: &SqliteStore, name: &str, mark: Option<u32>) -> StreamRead {
        let StreamRows::Since { from, to, .. } = store.stream_rows(&key(name), None, mark).unwrap()
        else {
            panic!("{name} can't be read")
        };
        let made = store.object(&key(name)).unwrap().unwrap().created_on;
        let stream = StreamId {
            key: key(name),
            made,
        };
        let read = StreamRead { stream, from, to };
        let at = Timestamp::from_micros(20);
        assert!(store.consume_stream(&read, at, mark).unwrap());
        read
    }

    /// The offset moves in the commit of the writes, or not at all.
    #[test]
    fn a_move_is_undone_with_the_writes_beside_it() {
        let file = File::new("consume-atomically");
        let store = filled(&file);
        stream(&store, "A");
        insert(&store, "p1", None);
        for mark in [None, Some(3)] {
            let failed = store.atomically(&mut || {
                consume(&store, "A", mark);
                Err(snowmock_core::SfError::internal("cut"))
            });
            assert!(failed.is_err());
            assert_eq!(given(&store, "A"), "p1");
            // Nothing is left of it for the transaction either: it can begin anew.
            insert(&store, "p2", None);
            let StreamRows::Since { parts, .. } =
                store.stream_rows(&key("A"), None, Some(3)).unwrap()
            else {
                panic!("the stream can't be read")
            };
            assert_eq!(parts.len(), 2);
            consume(&store, "A", None);
            insert(&store, "p1", None);
        }
    }

    /// A stopped server's transaction is not rolled back: its rows are in the
    /// tables, and the offset stays with them.
    #[test]
    fn a_start_leaves_an_offset_that_an_open_transaction_moved() {
        let file = File::new("consume-stopped");
        let store = filled(&file);
        stream(&store, "A");
        insert(&store, "p1", None);
        consume(&store, "A", Some(3));
        insert(&store, "p2", None);
        drop(store);
        let store = file.open();
        assert_eq!(given(&store, "A"), "p2");
        assert_eq!(in_file(&file), 1);
    }

    /// Another server doesn't know what an open transaction of this one needs,
    /// and takes it away when it starts.
    #[test]
    fn another_server_takes_away_what_a_rollback_needs() {
        let file = File::new("consume-two");
        let store = filled(&file);
        stream(&store, "A");
        insert(&store, "p1", None);
        insert(&store, "p2", None);
        let read = consume(&store, "A", Some(3));
        let other = file.open();
        assert_eq!(in_file(&file), 0);
        insert(&other, "p3", None);
        let own = store.stream_rows(&key("A"), None, Some(3)).unwrap();
        assert!(matches!(own, StreamRows::Since { parts, .. } if parts.len() == 2));
        // Their column ids are not free either.
        assert_eq!(store.logged_partitions(T).unwrap().len(), 3);
        assert_eq!(given(&store, "A"), "p1 p2 p3");
        assert_eq!(store.settle_streams(3, &[read.stream]).unwrap(), []);
        assert_eq!(given(&store, "A"), "p1 p2 p3");
        assert_eq!(given(&other, "A"), "p1 p2 p3");
    }

    /// It can have consumed what came since: then the offset can't go back.
    #[test]
    fn another_server_moves_an_offset_on() {
        let file = File::new("consume-moved-on");
        let store = filled(&file);
        stream(&store, "A");
        insert(&store, "p1", None);
        let read = consume(&store, "A", Some(3));
        let other = file.open();
        insert(&other, "p2", None);
        consume(&other, "A", None);
        let own = [read.stream];
        assert_eq!(store.settle_streams(3, &own).unwrap(), own);
        assert_eq!(given(&store, "A"), "");
    }

    /// Its `ALTER STREAM` gives the stream another id.
    #[test]
    fn another_server_alters_a_consumed_stream() {
        let file = File::new("consume-altered");
        let store = filled(&file);
        stream(&store, "A");
        stream(&store, "X");
        insert(&store, "p1", None);
        let read = consume(&store, "A", Some(3));
        let other = file.open();
        let mut altered = other.object(&key("A")).unwrap().unwrap();
        altered.comment = Some("changed".into());
        other.update_object(&key("A"), altered).unwrap();
        assert_eq!(given(&store, "A"), "p1");
        consume(&store, "A", Some(3));
        assert_eq!(store.settle_streams(3, &[read.stream]).unwrap(), []);
        assert_eq!(given(&store, "A"), "p1");
    }
}
