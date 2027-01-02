# ADR 0022: Time Travel walks back from the current table through a log of its changes

Status: accepted (2027-01-02)

## Context

Time Travel reads an older version of a table, with `AT` or `BEFORE` in a query or a `CLONE` (#1702). The metadata store has one list of partitions for each table, the current one. `INSERT` adds to it, every other change swaps it, and the old list is forgotten. Nothing removes a partition file, so the rows are still there. What is missing is which files made up the table at which time.

Recorded on Snowflake on 2027-01-01 ([time travel](../internals/time-travel.md), `crates/service/tests/recorded_time_travel/`), as far as it decides what has to be stored:

- A version is chosen by a time, a statement or a stream. A statement that failed or only read can be named too, most DDL can't.
- After its `COMMIT`, a transaction is one version. Before it, its own session can read its changes by time, one by one.
- A query reads the old rows with the table's columns of today. A clone gets the columns, names and keys of that time; the rest is as today.
- A clone of a schema has the tables of that time under their names then, also those that were dropped since.
- The history follows a rename, `SWAP WITH`, `DROP` and `UNDROP`. A clone and a table that replaces another start without one.
- The retention that applies at the moment of reading decides. Going to 0 days and back brings the old versions back.

A data directory of an older release has to open, and an older release has to open one that this version wrote, as with [ADR 0020](0020-append-only-streams-from-a-log.md).

Ways that were looked at:

- **A full list for each version.** The simplest to read. A table that gets 10,000 single-row `INSERT`s would have 50 million rows of lists.
- **A full list now and then, with changes between.** It bounds how much has to be undone. It can be added to the log below later without changing it, when reading far back turns out to be slow.
- **From and until on each partition of the live list.** A release that doesn't know the two columns would read deleted rows as live: silently wrong answers after a downgrade.
- **The time each partition was written**, which the catalog has. A clone, a `ROLLBACK` and an `UNDROP` put older files into a table, so it isn't when they joined it.
- **The stream log of ADR 0020.** It has added rows only, for tables with a stream only, and forgets what every stream has read.

## Decision

### What is stored

The current list stays what it is, and the only thing a plain query reads. Beside it is a log of what each change took away and added. An old version is the current list with the changes of later versions undone.

New tables in the metadata store; no existing table and no partition file changes.

- **`table_histories`**: one row for each table. It follows a rename, and refers to the kept version while the table is dropped, as `stream_sources` does. It has the version and the time **from which the history is known**.
- **`table_changes`**: one row for each change:
  - its **version**, a number that only grows, over all tables;
  - its place in the order in which changes were made, and when it was made and committed;
  - the statement's id, and whether that can be named (`000713` otherwise);
  - the transaction's mark while that is open;
  - for a change of the columns, the keys or the full name (database, schema, table), what these were before;
  - that the table was dropped, replaced or restored, when it was.
- **`changed_partitions`**: for a change, the partitions it added (the path) and those it removed (all that the catalog keeps of one, and its place in the list).
- **`dropped_container_times`**: when a schema or database was dropped, which isn't kept today. It goes with the kept container (`ON DELETE CASCADE`), because SQLite gives an id again.

A plain `INSERT` writes two more rows in the commit that it makes anyway, a few hundred bytes. An `UPDATE` that rewrites *n* partitions writes about 2*n*. The position of an identity column is kept with the columns today and moves with each `INSERT`; that alone is no change of the columns. A rename of another table or of a sequence rewrites the keys and defaults that name it; the log's definitions are rewritten with them, and that isn't a change either.

Temporary tables, and a server without a data directory, keep the same in memory.

### Commits

- Outside a transaction a change gets its version and time in the commit that changes the list. What one statement changes in one commit, as the tables of an `INSERT ALL`, gets one version.
- In a transaction it has the mark and the time it was made. `COMMIT` gives all of them one version and one time. `ROLLBACK` removes those it undoes; for a table that it can't undo ([ADR 0013](0013-transactions-undo-without-isolation.md)) they get a version, because the rows stay. What doesn't belong to the transaction, such as `RENAME COLUMN`, gets a version at once.
- **Times never go back.** A commit takes the later of the clock and the last version's time, under the lock of the store. So a time is one cut through the versions, also when the system clock is set back or two servers disagree.
- Marks and the lock file of the servers are those of the stream log: only what a server that is gone left open is taken as committed at a start, not what a running one has.

### Which version is meant

- **Time and offset**: everything committed up to then. `BEFORE` leaves out what was committed at that very moment (an assumption, a recording can't tell), but for both words a time that is now is the last committed version with the session's own changes, whatever the log says. So a clock that was set back loses no rows from `OFFSET => 0`.
- **Statement**: one that changed a table is found by its id in the log, so also after a restart. For the others, `BEGIN` and `COMMIT` among them, and for those whose changes were rolled back or cleaned from the log, the server remembers in memory the version and the time at which they ran, or the transaction they belong to. The retention is checked against the statement's time, not the version's. It remembers the last 100,000 statements, about 10 MB. An older one, and after a restart each of these, is `000709`.
- **Open transactions**: their changes count for their own session only, and there only by time. A plain query still sees those of others (ADR 0013), so `AT (OFFSET => 0)` can have fewer rows than the plain query beside it. What Snowflake gives there isn't recorded; by its isolation both would leave them out.
- **The version decides which changes are undone; they are undone in the reverse of the order in which they were made.** The two orders differ when transactions overlap.
- A change can't be undone when a later one that stays has rewritten its partitions. It takes another session's change on top of an open transaction's, which Snowflake's locks prevent. Such a read is `SNOWMOCK-0001`, not a guess.
- `BEFORE` in an open or rolled-back transaction goes one version further back on Snowflake. snowmock gives the last committed version, and the note lists the difference.

The table's definition, its list, the log and the time from which it is known are read in one transaction of the store. Otherwise a commit in between would mix two versions.

### Columns

- A query on an old version uses the table's definition of today. The column ids ([ADR 0009](0009-column-ids-in-partitions.md)) keep a dropped column apart from a new one of its name.
- A clone takes the columns, their names and the keys from the log, and what today's table says of those that still exist.
- `ADD COLUMN` takes an id that neither a partition nor a definition in the log has. A column that was added and dropped before any row was written is in no partition.
- An old row has no value for a column that is `NOT NULL` now and came later. Reading it is `100072`, as recorded, so the scan can't trust `NOT NULL` there. What an identity column gives isn't recorded, and is refused.
- Partitions from before the ids are matched by name. When the log has one, a `RENAME COLUMN` or `DROP COLUMN` starts the history anew.

### Schemas

A clone of a schema takes the tables that had a name in it at that version: the live ones and the kept ones, by the logged names and the logged `DROP`s and `UNDROP`s. A table that was dropped at that time and restored since isn't among them (not recorded). The other objects are those of then as well (recorded 2027-01-02): the store keeps the dropped and replaced ones with their times already. Their renames aren't logged, so a renamed one keeps its name of today; a log of them would be a decision of its own.

### Retention

- **Reading checks.** The time has to be within the days that apply now (`snowmock_catalog::retention`), and not before the time from which the history is known: otherwise `000707`, or `000708` for the future. So the clock alone ends a period; there is no background task.
- **Writing cleans.** When a table is written, and when the server starts, its changes are deleted that are older than the days that apply and older than one day. That least day is why going to 0 and back works. In the same commit the history becomes known from the last one deleted only, so a retention that is raised later can't reach behind it. Changes of open transactions stay. It waits until the oldest change is a tenth of the period older, so that not every write goes through the log.
- **`UNDROP`** of a table, schema or database that was dropped longer ago than its days, and than one day, is `090025`. It is refused, and nothing is deleted.
- **Partition files are not deleted**, as today. A clone, a kept table, a stream's log, an open transaction and now a history can name a file, and a mistake there loses rows. That is a decision and an issue of its own. Until then Time Travel takes no more disk for files than snowmock takes already.

### Data directories

- **Of an older release, opened by this one:** each table gets a history that is known from that moment. Rows, grants and load history are untouched. An earlier time is `000707`. A schema or database that was dropped before counts as dropped at that moment.
- **Of this release, opened by an older one:** it works, and the new tables are ignored. What the older release writes isn't in the log, and undoing the log would give wrong rows. SQLite keeps triggers in the file and runs them in the older release too; ADR 0020 notices such writes that way. Here triggers on the partition list (added and removed) and on a table's columns, keys and name count up (not for the hidden names of a dropped schema or database), and this release puts the counter back after each of its own writes, among them `DROP`, `UNDROP` and a rename. A table whose counter moved, or that has no history row (the older release made, dropped or restored it), starts its history anew before an old version is read or the table is written. Histories without a table are deleted at a start.

## Consequences

- Queries and clones of the past work on an existing data directory without a migration step, for what happens from the first start on.
- Plain queries cost nothing more. A read of the past costs the undoing of all later changes.
- The log of a table with many small `INSERT`s grows until a day, or the retention, has passed: about 4 MB for 10,000 of them. With 90 days it grows for 90 days. It can't be turned off; 0 days still keeps one.
- On a running server a period takes its real time, since the server uses the system clock. A test moves the clock; for a server that waits for `SYSTEM$SNOWMOCK_ADVANCE_TIME` (M6).
- **Not decided here:** `AT (STREAM => …)`, `CREATE STREAM … AT`, `CHANGES` and the standard stream. They need the version that belongs to a stream's offset, which isn't kept. The log is made so that they can use it.
- Isolation stays missing. When it is built, a transaction's private versions are the changes that carry its mark.

## Order of work

1. The clauses are read and checked: syntax, types and constants, a missing table. What needs a version stays `SNOWMOCK-0001`.
2. The log is written, and the histories begin: first in the stores, then by the service (both done). `dropped_container_times` came with what reads it, in step 4.
3. Queries read it, with the errors of the retention period (done).
4. Cleaning the log and `UNDROP` outside the period (both done), `SHOW TABLES HISTORY`.
5. `CLONE … AT` of a table, then of a schema (both done).

## For the maintainer

1. **Partition files stay.** Is it right that a garbage collection is decided separately? Recommended: yes.
2. **`UNDROP` begins to refuse** what is older than its retention, one day by default, also in existing data directories. Snowflake documents it so; what was recorded so far is only the case of 0 days, and a period of one day is being recorded until 2027-01-02. A table can be dropped with a value of its own, which nobody can raise afterwards, and above a database there is nothing to raise, so the way back is the older release. Recommended: refuse, with a note for upgrading. The alternative is to leave `UNDROP` without a period and list the difference.
3. **No switch for the log.** Everyone pays for it in metadata, also those who never use Time Travel. Recommended: no switch until somebody needs one.
