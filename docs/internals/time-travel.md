# Time Travel and retention (recorded, not built yet)

## How Snowflake does it

- Each change of a table makes a new version of it, and an old version is an old list of micro-partitions ([micro-partitions](micro-partitions.md)). Snowflake keeps the old ones for the table's retention period.
- `AT` and `BEFORE` behind a table's name read one of them, chosen by a time, by a distance from now in seconds, by a statement or by a stream. `CLONE` takes the same clauses.
- The period is `DATA_RETENTION_TIME_IN_DAYS` of the table, or of its schema, database or account ([catalog](catalog.md#data_retention_time_in_days)). `UNDROP` works within it too.

References: [Time Travel](https://docs.snowflake.com/en/user-guide/data-time-travel), [AT | BEFORE](https://docs.snowflake.com/en/sql-reference/constructs/at-before), [CREATE … CLONE](https://docs.snowflake.com/en/sql-reference/sql/create-clone).

## How snowmock does it

Not yet: every statement with one of these clauses is `SNOWMOCK-0001`, except `CREATE STREAM` and `CREATE VIEW`, which keep the clause and can't be read. The plan is in #1702.

## Recorded on Snowflake

On 2027-01-01, in `crates/service/tests/recorded_time_travel/`. `recorded_time_travel.rs` runs the statements again; what snowmock answers today stands behind `snowmock:`.

**Which version is read**

- `AT` includes the changes of the moment or statement that it names, `BEFORE (STATEMENT => …)` leaves that statement's out. A statement that changed nothing in the table, such as a `SELECT` or an `INSERT` into another table, gives the version that was current when it ran, with `AT` and with `BEFORE`.
- A statement of another session can be named, and one that failed, also with a syntax error.
- **A transaction is one version.** After the `COMMIT`, each of its statements that changed something stands for the whole of it: `AT` gives what it left, `BEFORE` what was there before its first change. So do its `BEGIN` and its `COMMIT`. A `SELECT` in it gives what was there before it.
- While it is open, its own session reads its changes with `OFFSET => 0` or a time, and not with `AT (STATEMENT => …)`.
- `BEFORE` the first change, or the `BEGIN`, of a transaction that is open or was rolled back gives the version *before* the last committed one (for the `BEGIN` only recorded after a `ROLLBACK`). That looks like an error of Snowflake's. `BEFORE` the second change of an open one gives the last committed version.
- `BEFORE` takes an `OFFSET` and a `TIMESTAMP` like `AT`.

**What is read from it**

- **A query reads the old rows with the columns of today**: a column added since has its default, a dropped one is an unknown name (`000904`), a renamed one has its new name.
- **A clone has the columns of that time**, by their names then, and the keys of that time. A column that was dropped since is back with its type, default and comment. The columns that are still there have today's type, default, comment and `NOT NULL`, and the table has today's comment, clustering key and retention.
- A clone has no history of its own from before it was made (`000707`), and so has a table that replaced another one. `UNDROP`, a rename and `SWAP WITH` take the history along.

**Where it can stand**

- Behind a table or a view, before the alias and before `SAMPLE`. Each side of a join has its own; so have subqueries, the source of an `INSERT`, `UPDATE`, `DELETE` or `MERGE`, `CREATE TABLE … AS`, `IDENTIFIER(…)` and the query of a view.
- Behind a view it goes to every table the view reads, in views below it too, and wins over a clause in the view's text. Behind the name of a CTE it is taken and does nothing.
- Not behind an alias, a subquery in brackets or a table function, nor behind the target of a DML statement (`001003`). A stream is `001857`.
- In `CLONE` it stands directly behind the source, before `COPY GRANTS` and `COMMENT`. `CREATE TABLE … LIKE` doesn't take it.
- `AT` and `BEFORE` are aliases too, where no bracket follows.

**Values**

- `TIMESTAMP`: a time without a zone is in UTC, whatever the session's time zone is; text and a `DATE` are cast. `NULL` is `000707`.
- `OFFSET`: a whole number of seconds, 0 or less, also computed, from a variable or a subquery. `-1.0` is one, `-1.0::FLOAT`, `'-1'`, `NULL`, `TRUE` and any positive number are not (`002038`).
- `STATEMENT`: any constant text. `STREAM`: the stream's full name in text.
- A value that isn't constant is `001015`, a column `000904`.

**Errors**

| Code | SQLSTATE | When |
|---|---|---|
| `000707` | `02000` | the time is outside the retention period, or before the table was made |
| `000708` | `02000` | the time is in the future |
| `000709` | `02000` | the statement is not known |
| `000713` | `22023` | the statement is one that can't be named: each recorded DDL statement, also `CREATE TABLE … AS`, and `SHOW`, `SET` and `ALTER SESSION`. `TRUNCATE` can be |
| `002038` | `22000` | the value of `OFFSET` has the wrong type or is positive |
| `091111` | `02000` | the stream is not known |
| `091930` | `2F003` | a stream or `CHANGES` from before change tracking was on |

- A missing table is `002003` before the value is looked at, a syntax error comes before both.
- `CREATE VIEW` takes a clause that fails when the view is read.

**Retention**

- With 0 days a table has only what is current: `OFFSET => 0` and `CURRENT_TIMESTAMP()` work, and each statement is `000707`, the last one too.
- A schema's value reaches the tables without one of their own at once.
- Going to 0 and back to 1 within seconds gives the old versions back, also those that were written with 0. So Snowflake removes them later, not with the `ALTER`.
- A table that is dropped while it has 0 days is gone for `UNDROP` (`090025`), also when the schema gets more days afterwards, and `UNDROP` restores the one that was dropped before it. One that was dropped with 1 day can be restored after its schema went to 0.
- `SHOW TABLES HISTORY` lists dropped tables with the days that apply now, also those that `UNDROP` can't restore.
- A transient and a temporary table have Time Travel like others, for one day at most.

**Streams**

- `CREATE STREAM … ON TABLE t AT | BEFORE (…)` starts there. `AT (STREAM => 's')` starts where `s` stands, and behind a table it reads the version at the offset of `s`, which can be a stream on another table.

## Not verified against Snowflake

- [ ] What happens when a period has really passed: reading, `UNDROP`, and raising `DATA_RETENTION_TIME_IN_DAYS` afterwards. Tables for it were made on 2027-01-01.
- [ ] `CREATE SCHEMA … CLONE … AT` and `CREATE DATABASE … CLONE … AT`, among them a table that was made after that time.
- [ ] Whether another session's open transaction shows in `AT (OFFSET => 0)`.

## Differences

- None of it works yet; see above.
