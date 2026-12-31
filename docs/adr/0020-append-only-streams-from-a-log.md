# ADR 0020: An append-only stream reads a log of the rows that were added

Status: accepted (2026-12-31)

## Context

A [stream](https://docs.snowflake.com/en/user-guide/streams-intro) gives the changes of a table since an offset, and a DML statement that reads it moves the offset. snowmock keeps a stream's statement and refuses to read it (#1562). The append-only stream on a table comes first. It needs stored data that snowmock doesn't have, and that is hard to change once it is released.

Recorded on Snowflake on 2026-12-31 (`crates/service/tests/recorded/append_only_streams.txt`):

- **Columns.** `SELECT *` gives the table's columns, then `METADATA$ACTION` (`INSERT`), `METADATA$ISUPDATE` (false) and `METADATA$ROW_ID` (40 hexadecimal digits).
- **A row that was added stays in the stream as it was added.** An `UPDATE`, a `DELETE`, a `TRUNCATE` or an `INSERT OVERWRITE` before it is read changes nothing; the first two and the last also in the transaction that added it. Each row that an `INSERT OVERWRITE` writes is added, also when it copies the table to itself. A `MERGE` adds the rows it inserts, not those it updates. A `COPY` adds its rows.
- **The columns are the table's of today.** A row from before an `ADD COLUMN` has the default, a renamed column its new name. A column that was dropped and added again is NULL.
- **Consuming.** `INSERT … SELECT`, `INSERT ALL`, `UPDATE`, `DELETE`, `MERGE`, `CREATE TABLE … AS` and `COPY INTO <location>` move the offset to the end, whatever they read: also with `LIMIT 1`, with a `WHERE` that nothing passes, through a view, and where the stream stands in a subquery with `WHERE FALSE`. A `SELECT` doesn't move it, nor does a statement that fails, nor a `CREATE TABLE IF NOT EXISTS … AS` that finds its table.
- **In a transaction** the stream gives the same rows from beginning to end, also after a statement there has consumed it, and without the rows that the transaction itself adds. After `COMMIT` those rows are in the stream; after `ROLLBACK` the offset is where it was. DDL commits, and the offset with it.
- **Two streams** on a table have an offset each. A row has the same `METADATA$ROW_ID` in both, in a standard stream too, and an `UPDATE` keeps it.
- **The table.** The stream follows a rename and a `SWAP`. When the table was dropped or replaced, reading is `091901`, with the name that the table had when the stream was made; `UNDROP TABLE` brings the changes back.
- **`SYSTEM$STREAM_HAS_DATA`** is whether a `SELECT` would give a row. Another name than a stream's is `001046`.
- **`SHOW STREAMS` and `DESCRIBE STREAM`** have the same 15 columns, among them `mode` (`APPEND_ONLY`), `stale` and `stale_after`, which moves when the stream is consumed. The offset is not shown. After a drop `stale` is true and `stale_after` NULL.
- **`CREATE STREAM … CLONE`** of a stream gives the clone the same offset.

So the stream is not a difference of two table versions, as #1562 assumed. The current partitions no longer have a row that was updated or deleted, and a partition that an `UPDATE` wrote has old rows. It is a log.

Ways that were looked at:

- **Marking each partition as made by an insert or by a rewrite.** The mark goes with the partition when a rewrite replaces it, so the added row is lost.
- **Keeping every version of a table.** Right, and what Time Travel needs, but it is a larger change to every write.
- **A log for each stream.** Two streams on a table would hold the same entries twice.

## Decision

### What is stored

Three tables in the metadata store. Nothing that is there today changes: no column, no partition file, not the stream's own record.

- **`stream_sources`**: a table that has an append-only stream. Its name is a foreign key that follows a rename and is emptied when the table is dropped or replaced. `dropped` refers to the version that `UNDROP TABLE` can restore, which links it again. A name alone would take the new table for the old one; the creation time, by which a transaction knows a table, can be shared by two. Dropping a schema or a database only hides it under another name, which the key follows: a source under such a name counts as dropped, and is back with its container. (What Snowflake answers there isn't recorded.) The source is always the permanent table, also where a temporary one hides it.
- **`stream_rows`**: the log. An entry is a partition that was added, with what the catalog keeps of a partition, and its **position**, a number that only grows, over all tables. SQLite gives a plain key again once its row is deleted, so this one is `AUTOINCREMENT`.
- **`stream_offsets`**: for a stream its source, the position up to which it is consumed, and when that was. It belongs to one stream, not to a name:
  - `ALTER STREAM` takes it along, although the store writes the stream's record anew.
  - It is deleted when the stream is dropped or replaced, whose record the store keeps.
  - It stays while the stream's schema or database is dropped, and still holds its entries, since `UNDROP` brings the stream back.

The files of the log are the table's own partition files, which are never changed or removed. A garbage collection, when there is one, has to look at the log too.

### What writes the log

- **The writer says which partitions hold only new rows**, in the same call and the same commit that changes the table's list. The argument has no default, so a new kind of write doesn't compile until someone decides. `INSERT`, `INSERT OVERWRITE`, `INSERT ALL` and `COPY` name the partitions they wrote themselves, not those of another session that an `INSERT OVERWRITE` leaves in the list; `UPDATE`, `DELETE` and `TRUNCATE` none.
- **`MERGE` writes the rows it inserts into partitions of their own**, behind the others, where these rows are today.
- Outside a transaction only a table with a source is logged. In a transaction each table is, because a stream can be made before it commits. The entries of a table without a stream are held in the server's memory. They are written when a stream is made on it (or when another table is made at the same microsecond, because they know their table by that time), so a server that is stopped after that loses none that a stream needs, and `COMMIT` forgets the rest. (With two servers, a stream that the other one makes gets them at the `COMMIT`, and not if this server is killed before it. If the other one also drops a column meanwhile and adds one, the new one can have the id of the old one, and its values in those rows.) A source without streams and entries goes.
- An entry goes when every stream of its table has consumed it and no open transaction still reads it.
- **`ADD COLUMN` takes an id that no entry of the log has either** ([ADR 0009](0009-column-ids-in-partitions.md)). Otherwise a dropped column's values would show through a new one after a `TRUNCATE`.

### Reading

The entries behind the offset are read as a table is, with its columns of today. `METADATA$ROW_ID` is a hash of the partition's path and the row's place in it: the same in each stream and at each read, but not Snowflake's value.

### Consuming

A statement that writes and has a stream anywhere in what it reads moves the offset, in the same commit as its writes, to the last position there was when it began to read. An offset never moves back, except by the `ROLLBACK` of the transaction that moved it. The stream's name in the statement decides, not the rows. `COPY INTO <location>` moves it after its files are written; a server that stops between the two gives the rows again.

Two statements that consume one stream take turns, and the second starts where the first ended. A statement waits for its streams first, in the order of their ids, and then for the table it changes, so two can't wait for each other.

"The same commit" is SQLite's. Where the rows go to a temporary table, which is in the session's memory, the offset is committed first, as an `INSERT ALL` does with its permanent tables. Without a data directory nothing can be taken back, so what can fail is checked before the first change.

### Transactions

[ADR 0013](0013-transactions-undo-without-isolation.md) applies changes at once and remembers how to undo them. The offset follows that, and three rules give what was recorded:

- `BEGIN` notes the last position. A stream read in the transaction ends there, and begins at the offset from before the transaction consumed it. A consuming statement moves the offset to the position of `BEGIN`, or leaves it where it is when another session has moved it further.
- An entry of an open transaction is marked, and no reader sees it. `COMMIT` gives it a new position at the end, so that it is behind every offset that was set meanwhile. `ROLLBACK` removes it. A server that starts does with the marked entries of an earlier one what `COMMIT` does, new position included, since the rows are in the table. Two servers can have one directory, so the mark names the server too, and one that has open entries holds a lock on a file beside the database. The start of another leaves the entries of a server that runs alone; they get in order at its `COMMIT`, or at the first start after it has stopped. A file system without locks can't tell the two apart: then a server that starts takes one that runs for a stopped one, and the log says so when that one writes its first entry, if the file system reports it. The lock is tried on Linux only so far (#1610). Taking off the mark alone would leave an entry behind an offset that has passed it.
- `ROLLBACK` puts the offset back, if the stream is still the same one. The transaction remembers for each offset which tables the statement wrote.

What this gives beyond ADR 0013, and what it doesn't:

| Case | Here | On Snowflake |
| --- | --- | --- |
| Rows of another session's open transaction | Not in the stream, though a query of the table shows them | In neither |
| A stream that another session's open transaction has consumed | A `SELECT` still gives the rows. A statement that would consume it is refused (`SNOWMOCK-0001`), so no row is given twice | The second waits, by the documentation |
| A stream that another session consumes, outside a transaction, after this one's `BEGIN` | This transaction finds what is left, not the rows it saw before. No row is given twice | The same rows from beginning to end |
| The server stops with a transaction open | What the transaction wrote stays, and so do the offset and the entries: they agree from the next start on this directory | Rolled back |
| `ROLLBACK` can't undo a table that got rows, because another session rewrote them | The rows stay, so its entries are kept as by a `COMMIT` | Can't happen |
| `ROLLBACK` can't undo a table that a consuming statement wrote | The offset stays, or the rows would be given twice. Of several tables one is enough; the rows are then missing in those that were undone. The error names the stream | Can't happen |

The cases with two sessions are not recorded: the recording tool has one session for each call.

### What stays refused

Reading is `SNOWMOCK-0001`, as today, for a standard stream, a stream on a view, a directory table or any other kind of table, on a temporary table, with `AT` or `BEFORE`, and with `SHOW_INITIAL_ROWS = TRUE`. So it is for a clone of a stream by `CREATE SCHEMA` or `DATABASE … CLONE`, whose offset on Snowflake isn't recorded. `CREATE STREAM … CLONE` stays refused as a statement. A stream here never becomes stale: `stale` is false while the table is there, and no entry goes by age.

## Streams that are stored already

v0.24.0 and earlier kept no offset, and what was added since the stream was made can't be told from the rest. Taking the first start of the new version as the offset would leave rows out without a word. So such a stream is refused with `SNOWMOCK-0001`, and the message says to create it again. Nothing is converted.

## What an older version does

An older version writes rows without the log. To notice that, `stream_sources` has a counter, `unlogged`. Two triggers in the database raise it: one when a partition is added to the table, one when the table's columns change. They run in the older version too, as SQLite keeps them in the file. Every method of this version's store that adds partitions or changes columns puts the counter back to what it was before the call, in the same commit, whether or not it logs: an `UPDATE`, a `ROLLBACK`, an `ALTER TABLE` and the next value of an identity column raise it too. A test runs each of them and reads the stream afterwards. Back to what it was, not to the stream's value: that would hide what an older version wrote. A stream keeps the counter's value from when it was made, and is refused with `SNOWMOCK-0001` when the two differ.

Tried with the released v0.24.0 on a data directory to which the three tables, the triggers and an entry for each table were added by hand. Each pull request that writes such data tries it again with what it writes.

| In v0.24.0 | What happens | The stream in the new version afterwards |
| --- | --- | --- |
| Opening the directory; queries of tables | Work | Readable |
| Reading the stream | `002003`, as for each stream there | Readable |
| `SHOW STREAMS`, `DESCRIBE STREAM`, `GET_DDL` | Work as before | Readable |
| `TRUNCATE`, `COMMENT ON TABLE`, `RENAME TO`, `UPDATE` and `DELETE` that match nothing, `DROP` and `UNDROP DATABASE` | Work | Readable, with the right rows |
| `INSERT`, also one that is rolled back; `INSERT OVERWRITE`, `COPY`, `MERGE`; `UPDATE` and `DELETE` with a match | Work | Refused, to be made again |
| `ADD COLUMN`, `DROP COLUMN`, `RENAME COLUMN` | Work | Refused, to be made again |
| `ALTER STREAM … SET COMMENT` | Works, and the offset is gone | Refused, as one without an offset |
| `DROP TABLE` and `UNDROP TABLE` | Work, and the link is gone | `091901`, although the table is there; to be made again |
| `CREATE OR REPLACE TABLE` | Works, and the link is gone | `091901`, as on Snowflake |
| `CREATE OR REPLACE STREAM` | Works, without an offset | Refused, as one without an offset |
| `DROP STREAM` | Works, and leaves the offset of the stream | Gone. The start of the new version deletes the offset, also that of a replaced stream |

No statement of v0.24.0 fails because of the new tables, and no table's rows are touched. The price is that some streams have to be made again although they could be read, as after a rolled back `INSERT`. None gives wrong rows without a word.

## What a standard stream needs later

It gives the net change, so it needs the identity of a row through a rewrite. The recordings fit this one: a row is named by the partition that first held it and its place there. The log uses the same name. A rewritten partition would carry it in a column of its own, and a partition without that column names its rows by itself, so no file of today has to change. The offset, the source and the rules for transactions stay as they are. What was deleted needs a log of its own, or versions of the table. That is for its own ADR.

## Order of work

Each step can be released alone.

1. **The log and the offsets**: the three tables, the triggers, the writers, `MERGE`, transactions and `UNDROP TABLE`. Reading stays refused.
2. **`SELECT` and `SYSTEM$STREAM_HAS_DATA`**, also through a view. A statement that would consume a stream stays refused: reading without moving the offset would give rows twice.
3. **Consuming**, by each statement named above.

`SHOW STREAMS` and `DESCRIBE STREAM` with Snowflake's columns follow as a small one, since they change answers for every stream. How `stale_after` is counted is looked at there: for a stream that was just replaced, it was 14 days after a moment before the stream was made.

## Consequences

- An added row costs an entry in the metadata store, not a second copy: its file is there anyway.
- A stream that nobody consumes keeps its entries for ever.
- Each partition that is added costs one lookup in `stream_sources`, also for a table without a stream.
- `COMMIT` writes to the metadata store, which it didn't, so it can fail. It does so only when the transaction added rows to a table with a stream, or to one of two tables that were made at the same microsecond. There it costs about 2 ms: 1,000 times `BEGIN`, an `INSERT` of one row and `COMMIT` took 17.8 to 20.0 s, and 16.0 to 17.8 s with v0.24.0. Without a stream there is no difference beyond that between rounds.
- When a server is killed in a transaction while another one runs on the same directory, the rows it had added are in the tables, and in the streams only after the next start of a server there.
- A `MERGE` that inserts writes one more file. The size of the table in `SHOW TABLES` and the partitions in `EXPLAIN` are others then, and a `SUM` of `FLOAT` can differ in its last digits, since the order of adding changes.
- Who goes back to v0.24.0, writes, and returns has to make the streams of those tables again. The release says so under *Not Readable By Older Versions*.
