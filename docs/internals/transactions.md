# Transactions (fidelity L2)

## How Snowflake does it

- A transaction groups statements so that all of their changes are kept (`COMMIT`) or none (`ROLLBACK`).
- `BEGIN` or `START TRANSACTION` opens one explicitly. With the session parameter `AUTOCOMMIT` off, the first statement that changes data opens one implicitly, and it stays open until `COMMIT` or `ROLLBACK`.
- A statement that changes the catalog (DDL) commits the open transaction first and then runs in a transaction of its own.
- Isolation is read committed: a statement sees the data committed before it started, and a transaction's changes are invisible to other sessions until it commits. Statements that change the same rows wait for each other through locks.
- A transaction of a session that ends is rolled back.

References: [Transactions](https://docs.snowflake.com/en/sql-reference/transactions), [BEGIN](https://docs.snowflake.com/en/sql-reference/sql/begin), [COMMIT](https://docs.snowflake.com/en/sql-reference/sql/commit), [ROLLBACK](https://docs.snowflake.com/en/sql-reference/sql/rollback), [AUTOCOMMIT](https://docs.snowflake.com/en/sql-reference/parameters#autocommit).

## How snowmock does it

A table version is a list of partitions ([micro-partitions](micro-partitions.md)), and every change swaps the list. A transaction's changes are applied at once and remembered, so that they can be taken back ([ADR 0013](../adr/0013-transactions-undo-without-isolation.md)).

1. **`snowmock-sql`** (`transaction.rs`) reads `BEGIN [WORK | TRANSACTION] [NAME <name>]` and `START TRANSACTION [NAME <name>]`. Comments can stand before, between and after the words, as on Snowflake (recorded 2026-12-26); dbt sends one with every statement. Only these whole statements open a transaction; a `BEGIN` with more after it is a scripting block and is left to the other parsers.
2. **`snowmock-service`** keeps a `Transaction` in each session (`txn.rs`). Before a statement runs, the dispatcher decides what it means for the transaction:
   - `BEGIN` opens one; in an open one it changes nothing.
   - `COMMIT` and `ROLLBACK` end it; without one they succeed and do nothing.
   - `CREATE`, `ALTER`, `DROP`, `UNDROP` and `TRUNCATE TABLE` commit an open transaction first, except `CREATE STAGE`, `CREATE FILE FORMAT`, `ALTER TABLE … RENAME COLUMN` and the rename of an object in a schema (`ALTER TABLE`, `VIEW`, `SEQUENCE`, … `RENAME TO`), which do nothing to it. Nor does some DDL that changes nothing: a `CREATE` (not a `CLONE`) that finds its object, and a `CREATE TABLE`, `DROP TABLE` or `ALTER TABLE` that names what isn't there ([views and CTAS](views-and-ctas.md); recorded 2026-12-26). Drivers create a stage for [large array binds](sessions.md), maybe inside a transaction.
   - `GRANT` and `REVOKE` do nothing to it, and are not undone with it ([grants](grants.md)).
   - With `AUTOCOMMIT` off, any other statement that reads or changes tables or the catalog opens one. `SET`, `USE`, `ALTER SESSION` and a `SELECT` of constants don't.
   - `ALTER SESSION SET AUTOCOMMIT = TRUE` (or `UNSET AUTOCOMMIT`) commits an open transaction, as a driver expects when autocommit is turned back on.
3. A session's statements write through `Recording`, a wrapper around the metadata store. While a transaction is open, it remembers for each table whose partitions change: the partitions each change added and removed, and the files recorded in the load history ([stages](stages.md)). So `INSERT`, `UPDATE`, `DELETE` and `COPY INTO` are all covered without knowing about transactions, and so is any statement added later that changes a table through the store.
4. **`ROLLBACK`** goes through the remembered tables. From a table's current list it removes the partitions the transaction added, and it appends the ones the transaction removed. Partitions that other sessions added meanwhile stay; a table that nobody else touched gets its old list back, in its old order. The files the transaction loaded leave the load history, so a `COPY` can load them again, and a history that an `INSERT OVERWRITE` emptied comes back. A table that was renamed meanwhile is found by the time it was made, and all the transaction did to it under any of its names is undone together. So is one that got the name of a temporary table of the session, which hides it (recorded 2027-01-01); up to v0.25.0, where only another session could rename it so inside a transaction, that was `SNOWMOCK-0001`. A table that was dropped or replaced is skipped; what the transaction wrote to a new table of its name is undone there.
5. Changes of a table's partition list are made one at a time over all sessions (a lock in `txn.rs`), so that a transaction learns exactly what its own change added and removed.
6. Closing a session rolls back its open transaction. Changes that can't be undone exactly stay, without an error. Every answer to a driver lists `AUTOCOMMIT` among its parameters, at login and after a statement: the Python connector commits or rolls back at the end of a `with` block only when it reads that autocommit is off, so with it on a transaction opened by `BEGIN` is left to the logout, which rolls it back. Versions up to v0.21.0 sent the parameter to the JDBC driver only, and such a `with` block committed.
7. The log of added rows, which append-only streams read ([micro-partitions](micro-partitions.md#the-log-of-added-rows)), gets a transaction's entries marked as open, and no stream has them. `COMMIT` gives them a new place at the end of the log, and `ROLLBACK` removes them in the step that puts the tables back. The entries of a table that a `ROLLBACK` can't undo are kept, as its rows are. A server that starts does what `COMMIT` does with those that an earlier one left open. A `COMMIT` that can't write this, or a `ROLLBACK` that can't write the metadata store, fails, and the transaction stays open. Where nobody can try again, at the end of a session or of a block, the transaction ends and its rows stay; the streams can get them only at the next start. `BEGIN` notes the end of the log, and a stream that is read in the transaction ends there: it has neither the transaction's own rows nor what other sessions commit meanwhile.
8. A stream that a statement of the transaction consumes ([micro-partitions](micro-partitions.md#the-log-of-added-rows)) has its offset moved at once, as the rows are written at once. `ROLLBACK` puts it back in the same step. When a table that a consuming statement wrote can't be undone, because another session rewrote it, the offset stays, or its rows would be given twice; the error names the stream. Where the transaction copied such rows on from that table to another one, only the first table counts.

## Differences

- There is no `END` or `ABORT` statement, as on Snowflake: both are syntax errors, `001003` (recorded 2027-01-01, #1641). Up to v0.25.0 they committed and rolled back, also the caller's transaction from a block.
- There are no savepoints, as on Snowflake: `SAVEPOINT`, `RELEASE SAVEPOINT` and `ROLLBACK TO SAVEPOINT` are syntax errors, `001003` (recorded 2026-12-26, #871).
- **No isolation.** Other sessions see a transaction's changes before it commits, and see them disappear at a `ROLLBACK`. A statement inside a transaction sees what other sessions change meanwhile. Snowflake is read committed.
- **A clone by another session** ([catalog](catalog.md#create-table--clone)) of a table that an open transaction changed has those changes, and keeps them after a `ROLLBACK`. Snowflake clones committed data only.
- **No locks between statements.** Two transactions can change the same rows. The later `UPDATE` or `DELETE` waits only while the other statement runs, not until its transaction ends; Snowflake makes it wait for the transaction, or fail (`LOCK_TIMEOUT`).
- **A transaction is lost when the server stops.** What it changed stays, as if it had committed.
- **A rollback after another session rewrote partitions the transaction wrote** (an `UPDATE` or `DELETE` that touched a partition the transaction had inserted or rewritten) fails with `SNOWMOCK-0001` for that table: both sessions' rows are in one partition by then. The transaction ends, and its changes to that table are kept. On Snowflake the other session would have waited for the transaction.
- **A `TRUNCATE` or an `INSERT OVERWRITE` by another session** of a table from which the transaction only deleted rows is undone in part by the `ROLLBACK`: the rows the transaction deleted come back.
- **A table is known by the time it was made.** Two tables made in the same microsecond can be taken for each other once one of them is renamed or dropped during a transaction. So can they when another session has rewritten one of them and a `ROLLBACK` leaves it: a stream that was consumed into the other one stays consumed. The server's clock makes that practically impossible; a test's clock that stands still does not.
- `TRUNCATE TABLE` commits like DDL and is not undone, as on Snowflake (recorded 2026-12-25).
- **DDL that doesn't commit.** On Snowflake (recorded 2026-12-26, with the statements of `scripts/record/cases/round2/53_staged_binds.sql` and more) `CREATE STAGE`, temporary or not, `CREATE FILE FORMAT`, `CREATE SEQUENCE`, `ALTER STAGE … SET` and `ALTER TABLE … RENAME COLUMN` (also when it fails) leave an open transaction as it is. So does `ALTER … RENAME TO` of a table, view, materialized view, sequence, file format, stage, function, procedure, tag, masking, row access, password or session policy, also when it fails (recorded 2027-01-01, #1635); a schema too, which snowmock can't rename. Up to v0.25.0 it committed here. `SWAP WITH` commits. `CREATE TABLE`, also a temporary one, `ALTER TABLE … ADD COLUMN` and `DROP STAGE` commit it. Here `CREATE SEQUENCE` and `ALTER STAGE … SET` commit it too, as does a rename with `AUTOCOMMIT` off (not recorded: a procedure or a block can't turn it off) and of a warehouse, role, user or database (not recorded). Other types aren't recorded.
- Not supported: `SHOW TRANSACTIONS`, `CURRENT_TRANSACTION()`, `TRANSACTION_ABORT_ON_ERROR`, `SYSTEM$ABORT_TRANSACTION`. For those in blocks and procedures see [scripting](scripting.md).
- The statement type id of `BEGIN` (`0x5400`) is recorded ([catalog](catalog.md)); those of `COMMIT` and `ROLLBACK` are too.

## Recorded on Snowflake

Run on 2026-12-25 against Snowflake 10.44, in one Snowflake Scripting block for each case, so that the statements share a session:

- `BEGIN; INSERT …; BEGIN; INSERT …; ROLLBACK;` leaves 0 rows: a second `BEGIN` opens no second transaction, and the `ROLLBACK` undoes both inserts. snowmock does the same.
- `BEGIN; INSERT …; TRUNCATE TABLE t; ROLLBACK;` leaves 0 rows: the `TRUNCATE` commits the transaction and is not undone. snowmock does the same.
- `BEGIN; INSERT …; CREATE OR REPLACE TABLE u (…); ROLLBACK;` leaves 1 row: DDL commits the open transaction. snowmock does the same.
- `BEGIN; INSERT OVERWRITE INTO t …; ROLLBACK;` brings back the old rows and the load history: a `COPY` of a file that was loaded before loads nothing. snowmock does the same.
- `BEGIN; INSERT …; GRANT SELECT ON TABLE t TO ROLE r; ROLLBACK;` leaves 0 rows and the grant: `GRANT` and `REVOKE` neither commit the open transaction nor belong to it. snowmock does the same.
- `ALTER SESSION SET AUTOCOMMIT` can't be run in a scripting block (`090246`, `25000`), so the autocommit cases below need a driver session.

Recorded on 2026-12-30 with the Python connector 4.8.1 (`scripts/record/driver.py --part session`): the answers to the login and to `ALTER SESSION SET AUTOCOMMIT` list the parameter, and after `BEGIN; INSERT …` in a `with` block the table is empty. snowmock does the same.

## Not verified against Snowflake

Setup: `CREATE TABLE t (id NUMBER, name VARCHAR);`

- [ ] `ALTER SESSION SET AUTOCOMMIT = FALSE; INSERT INTO t VALUES (1, 'a'); ALTER SESSION SET AUTOCOMMIT = TRUE; ROLLBACK;` then the count. snowmock: 1, turning `AUTOCOMMIT` on commits the open transaction. The same after an explicit `BEGIN`.
- [ ] With `AUTOCOMMIT` off: does a `SELECT` open a transaction, and does `SHOW TABLES`? snowmock: yes to both. It shows in what an append-only stream gives, which ends where the transaction began.
- [ ] `BEGIN NAME t1`, `BEGIN WORK`, `START TRANSACTION NAME t1`: accepted? And `BEGIN TRANSACTION READ ONLY`. snowmock: the first three, not the last.
- [ ] `ROLLBACK` and `COMMIT` without a transaction: the result. snowmock: `Statement executed successfully.`
- [ ] `BEGIN; COPY INTO t FROM @s; ROLLBACK; COPY INTO t FROM @s;`: is the file loaded by the second `COPY`? snowmock: yes.
- [ ] A failing statement inside a transaction (`INSERT INTO t VALUES ('x', 'a')`): is the transaction still open, and are the earlier statements kept at `COMMIT`? snowmock: yes to both.

## Try it

```sql
CREATE TABLE t (id NUMBER, name VARCHAR);
INSERT INTO t VALUES (1, 'kept');
BEGIN;
UPDATE t SET name = 'changed';
INSERT INTO t VALUES (2, 'gone');
ROLLBACK;
SELECT * FROM t;   -- 1, kept
```
