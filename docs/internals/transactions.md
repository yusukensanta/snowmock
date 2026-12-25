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

1. **`snowmock-sql`** (`transaction.rs`) reads `BEGIN [WORK | TRANSACTION] [NAME <name>]` and `START TRANSACTION [NAME <name>]`. Only these whole statements open a transaction; a `BEGIN` with more after it is a scripting block and is left to the other parsers.
2. **`snowmock-service`** keeps a `Transaction` in each session (`txn.rs`). Before a statement runs, the dispatcher decides what it means for the transaction:
   - `BEGIN` opens one; in an open one it changes nothing.
   - `COMMIT` and `ROLLBACK` end it; without one they succeed and do nothing.
   - `CREATE`, `ALTER`, `DROP`, `UNDROP` and `TRUNCATE TABLE` commit an open transaction first.
   - With `AUTOCOMMIT` off, any other statement that reads or changes tables or the catalog opens one. `SET`, `USE`, `ALTER SESSION` and a `SELECT` of constants don't.
   - `ALTER SESSION SET AUTOCOMMIT = TRUE` (or `UNSET AUTOCOMMIT`) commits an open transaction, as a driver expects when autocommit is turned back on.
3. A session's statements write through `Recording`, a wrapper around the metadata store. While a transaction is open, it remembers for each table whose partitions change: the partitions each change added and removed, and the files recorded in the load history ([stages](stages.md)). So `INSERT`, `UPDATE`, `DELETE` and `COPY INTO` are all covered without knowing about transactions, and so is any statement added later that changes a table through the store.
4. **`ROLLBACK`** goes through the remembered tables. From a table's current list it removes the partitions the transaction added, and it appends the ones the transaction removed. Partitions that other sessions added meanwhile stay; a table that nobody else touched gets its old list back, in its old order. The files the transaction loaded leave the load history, so a `COPY` can load them again. A table that was dropped, replaced or renamed meanwhile is skipped.
5. Closing a session rolls back its open transaction.

## Differences

- **No isolation.** Other sessions see a transaction's changes before it commits, and see them disappear at a `ROLLBACK`. A statement inside a transaction sees what other sessions change meanwhile. Snowflake is read committed.
- **No locks.** Two transactions can change the same rows at once. Neither waits, and the later `UPDATE` or `DELETE` starts again from the other's result as outside a transaction; Snowflake makes one wait or fail (`LOCK_TIMEOUT`).
- **A transaction is lost when the server stops.** What it changed stays, as if it had committed.
- **A rollback after another session rewrote the same partitions** (an `UPDATE` or `DELETE` of rows the transaction had inserted) keeps the other session's rewritten partitions, with the transaction's rows in them.
- **A table that another session renames** keeps the transaction's changes at a `ROLLBACK`: the transaction knows it by its name.
- `TRUNCATE TABLE` commits like DDL and is not undone. Whether Snowflake treats it so is not recorded.
- Not supported: `SHOW TRANSACTIONS`, `CURRENT_TRANSACTION()`, `TRANSACTION_ABORT_ON_ERROR`, `SYSTEM$ABORT_TRANSACTION`, transactions in stored procedures, and `BEGIN … END` scripting blocks.
- The statement type id of `BEGIN` (`0x5400`) is recorded ([catalog](catalog.md)); those of `COMMIT` and `ROLLBACK` are too.

## Not verified against Snowflake

Setup: `CREATE TABLE t (id NUMBER, name VARCHAR);`

- [ ] `BEGIN; INSERT INTO t VALUES (1, 'a'); BEGIN; INSERT INTO t VALUES (2, 'b'); ROLLBACK;` then `SELECT COUNT(*) FROM t`. snowmock: 0, the second `BEGIN` opens nothing.
- [ ] `BEGIN; INSERT INTO t VALUES (1, 'a'); TRUNCATE TABLE t; ROLLBACK;` then the count, and the same with `CREATE TABLE u (id NUMBER)` in place of the `TRUNCATE`. snowmock: 0 and 1: both commit the `INSERT`, and the `TRUNCATE` is not undone.
- [ ] `ALTER SESSION SET AUTOCOMMIT = FALSE; INSERT INTO t VALUES (1, 'a'); ALTER SESSION SET AUTOCOMMIT = TRUE; ROLLBACK;` then the count. snowmock: 1, turning `AUTOCOMMIT` on commits the open transaction. The same after an explicit `BEGIN`.
- [ ] With `AUTOCOMMIT` off: does a `SELECT` open a transaction, and does `SHOW TABLES`? snowmock: yes to both, which changes nothing that can be seen.
- [ ] `BEGIN NAME t1`, `BEGIN WORK`, `START TRANSACTION NAME t1`: accepted? And `BEGIN TRANSACTION READ ONLY`. snowmock: the first three, not the last.
- [ ] `ROLLBACK` and `COMMIT` without a transaction: the result. snowmock: `Statement executed successfully.`
- [ ] `BEGIN; COPY INTO t FROM @s; ROLLBACK; COPY INTO t FROM @s;`: is the file loaded by the second `COPY`? snowmock: yes.
- [ ] A session that is closed with an open transaction: are its rows gone? snowmock: yes.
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
