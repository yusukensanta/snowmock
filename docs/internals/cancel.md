# Cancelling a statement

## How Snowflake does it

A client can give up a statement that runs: through its driver, which asks the server to
abort it, or with
[`SYSTEM$CANCEL_QUERY`](https://docs.snowflake.com/en/sql-reference/functions/system_cancel_query)
and
[`SYSTEM$CANCEL_ALL_QUERIES`](https://docs.snowflake.com/en/sql-reference/functions/system_cancel_all_queries),
for one statement and for those of a session.
The statement then fails with `000604` (`57014`), `SQL execution canceled`, and changes
nothing. A transaction that was open stays open, with what it held before (recorded
2026-12-28). A connection that is lost cancels nothing, unless
[`ABORT_DETACHED_QUERY`](https://docs.snowflake.com/en/sql-reference/parameters#abort-detached-query)
is set.

## How snowmock does it

A driver sends `POST /queries/v1/abort-request` with the `requestId` of its statement while
it has no query id, and `POST /queries/{queryId}/abort-request` once it has one. The first
reaches the statements of the caller's session, the second those of the caller's user.

`SYSTEM$CANCEL_QUERY` answers `query [<id>] terminated.`, or
`Identified SQL statement is not currently executing.`, or `invalid UUID`.
`SYSTEM$CANCEL_ALL_QUERIES` cancels the requests of the session, also those that wait, and
answers how many: `2 cancelled.`; for a session that isn't there, `invalid session id`. The
statement that asks is not among them (all recorded 2026-12-28, but a count above 0). Both
reach the statements of every user, as snowmock checks no privileges; the abort requests of
a driver reach only those of the caller.

A statement that runs longer than
[`STATEMENT_TIMEOUT_IN_SECONDS`](https://docs.snowflake.com/en/sql-reference/parameters#statement-timeout-in-seconds)
fails with `000630` (`57014`), `Statement reached its statement or warehouse timeout of 3
second(s) and was canceled.` (recorded). The value is the session's, or the request's, or
the current warehouse's if that is shorter; `0` is the longest, 7 days. The server looks
every 100 ms. The Python connector 5.x sends `execute(timeout=…)` as the value of its
request; 4.x waits itself and sends an abort request, so it gets `000604`.

The service knows each request from before it waits for anything until it is answered
(`service/src/running.rs`), with a token (`core/src/cancel.rs`) that the thread which runs
it can ask. A statement is cancelled or it commits, never both:

- Before its first change, a statement can be cancelled. The metadata store that all
  statements write through asks the token first, as does a statement that removes or writes
  files of a stage.
- From its first change on it can't, and ends as if nobody had asked: a statement that
  changes several tables is not left half done by a cancel.

It stops where it next looks: before it begins, while it waits for its session, its turn or
for a table that another statement changes, and while the engine evaluates it. The engine drops its plan
where the plan next yields; a step above each join and each unnesting makes sure that it
does. In a block of Snowflake Scripting, what ran before the cancel stays, and the block
fails with `000604`.

### `SYSTEM$WAIT`

A statement that waits is the plainest one to cancel or time out. `SYSTEM$WAIT(<amount> [, <unit>])` answers `waited <amount> <unit in lower case>` (#1360, tried 2026-12-30): the unit is `SECONDS` unless given, one of `DAYS`, `HOURS`, `MINUTES`, `SECONDS`, `MILLISECONDS`, `MICROSECONDS` and `NANOSECONDS` in upper case (another is `002107`, whose message Snowflake sends with its places unfilled). The arguments are constants as written: a column, and also `1 + 1`, is `001015`. `'1'` and `0.0` are taken as whole numbers; `2.5` and a text that is no number are `001015`; a NULL is `000005` (`XX000`); a negative amount is said back and waits for nothing. snowmock runs it as an async function (`exec`, `system_wait.rs`), so a cancel drops the wait where it sleeps (not the one of a `CREATE` that committed an open transaction first, which nothing stops any more). `CALL SYSTEM$WAIT(…)` answers the same, in a column `SYSTEM$WAIT`. The time is that of the machine, not of a virtual clock.

## Differences

- **`SYSTEM$WAIT` in a column that nothing reads** is not run: `SELECT 1 FROM (SELECT SYSTEM$WAIT(20))` answers at once, as the engine drops the column, where Snowflake waits (recorded 2026-12-30).
- **`SYSTEM$WAIT`** evaluated for several batches of rows waits once for each. The text of `001015` is that of the argument as written, where Snowflake names a column or a text its own way.
- **`SYSTEM$WAIT` outside a `SELECT` list and `WHERE`**: in `VALUES`, `ORDER BY`, `GROUP BY`, a window and a `MERGE` clause it is `SNOWMOCK-0001`.
- A statement that is being planned runs on until it is planned.
- Reading the files of a `COPY INTO <table>` is not interrupted; the load is then not
  committed.
- A `COPY INTO <location>` that has begun to write its files writes all of them. On Snowflake
  the cancel stops it, and the files written by then stay (recorded).
- The time of `STATEMENT_TIMEOUT_IN_SECONDS` begins when the statement gets its session,
  so the wait for an earlier statement of it doesn't count, and neither does a large
  statement's wait for its turn before that. A turn that is waited for later counts: in a
  block or `EXECUTE IMMEDIATE`, and after a procedure in a `FROM`.
- A user's own value (`ALTER USER … SET STATEMENT_TIMEOUT_IN_SECONDS`) is kept and not
  applied, like other user parameters.
  A statement is stopped within about a tenth of a second after its time.
- One that has already changed something runs to its end, however long it takes.
- In a block, the timeout is that of the whole request; `ALTER SESSION` inside it doesn't
  set one for the statements that follow, as it does on Snowflake.
- The value of a warehouse counts, as Snowflake documents; not recorded.
- `SYSTEM$CANCEL_ALL_QUERIES` in a block of the session it names doesn't cancel the block;
  Snowflake cancels it too (recorded).
- Both functions take only literals, in a `SELECT` without `FROM` or in `SET`.
- A statement that has already changed something is counted and answered as cancelled, and
  runs to its end; a block, a procedure or a script file then stops at its next statement.
- A statement waits for the one before it on its session, where Snowflake runs them at
  once. A `SELECT` of `SYSTEM$CANCEL_QUERY` or `SYSTEM$CANCEL_ALL_QUERIES` cancels what it
  names of its own session before it waits, and then answers; in another statement, such
  as `SET` or a block, they can't cancel what runs on their own session.
- A statement that fails after such a function has run doesn't undo the cancel (not
  recorded).
- A function whose body is a block can't call either function (`SNOWMOCK-0001`).
- A lost connection never cancels, also with `ABORT_DETACHED_QUERY = TRUE`
  ([#1200](https://github.com/yusukensanta/snowmock/issues/1200)).
- Not recorded on Snowflake: what the abort requests answer (snowmock answers success, or
  `000605` with `Identified SQL statement is not currently executing.` when nothing runs), a
  cancel inside a block, and a cancel with `AUTOCOMMIT` off: snowmock leaves the transaction
  that the statement began open, as for a statement that fails.
- DDL and `TRUNCATE TABLE` in an open transaction commit it before they run, so from then on
  they can't be cancelled.
- A cancelled statement can have used up values of a sequence.
- The body of a function written in Snowflake Scripting is not interrupted.

## Try it

With the Node.js driver, `statement.cancel()` on a running statement ends it with `000604`
(`clients/node/test/cancel.test.mjs`).
