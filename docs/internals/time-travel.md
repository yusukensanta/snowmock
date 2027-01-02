# Time Travel and retention (being built)

## How Snowflake does it

- Each change of a table makes a new version of it, and an old version is an old list of micro-partitions ([micro-partitions](micro-partitions.md)). Snowflake keeps the old ones for the table's retention period.
- `AT` and `BEFORE` behind a table's name read one of them, chosen by a time, by a distance from now in seconds, by a statement or by a stream. `CLONE` takes the same clauses.
- The period is `DATA_RETENTION_TIME_IN_DAYS` of the table, or of its schema, database or account ([catalog](catalog.md#data_retention_time_in_days)). `UNDROP` works within it too.

References: [Time Travel](https://docs.snowflake.com/en/user-guide/data-time-travel), [AT | BEFORE](https://docs.snowflake.com/en/sql-reference/constructs/at-before), [CREATE … CLONE](https://docs.snowflake.com/en/sql-reference/sql/create-clone).

## How snowmock does it

A query reads an old version by `OFFSET`, `TIMESTAMP` and `STATEMENT`. The `CLONE` of a table and of a schema takes the same. A clone of a database at a version, and everything about streams, are still `SNOWMOCK-0001`. The plan is [ADR 0022](../adr/0022-time-travel-from-a-log-of-changes.md) (#1702).

- `time_travel.rs` in `snowmock-sql` takes each clause of a query out of the parser's form, in which it is a call of a function `AT`, and keeps it as a word, a key and a value, so that variables and binds are put into the value like everywhere. Before the query goes to the engine, which would drop a clause, each table with one is replaced by another (`with_version_tables`), which has the partitions of the old version and the table's name as its alias; a query that still has a clause can't be rendered.
- `data_exec/versions.rs` in `snowmock-service` computes the values in their order, and from each the changes that the version has (`Cut`). The first error is kept until the engine has planned the query, so a missing table or an unknown column comes first.
- **The list of an old version** comes from one read of the table, its partitions and its log (`MetadataStore::past`): the current list with the changes undone that the version doesn't have. The columns are those of today, matched by their ids.
- **By time**: what was committed up to then, and of the session's open transaction what it had changed by then. The statement's own time is the version of now, whatever the log says: all that is committed, and the session's own changes.
- **By statement**: one that changed a table is found in the log by its id, also after a restart. The others are in memory (`statements.rs`), the last 100,000 with the version at which each began, and for a `BEGIN`, a `COMMIT` and DML the transaction. In a committed transaction each of these stands for the version that the transaction made. For a temporary table, whose versions count in its session, a statement of another session gives the version of the time when it ran.
- **The period** is checked with the days that apply now, for a statement by the time when it ran. So is that the history reaches back that far, and that the table was there (`000707`).
- A clause behind a view goes to every table that the view's query reads (`push`), and one behind a name of a `WITH` is only checked for its columns. What a function in the view reads is as it is now, as on Snowflake.
- `CREATE VIEW` and a description of a view ignore the values, and a request that only describes a statement does so when a bind is missing: the columns are those of now in every version.
- **`CREATE TABLE … CLONE … AT`** (`as_of` in `data_exec/versions.rs`) takes the columns, their names, their order and the keys from the log, where a change since has noted them, and all else from the table of today: the type, the default, the comment and `NOT NULL` of a column that is still there. Of one that is gone it has what it was last. An identity column goes on where the source's stands. **`CREATE SCHEMA … CLONE … AT`** (`tables_of_then`) looks at every table that is in the schema, was dropped from it, or had a name in it according to the log (`MetadataStore::schema_pasts`). It clones those that were there in that version, by the logged names, `DROP`s and `UNDROP`s. Of the other objects it takes those that were made by then and not dropped or replaced (`MetadataStore::object_pasts`; the store keeps the dropped ones with their times). The value is computed before the statement takes its locks, and an error of it comes after all others. `CREATE STREAM` keeps the clause, and the stream can't be read.

### The log of a table's changes

Every change of a table is logged ([ADR 0022](../adr/0022-time-travel-from-a-log-of-changes.md)). It grows with each change, by a few hundred bytes for an `INSERT`.

- **What is logged** (`history.rs` in `snowmock-catalog`): for each change the paths of the partitions that it added, all that the catalog has of those it took out, and their places in the list. For a change of the columns, the keys or the name, what these were before. That the table was dropped or restored. An `INSERT` also moves the sequence of an identity column: that alone is no change of the table.
- **Undoing** (`TableHistory::undone`): an old version is the current list with the changes of later versions undone, the last one first. Where a later change that stays has rewritten what an undone one added, no list has the one without the other, and there is no answer.
- **Who changes it** (`Author`): the statement, the time and the mark of its transaction are a matter of the thread. The store that a session's statements write through sets them for each change (`Recording` in `txn.rs`). The time is read when the store has its lock, and isn't that of the statement's start: a version of a time in between was read without the change. Another server on the directory can still read in the moment between that and the commit. A change without an author isn't logged and ends the history of its table, which begins anew with the next one.
- **Which statement can be named**: the log has for each whether `AT (STATEMENT => …)` takes it (`naming` in `lib.rs`), and so has the list in memory.
- **Cleaning**: a write to a table, and the start of a server, deletes the table's changes that became versions longer ago than its retention period, and than one day (`clean` in `sqlite/history.rs` and `history.rs`). It does so when the oldest one is a tenth of the period older than that, or each write would go through the log for one change. The day is why going to 0 days and back brings the old versions back. From then on the history is known from the last change that went, also when the period is raised later. Changes of an open transaction stay. So does the history of a dropped table, until it is back and written to or the server starts. No partition file is deleted.
- **Temporary tables** have their log in the session's own store, with versions of its own. It can't put anything back, so it is settled after the catalog has kept what it has of the transaction.
- **A transaction that nobody can end** (one that broke down, or whose end can't be written) stays open in the log until the next start, as in that of the streams. Its rows are in the table, and no older version has them.
- **Versions and times** (`Moment`): a change outside a transaction gets the next version in its own commit. Those of a transaction get one together, by `settle_changes`; DDL doesn't wait for it. What a statement writes in one commit of the store is one version too, as the tables of an `INSERT ALL`. The time is the later of the clock and the last version's. A `ROLLBACK` takes the transaction's changes out of the log, with the writes that undid them, but for a table that it couldn't undo.
- **Where**: `table_histories`, `table_changes`, `changed_partitions` and `history_clock` (`sqlite/history.rs`); the memory store has the same. A history follows its table through a rename, and goes with the kept version while the table is dropped.
- **An older version** works on the same directory and ignores the tables. Its writes are noticed by triggers, which SQLite keeps in the file: a partition added or removed and a change of the columns, the keys or the name raise a counter of the history. This version puts it back at the end of each of its own transactions. A history whose counter has moved isn't read, and begins anew with the next write or start. The hidden names of a dropped schema or database don't count.
- **A server that starts** begins the history of each table that has none, as all of a data directory from an older version, commits what a stopped one left open, at the time of the start, and leaves that of a running one alone, as in the [log of added rows](micro-partitions.md#the-log-of-added-rows).
- Every change of the store now takes SQLite's write lock first and waits for another server there. One that read first and then wrote failed at once.

`time_travel.rs` in `snowmock-sql` also tells a clause from an alias: `at` and `before` are names where no bracket follows, and behind a table in a query a bracket after them has to hold one key, `=>` and a value (`001003`). Up to v0.26.0 a table with the alias `at` or `before` without `AS` was a syntax error.

## Recorded on Snowflake

On 2027-01-01 and 2027-01-02, in `crates/service/tests/recorded_time_travel/`. `recorded_time_travel.rs` runs the statements again; what snowmock answers today stands behind `snowmock:`.

**Which version is read**

- `AT` includes the changes of the moment or statement that it names, `BEFORE (STATEMENT => …)` leaves that statement's out. A statement that didn't write to the table, such as a `SELECT` or an `INSERT` into another table, gives the version that was current when it ran, with `AT` and with `BEFORE`.
- A name in full, `db.s.t.id`, still means the table that has a clause (recorded 2027-01-02).
- A statement that failed can be named, also one with a syntax error. So can one of another session (seen while recording; each file is one session).
- An `UPDATE` that changes no row makes a version all the same. It shows in what stands below about a `ROLLBACK`, and in a transaction: after the `COMMIT` it stands for the whole of it like the others.
- **A transaction is one version.** After the `COMMIT`, each of its statements that changed something stands for the whole of it: `AT` gives what it left, `BEFORE` what was there before its first change. So do its `BEGIN` and its `COMMIT`. A `CREATE TABLE … CLONE` or `… AS` that commits the open transaction itself has its changes too, when it names one of its DML statements, also one without rows; when it names the `BEGIN`, it has what was there before (recorded 2027-01-02). A `SELECT` before its first change gives what was there before it.
- While it is open, its own session reads its changes with `OFFSET => 0` or a time, and not with `AT (STATEMENT => …)`.
- `BEFORE` the first change, or the `BEGIN`, of a transaction that is open or was rolled back gives the version *before* the last committed one (for the `BEGIN` only recorded after a `ROLLBACK`). So after an `UPDATE` without rows it gives the right rows. That looks like an error of Snowflake's. `BEFORE` the second change of an open one gives the last committed version.
- **A block and a `CALL`** that inserted rows give the version from before them with `AT`, and with `BEFORE` the one before that (recorded 2027-01-02).
- `INSERT ALL` is one statement for each of its tables. A time between a `DROP` and the `UNDROP` gives the rows (recorded 2027-01-02).
- `BEFORE` takes an `OFFSET` and a `TIMESTAMP` like `AT`.

**What is read from it**

- **A query reads the old rows with the columns of today**: a column added since has its default, a dropped one is an unknown name (`000904`), a renamed one has its new name. An identity column added since is `NULL`. A value that doesn't fit a type that is narrower now is an error (`100071`) (both recorded 2027-01-02).
- **A clone has the columns of that time**, by their names then, and the keys of that time. A change of a type, a default, a comment or `NOT NULL` is not undone, and a column that was dropped since has those that it had last (recorded 2027-01-02). The columns that are still there are as today but for the name, and the table has today's comment, clustering key and retention. The key's text stays also when it names a column that the clone doesn't have, or that another one of its columns is called now (recorded 2027-01-02).
- A clone has no history of its own from before it was made (`000707`), and so has a table that replaced another one. `UNDROP`, a rename and `SWAP WITH` take the history along.

**Where it can stand**

- Behind a table or a view, before the alias and before `SAMPLE`. Each side of a join has its own; so have subqueries, the source of an `INSERT`, `UPDATE`, `DELETE` or `MERGE`, `CREATE TABLE … AS`, `IDENTIFIER(…)` and the query of a view.
- Behind a view it goes to every table the view reads, in views below it too, and wins over a clause in the view's text. Behind the name of a CTE it is taken and does nothing. It doesn't reach the tables that a function in the view reads: `SELECT * FROM v AT (OFFSET => 5)` gives a row when `v` is `SELECT f()` (recorded 2027-01-02).
- Not behind an alias, a subquery in brackets or a table function, nor behind the target of a DML statement (`001003`). A stream is `001857`.
- In `CLONE` it stands directly behind the source, before `COPY GRANTS` and `COMMENT`. `CREATE TABLE … LIKE` doesn't take it.
- `AT` and `BEFORE` are aliases too, where no bracket follows.

**Values**

- `TIMESTAMP`: a time without a zone is in UTC, whatever the session's time zone is; text and a `DATE` are cast. `NULL` is `000707`.
- `OFFSET`: a whole number of seconds, 0 or less, also computed, from a variable or a subquery. `-1.0` is one, `-1::FLOAT`, `'-1'`, `NULL`, `TRUE` and any positive number are not (`002038`).
- `STATEMENT`: any constant text. `STREAM`: the stream's name in text, in any case, which is looked for in the current schema when it isn't full.
- `STREAM`: a value that is no text is `000716`. Its text names `AT` also behind a `BEFORE`.
- A value that isn't constant is `001015`, a column `000904`, an aggregate `002083`. What fails when it is computed, as `1/0`, isn't constant, nor is a call that gives an `ARRAY` or a `VARIANT`. A subquery is constant when Snowflake knows its value without reading the table: `(SELECT MAX(id) FROM t)` is, `(SELECT id FROM t)` isn't.
- The query is compiled first: an unknown column or a missing table of the statement comes before a wrong value. Of two wrong values the first one counts.
- Nothing looks at the value behind a view that reads no table. Behind a name of a `WITH` only a column is an error.

**Errors**

| Code | SQLSTATE | When |
|---|---|---|
| `000707` | `02000` | the time is outside the retention period, or before the table was made; also a time that 64 bits of nanoseconds can't hold, as in 2263, and `NULL` |
| `000708` | `02000` | the time is in the future |
| `000709` | `02000` | the statement is not known |
| `000713` | `22023` | the statement is one that can't be named: all DDL, `COMMENT`, `SHOW`, `DESCRIBE`, `EXPLAIN`, `LIST`, `USE`, `SET`, `UNSET` and `ALTER SESSION`. `SELECT`, DML, `TRUNCATE`, `COPY` both ways, `BEGIN`, `COMMIT`, `CALL` and `EXECUTE IMMEDIATE` can be |
| `000716` | `42804` | the value of `STREAM` is no text |
| `001007` | `22023` | the value of `TIMESTAMP` can't be cast, as `TRUE`, a `TIME`, a `FLOAT`, bytes, an `ARRAY` or an `OBJECT` |
| `002038` | `22000` | the value of `OFFSET` has the wrong type or is positive; the same for `VERSION => 1` |
| `100072` | `22000` | an old row has no value for a column that is `NOT NULL` now, and the query reads it |
| `091111` | `02000` | the stream is not known |
| `091930` | `2F003` | a stream or `CHANGES` from before change tracking was on |

- A missing table is `002003` before the value is looked at, a syntax error comes before both.
- `CREATE VIEW` takes a clause that fails when the view is read, but no unknown column in it or in the query (`000904`) and no missing table (`002003`).

**Retention**

- With 0 days a table has only what is current: `OFFSET => 0` and `CURRENT_TIMESTAMP()` work, and each statement is `000707`, the last one too.
- A schema's value reaches the tables without one of their own at once.
- Going to 0 and back to 1 within seconds gives the old versions back, also those that were written with 0. So Snowflake removes them later, not with the `ALTER`.
- A table that is dropped while it has 0 days is gone for `UNDROP` (`090025`), also when the schema gets more days afterwards, and `UNDROP` restores the one that was dropped before it. One that was dropped with 1 day can be restored after its schema went to 0.
- `SHOW TABLES HISTORY` lists dropped tables with the days that apply now, also those that `UNDROP` can't restore. snowmock has the statement, but not the tables that were dropped with 0 days ([catalog](catalog.md#undrop-table)).
- A transient and a temporary table have Time Travel like others, for one day at most.

**Schemas**

- `CREATE SCHEMA … CLONE … AT` makes the tables that were there at that time, under their names then: one that was renamed has its old name, one that was dropped since is back, one that was made since is missing. A foreign key names the parent as it was called then.
- The other objects are those of then too (recorded 2027-01-02 for views, sequences, file formats, functions, stages and streams): a replaced one has its old definition, and a rename is undone. A comment of a view that was changed since is the one of today. So is the position of a sequence: after one `NEXTVAL` the clone goes on at 101, which is where Snowflake's next cached values begin.
- An offset and a statement say the version like a time does, and the history of the clone begins when it is made (`000707` before that). The source keeps its own.
- A table whose retention doesn't reach back that far makes the statement fail with `000707`, which names the table. `IGNORE TABLES WITH INSUFFICIENT DATA RETENTION` leaves it out. A time before the schema was made is `000707` for the schema.

**Streams**

- `CREATE STREAM … ON TABLE t AT | BEFORE (…)` starts there. `AT (STREAM => 's')` starts where `s` stands, and behind a table it reads the version at the offset of `s`, which can be a stream on another table.

## Not verified against Snowflake

- [ ] What happens when a period has really passed: reading, `UNDROP`, and raising `DATA_RETENTION_TIME_IN_DAYS` afterwards. Tables for it were made on 2027-01-01.
- [ ] `CREATE DATABASE … CLONE … AT`, and what a schema clone of the past does with the changes of an `ALTER` other than a rename, with tasks and with pipes.
- [ ] `BEFORE (TIMESTAMP => …)` at the very moment of a commit.
- [ ] Whether `PUT`, `GET`, `REMOVE` and `GRANT` can be named. Here they can't.
- [ ] Whether old values that fit a narrower type are read, and what a column with a sequence as its default gives for a row from before it.
- [ ] DML that failed in a transaction that was committed then. Here it stands for the transaction, as DML without rows does.
- [ ] A clause in the body of a function.
- [ ] Whether another session's open transaction shows in `AT (OFFSET => 0)`.

## Differences

- `AT (STREAM => …)`, `CREATE DATABASE … CLONE … AT` and the body of a function with a clause, or with a view that has one, are `SNOWMOCK-0001`.
- **After a restart** a statement that changed no table is unknown (`000709`), as is one before the last 100,000. Nothing from before the first start of this version on a data directory can be read (`000707`), nor from before an older version wrote to the table.
- `BEFORE` a statement of a transaction that is open or was rolled back gives the last committed version, and `BEFORE` a block or a `CALL` the one from before it. Snowflake goes one further back.
- `SNOWMOCK-0001` where the log can't tell the rows: an old row has no value for a column that is `NOT NULL` now (`100072` on Snowflake, and only when the query reads the column) or whose default is a sequence, a column's type is narrower now (also when the old values fit), or another session has rewritten rows of an open transaction since.
- `CREATE SCHEMA … CLONE … AT` is `SNOWMOCK-0001`:
  - when a table of then has a foreign key to a key that has another name or other column names today, or was made into the primary key since, or to a table that `IGNORE TABLES …` leaves out;
  - when two of its objects have one name, because one of them was renamed since, or a stream is on a table or view that wasn't there under the name that the stream has for it;
  - when the default of a column reads a sequence that was made after that time, because a default is the one of today;
  - with the clause behind a `COMMENT`, and with `IGNORE HYBRID TABLES`.
- **In such a clone a view or another object that was renamed since has its name of today**, and the schema that it is in today, and so has what names it; Snowflake undoes the rename. One that was dropped and restored counts as never dropped. A task has the predecessors that it has today: without one that was dropped since, where `DROP TASK` took it out, and a finalizer without its root. With a statement of a transaction, the other objects are those of the time when it ran, and the tables those of the commit; after a restart, when that time is forgotten, both are those of the commit, and what the DDL made or dropped that committed the transaction counts too.
- In such a clone a table is missing without an error when it was dropped with a retention of 0 days, or moved to a schema or database that is dropped now, or moved to another schema when the log of that is cleaned already. One that was being made at that time makes it fail (`000707`). A table or another object that is gone today comes back without grants (not recorded). A foreign key is missing, and not refused, when its parent has been dropped since and was left out or got the primary key after that time, or when the key that it refers to was renamed (or its column was) and then dropped. One that was gone already is refused when its parent has another key of the same `CREATE TABLE` and was dropped since.
- A plain query sees the open changes of other sessions ([ADR 0013](../adr/0013-transactions-undo-without-isolation.md)), and one with `AT (OFFSET => 0)` doesn't.
- What `UNDROP` can't restore any more is kept all the same, with its history.
- A value with a subquery that reads a table or a query of a `WITH` is `SNOWMOCK-0001`, one with two columns too (`002096` on Snowflake), and a subquery without rows is a `NULL` (`001015`).
- The text of `001015` and `001007` has the value as it was written, in capitals where Snowflake has them: not what Snowflake makes of a subquery or a cast. `001857` doesn't say where the stream stands.
- The syntax error of a malformed clause names `at` or `before`, without the place. `CREATE TABLE … LIKE … AT` is `SNOWMOCK-0001`, a syntax error on Snowflake. `CREATE VIEW` and `CREATE STREAM` take a malformed one, and `CREATE VIEW` a value with an unknown function (`002139`): the view can't be read.
- `CREATE STREAM … AT | BEFORE` is taken with a value that Snowflake refuses (`000707`, `000709`, `091930`).
