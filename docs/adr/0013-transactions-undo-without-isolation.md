# ADR 0013: Transactions undo their changes, and are not isolated yet

Status: accepted (2026-12-25)

## Context

`BEGIN` was rejected, and `COMMIT` and `ROLLBACK` succeeded without doing anything. Tools that wrap their work in a transaction (SQLAlchemy, dbt, drivers with autocommit off) stopped at the `BEGIN`, or went on and got no rollback when they asked for one.

Snowflake's transactions are read committed: a statement sees what was committed when it started, and other sessions don't see a transaction's changes until it commits. The design document plans this for M4: a transaction reads one set of table versions and publishes its new ones together at `COMMIT`. That needs every read and write of a session to go through a private set of versions, which is a larger change than the rest of M4 put together.

A table version is a list of partitions, and a change swaps the list. That is enough to undo a change without building the private versions first.

## Decision

- `BEGIN` opens a transaction. Its statements change the tables at once, as outside a transaction.
- The session remembers, for each table the transaction changed, the partitions each change added and removed, and the files it recorded as loaded.
- `ROLLBACK` takes the partitions the transaction added out of the table's current list and puts back the ones it removed. What other sessions did to the table meanwhile stays.
- `COMMIT` forgets what was remembered.
- The changes are recorded in one place: the metadata store that a session's statements write through (`txn::Recording`). A statement doesn't have to know that it runs in a transaction.

## Consequences

- `BEGIN`, `COMMIT` and `ROLLBACK` work for one session, which is how a test or a script uses them.
- Other sessions see a transaction's changes before it commits, and a statement in a transaction sees what others commit meanwhile. Snowflake shows neither. A test of two sessions that relies on isolation will see the difference; it is in [the transactions note](../internals/transactions.md) and in `docs/compatibility.md`.
- There are no locks on rows: two transactions can change the same rows, and neither waits as on Snowflake. When another session has rewritten partitions that a transaction wrote, its rows can't be told apart any more, and the `ROLLBACK` fails for that table instead of undoing half.
- When the private versions of M4 are built, `Recording` is where they go: the same place sees every change.
