# `LAST_QUERY_ID` and `RESULT_SCAN` (fidelity L2)

## How Snowflake does it

Everything here was recorded on 2026-12-26, unless a point says otherwise. Documentation: [`LAST_QUERY_ID`](https://docs.snowflake.com/en/sql-reference/functions/last_query_id), [`RESULT_SCAN`](https://docs.snowflake.com/en/sql-reference/functions/result_scan).

- **A result outlives its statement.** Snowflake writes it to its storage under the query's id, where the client fetches it, and keeps it for 24 hours (documented). `TABLE(RESULT_SCAN(id))` reads it as a table. So it stays as it was when the table that it came from changes.
- **Every statement has one**: `SHOW` and `DESCRIBE`, whose lists can be filtered this way, a `CREATE TABLE` (a column `"status"`), an `INSERT` (`"number of rows inserted"`). A query that failed is `000711`, an id that doesn't exist `000709`.
- **Columns** keep their names, types and order, and can all be NULL. A name that an earlier column has gets a number: `A`, `A`, `A` are `A`, `A_1`, `A_2`. A `VARIANT` is read back from its JSON, so a `DATE` inside one is a string afterwards.
- **`LAST_QUERY_ID(n)`** counts the session's statements, those that failed too: `-1`, the default, is the last one, `1` the first. There is NULL where there is none, and for 0 and NULL.
- **The argument of `RESULT_SCAN`** is a constant: a string, a bind, a `$variable`, a call of `LAST_QUERY_ID`, or a number, which counts like that function's. Without one it is the last statement. A second one is ignored. Anything else, such as a cast or `GETVARIABLE`, is `001015`, whose message has its place in the statement for a function's number; a NULL is `001045`. An id in capitals or without its hyphens isn't found.
- **As a table** it is called `RESULT_SCAN` if it has no alias, so two without one are a duplicate alias (`002027`). Column names in the alias don't work: more than one is `001087`, and one is ignored.
- **In a column's `DEFAULT`** `LAST_QUERY_ID` is that of the session that writes the row, as in the statement that writes it (recorded 2026-12-27, `default_last_query_id.txt`). `ALTER TABLE … ADD COLUMN` refuses it (`002263`).
- **In a view** both are worked out when the view is read, in the reader's session.

## How snowmock does it

- `snowmock-service` (`results.rs`) notes the id of each statement in its session, and keeps a copy of its result in memory, with the user and the time. When all are over 256 MiB, the oldest go.
- Once a query's binds and variables are filled in, `snowmock-sql` (`results.rs`) replaces a call of `LAST_QUERY_ID` by the id and a `TABLE(RESULT_SCAN(…))` by the name of a table. The service makes that table from the copy, as it does for a view of the [information schema](information-schema.md), and it lives until the statement ends.

## A driver's way to a result

The connectors can fetch a result by its id without running a statement. What they ask was read in the Python connector 4.8.1, and seen on the wire with 5.4.0, whose HTTP client is compiled. **Snowflake's own answers to these requests are not recorded**; snowmock answers what the connectors read.

- `GET /queries/{id}/result` has the columns, the rows and the id of the statement, with the session's settings as they are now, such as its `TIMEZONE`. Both connectors use it for `cursor.query_result(id)`, and 5.x also for `get_results_from_sfqid(id)`. A statement that failed gives its own error while its session is open, and `000711` afterwards; an unknown id is `000709`. `LAST_QUERY_ID` stays as it was.
- `GET /monitoring/queries/{id}` gives the status; 5.x writes two slashes before the id. It serves `get_query_status`, and 4.x asks it before it reads a result with `RESULT_SCAN` for `get_results_from_sfqid`.

`execute_async` sends the statement with `asyncExec` and needs nothing else.

## Asynchronous statements

A driver sends a statement with `asyncExec`, takes its id, asks `GET /monitoring/queries/{id}` until it has ended, and reads the result with `RESULT_SCAN`. `collect_nowait`, `block=False`, `to_pandas_batches` and `to_local_iterator` of Snowpark do that. snowmock does the same (#1201): a request with `asyncExec` is answered with the code `333334`, the query id and a `getResultUrl`, and the statement runs on. The status is `RUNNING` while it runs or waits for its session, then `SUCCESS` or `FAILED_WITH_ERROR`, for the statements of the same user; an unknown id has none. A statement that never ran, cancelled while it waited or refused because too many waited, is `FAILED_WITH_ERROR` too. The code is what the drivers read as detached, and what Snowflake sends (recorded 2026-12-30, `scripts/record/driver.py --part slow`). A `PUT`, a `GET` and a request that only describes are answered when they have ended, as is every request once the server is stopping.

The statements of one session run one after the other, so one that follows an asynchronous one on the same session waits for it, except a `SELECT` of `SYSTEM$CANCEL_QUERY` or `SYSTEM$CANCEL_ALL_QUERIES` ([cancel](cancel.md)). A logout doesn't wait for it: the session is closed when the statement has ended.

## A statement that takes long

Snowflake holds a request for about 45 seconds. If the statement still runs then, it answers with the code `333334`, the query id and a `getResultUrl`; the driver asks that URL, which answers the same way until the statement has ended, and then with its result ([SQL API](https://docs.snowflake.com/en/developer-guide/sql-api/submitting-requests), and the Go driver's `restful.go`; recorded 2026-12-30 with `scripts/record/driver.py --part slow`: the message `Asynchronous execution in progress. Use provided query id to perform query monitoring and management.`, `queryAbortsAfterSecs` 300, `progressDesc` null). Up to v0.21.0 snowmock sent `333333` here.

snowmock does the same (`server/src/held.rs`): the statement runs on, and the answer that the request would have had is what `GET /queries/{id}/result` gives when it has ended, for the user who sent it. Without this a driver gets no answer and sends the request again, the Python connector 5 after a minute, and the statement ran once more each time (#1257). `--answer-within` (`SNOWMOCK_ANSWER_WITHIN`) sets the seconds. Aborting and timing out work while the driver asks. Every request is held until its statement has ended once the server is stopping. The answers of the last 100 such statements are kept, up to 256 MiB, and apart from them as many of those that a request has had and that may be asked for again (a failed one); an older one is read as any result by its id.

## Several statements in one request

With `MULTI_STATEMENT_COUNT` other than 1, from the request (`num_statements` of the Python connector) or the session, a request can hold several statements; `0` takes any number. Recorded 2026-12-30 (`scripts/record/driver.py --part arrow`): the answer is JSON with `statementTypeId` 40960, one row `Multiple statements executed successfully.`, and `resultIds` and `resultTypes`, after which the driver reads each result at `GET /queries/{id}/result`.

snowmock cuts the text where a statement ends (`snowmock-sql`, `script::statements`: not in a string, a comment or the body of a block) and runs the parts in the request's one turn, one after the other, each as a statement of its own: with a query id, a result for `RESULT_SCAN` and, outside an explicit transaction, committed on its own (#1366). The request's timeout is for all of them together.

## The pipe operator

`->>` [chains statements](https://docs.snowflake.com/en/sql-reference/operators-flow) in one request: `$1` where a table's name stands is the result of the statement before, `$2` of the one before that. Recorded 2026-12-30 (#1404): each is a statement of its own in the query history, what ran before a failure stays, wrong syntax anywhere runs nothing, and a statement that fails gives its own code with `Uncaught exception of type 'STATEMENT_ERROR' on line L at position P : …`, where the statement begins. A `$n` further back than the chain goes is `000709`.

snowmock cuts the text at `->>` (`snowmock-sql`, `script::pipe`), puts `TABLE(RESULT_SCAN('<id>'))` where a `$n` stands for a table, and runs one statement after the other; the last has the request's query id. So the limits of `RESULT_SCAN` below hold for each result that is read, and the query history shows that call where `$n` was written.

## A request that is sent again

A driver that got no answer sends its request again, with the same `requestId` and `retryCount` (the SQL API: `retry=true`); Snowflake doesn't run a statement that has run already ([SQL API](https://docs.snowflake.com/en/developer-guide/sql-api/submitting-requests)). Recorded 2026-12-30 with the Python connector 4.8.1 (`driver.py --part slow`): an `INSERT` sent three times with one `requestId`, once, then with the retry mark, then without it, leaves one row and each answer is the first one; one sent again with the mark while the first runs is held until that has ended and gets its answer.

snowmock remembers the `requestId`s of the latest 10,000 requests, counted over all sessions together, each with the session that sent it and until that session is closed (one of at most 128 characters; drivers send a UUID). A request whose `requestId` it remembers runs nothing if it has the mark of a retry, or has the same statement text and binds as the latest one that ran under that id and that one hasn't failed (#1359): it is told that the first one still runs, or gets its answer or error. Where only the result is left, it is the one `GET /queries/{id}/result` has; where that wasn't kept either (over 64 MiB, or old), the request fails with `SNOWMOCK-0005`. A request that only described, moved files (`PUT`, `GET`), or never ran (`SNOWMOCK-0003`) runs as usual. Up to v0.21.0 one without the mark always ran.

## Differences

- **The pipe operator** is not taken in a block, in the text of `EXECUTE IMMEDIATE`, with bind variables, only described, or with a `PUT` or a `GET` (the first two are `001003`), and a `//` or `/*` in the path of a stage hides a `->>` behind it. `$0`, and `$1` in a statement without `->>`, are `001003`, where Snowflake says `001013`. Two `$n` in one `FROM` without aliases are a duplicate alias of `RESULT_SCAN`, not `RESULT_SCAN_PIPE`.
- **The result of a statement that was answered as in progress**, fetched by its id while its answer is kept, is that answer: with the session's settings as they were then, and for a `PUT` or a `GET` the transfer again. A driver that fetches it by id while it still runs is told that it does.
- **A request without the retry mark** that has another statement or other binds than the latest one that ran under its `requestId`, or follows one that failed, runs (unless the one it follows had the mark: then the two are taken to have arrived in the wrong order). None of the two is recorded, and neither is a resend without the mark while the first still runs, which waits for it here.
- **A request that is sent again** after 10,000 later requests, or after its session was closed, runs again.
- **A statement sent asynchronously** waits for the earlier statements of its session, where Snowflake runs them at once; it is `RUNNING` while it waits, and there is no `QUEUED`. One whose statement can't be compiled fails when its status or result is read (what Snowflake does with a syntax error there is not recorded). The status of a statement of a session that was closed is known only while its result is kept, and its error is then `000711`, not the statement's own.
- **`RESULT_SCAN` of a statement that another session still runs** is `000709`; a driver asks for the status first.
- **Results over 64 MiB**, and older ones when all are over 256 MiB, can't be read (`SNOWMOCK-0001`; `RESULT_SCAN` of another session's is `000709`). They are lost when the server stops.
- **The result of a `PUT` or a `GET`** can't be read: the driver makes it, and doesn't send it.
- **Fetching a result by its id** waits while a statement of the same session runs, unless it is that statement's own and the request was answered before it ended.
- **Multi-statement requests**: the following aren't recorded on Snowflake and are snowmock's choice. A statement that fails ends the request with its own error; those before it stay and those after it don't run. A count other than the request's is `000008` with the message `Actual statement count <n> did not match the desired statement count <m>.`; a lone statement is held to the count of its request, not to one set for the session. Bind variables, `PUT` and `GET` are `SNOWMOCK-0001` in such a request.
  - [ ] To record with `num_statements`: `SELECT 1` with 2; `SELECT 1; SELECT 2` with 3; `ALTER SESSION SET MULTI_STATEMENT_COUNT = 2` and then `SELECT 1`; `INSERT INTO m VALUES (1); SELECT * FROM missing; INSERT INTO m VALUES (2)` with 0, then `SELECT * FROM m`; `INSERT INTO m VALUES (?); SELECT ?` with 2 and two binds; `LAST_QUERY_ID()` after a request of two.
- **Another user's query** is `000709` here. What Snowflake answers wasn't recorded.
- **`$1`, `$2`, …** name columns by their place here as over any table, view, subquery or `VALUES` list, also in the body of a SQL function, among the body's own sources (#743, recorded 2026-12-30; up to v0.22.0 that was `000904`; a call of such a function with a column as an argument is `SNOWMOCK-0001`), not only over staged files (`staged.rs`, #702; recorded 2026-12-26 and 2026-12-27, over `RESULT_SCAN` and beside `*` too, `positional_columns.txt`): the n-th column of the one source that has one, `002028` where several do, `000904` where none does. A column list after an alias or a CTE's name hides them without a qualifier; a view's doesn't. Over a join with `USING` or `NATURAL` an unqualified one counts the columns that `*` shows: the keys of each join (in the order of the `USING` list, or of the left side for `NATURAL`), then the rest of the left side, then of the right (recorded 2026-12-30, `joined_positions.txt`). In an outer join a side that can be `NULL` keeps its keys among its columns, though `*` leaves them out: after `LEFT JOIN` the keys and the rest of the left side are followed by every column of the right one. It is `SNOWMOCK-0001` there wherever the column might not be the one its name reads: with brackets around joins, several items in the `FROM`, a `$n` in an `ON`, an outer `USING` or `NATURAL` join among several joins, an `ON` or `CROSS` join after a `USING` or `NATURAL` one (Snowflake: `002028`), another kind of join such as `ASOF`, two sources of one name, a source whose columns are renamed after its alias or can't be listed, a key whose name another column has too, an item of the `SELECT` that gives the column's name to something else, and from a subquery. So it is over any source whose columns snowmock can't list. A quoted `"$1"` is the column of that name, and the first column where none has it, also before an alias of the statement: `SELECT 5 AS "$1", "$1" + 1` over a column `x` of 100 gives 101, and `GROUP BY "$1"` groups by the column (recorded 2026-12-30, #743, `quoted_positions.txt`; up to v0.21.0 the alias or an outer column was read, or it failed with `000904`). In a query with no unquoted `$n`, a quoted one never fails for its place: where no one column can be told (several sources, a `USING` join, columns that snowmock can't list), the name is left as written. The column also wins in `HAVING`, which fails there with `000979` unless it is grouped, and in `QUALIFY`, which filters by the column as on Snowflake (#1343). Over a `PIVOT`, where Snowflake reads the place, snowmock fails with `000904`. So Snowflake's `002028` for a quoted `"$1"` over a source with a column of that name beside another source comes only next to an unquoted `$n`; snowmock returns the named column.
- **`QUALIFY` beside a window of the select list.** The engine looks for a window function in the `QUALIFY` alone and refuses `QUALIFY x = 1`, also where `"$1"` there was read as the column. Such a statement is planned a second time with the select list's window named in a condition that is always true (`name_window_in_qualify` in `snowmock-sql`, #1343).
- **`LAST_QUERY_ID`** can be NULL in a new session, so its column can be NULL. Snowflake says that it can't, and returns NULL.
- **`RESULT_SCAN(LAST_QUERY_ID(1 - 3))`** is `001015`, as `LAST_QUERY_ID(1 - 3)` alone is on Snowflake too. Inside `RESULT_SCAN` Snowflake fails with an internal error. `LAST_QUERY_ID(TRUE)` is `001015` instead of `001044`.
- **Describing** `RESULT_SCAN(?)` without the bind fails with `001045`. What Snowflake answers wasn't recorded.

## Try it

```sql
show tables;
select "name", "rows" from table(result_scan(last_query_id())) where "rows" > 0;
```
