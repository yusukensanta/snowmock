# Micro-partitions, INSERT, SELECT, UPDATE, DELETE and TRUNCATE (fidelity L2)

## How Snowflake does it

- **Storage.** Every table is stored as **micro-partitions**: immutable, compressed, columnar files, each holding roughly 50–500 MB of uncompressed data.
  - Partitions are never modified. `INSERT` and `COPY` add new ones; `UPDATE`, `DELETE` and `MERGE` write replacements.
  - A table *version* is the set of partitions that are current at a point in time. That is also what makes Time Travel and zero-copy cloning cheap: an old version is just an old list.
- **Statistics.** For every partition the cloud services layer keeps metadata in its own store (FoundationDB): row count, size and per-column statistics (min, max, NULL count, distinct count).
  - When planning a query, Snowflake compares the `WHERE` predicates with these ranges and skips partitions that cannot match. This is *pruning*, and it's why Snowflake needs no indexes.
  - Some queries (`COUNT(*)`, `MIN`, `MAX`) are answered from metadata alone.
- **Execution.** A virtual warehouse reads only the partitions that survived pruning and executes the plan.

References: [Micro-partitions & data clustering](https://docs.snowflake.com/en/user-guide/tables-clustering-micropartitions), [INSERT](https://docs.snowflake.com/en/sql-reference/sql/insert), [SELECT](https://docs.snowflake.com/en/sql-reference/sql/select), [UPDATE](https://docs.snowflake.com/en/sql-reference/sql/update), [DELETE](https://docs.snowflake.com/en/sql-reference/sql/delete), [TRUNCATE TABLE](https://docs.snowflake.com/en/sql-reference/sql/truncate-table).

## How snowmock does it

The work follows Snowflake's three layers. Each layer's crate does only its own part:

1. **`snowmock-storage` (storage).** `PartitionStore::write` splits rows into partitions of at most `rows_per_partition` rows (100 000 by default; snowmock counts rows instead of bytes, so tests can make many small partitions).
   - Each partition is written as one Parquet file `partitions/<uuid>.parquet` in an `object_store`: files under `--data-dir`, otherwise memory.
   - It returns each partition's statistics: min, max and NULL count per column, computed with Arrow's comparators and rendered as text. A `VARIANT`, `OBJECT` or `ARRAY` column has a NULL count and no min or max ([semi-structured](semi-structured.md)). A `TIMESTAMP_TZ` column is two in the file, the instant in UTC and the offset in minutes, and its min and max are those of the instant (#221). A snowmock up to v0.14.13 can't read a table with such a column that has rows: it fails with `SNOWMOCK-0001`.
   - **Timestamps** are nanoseconds in 64 bits, which reach from 1677 to 2262. A column with a value beyond them is written in bytes instead, 16 for a `TIMESTAMP_NTZ` and 17, the last one 0, for a `TIMESTAMP_LTZ` or the instant of a `TIMESTAMP_TZ` ([ADR 0016](../adr/0016-timestamps-of-every-year.md); `snowmock-exec`, `wide_files.rs`). That is decided for each column of each partition, so all others stay readable for an older version, and a partition that is written again without the value has the 64 bits again. The bounds in the catalog are the timestamps' text in both forms. A filter skips no partition by a bound or a constant outside the 64 bits.
   - **Column ids.** Each file column carries the catalog's column id as its Parquet field id, and the statistics record it too ([ADR 0009](../adr/0009-column-ids-in-partitions.md)). A partition keeps the columns it was written with; `ADD COLUMN` and `DROP COLUMN` only change the catalog.
2. **`snowmock-catalog` (cloud services).** `add_partitions` appends partitions to a table, and `partitions` returns the current version in insertion order.
   - `replace_partitions` swaps the whole list for another: the version that `DELETE`, `UPDATE` and `TRUNCATE` write. It can be told which list the new one was computed from, and then does nothing when the table's list is another by now.
   - In SQLite, partitions reference their table with `ON DELETE CASCADE ON UPDATE CASCADE`, so they disappear with a dropped or replaced table and follow a renamed one. The memory store does the same.
3. **`snowmock-sql`.**
   - **Identifier rules.** Snowflake upper-cases unquoted identifiers and DataFusion lower-cases them. Instead of translating at run time, `SqlQuery` normalises once: every identifier becomes canonical and quoted, function names are lower-cased (DataFusion's convention), and every projected expression gets an alias with the name Snowflake would give the column.
   - Example: `select a, count(*) from t` becomes `SELECT "A" AS "A", count(*) AS "COUNT(*)" FROM "DB"."S"."T"`.
   - A wildcard's qualifier and its `EXCLUDE` names follow the same rules. A qualifier that names an unaliased table also becomes the table's full name, because the engine matches a wildcard's qualifier exactly (a column's qualifier may be partial): `select t.* exclude a from t` becomes `SELECT "DB"."S"."T".* EXCLUDE "A" FROM "DB"."S"."T"` (#143).
   - `* RENAME` and `t.* RENAME` over a plain table are expanded by `SqlQuery::render_with_columns`, which the service gives each table's columns: `select * rename a as z from t` becomes `SELECT "A" AS "Z", "B" FROM …` (#145).
   - **Repeated names.** A Snowflake result may repeat a column name (`select 7, 7` gives two columns named `7`; recorded in #139), but the engine needs distinct names within a projection. So the second `7` is aliased `7` followed by U+001F and `2`, the third by U+001F and `3`, and so on. `snowmock_sql::column_name` drops that suffix when `exec` names the result columns. Repeats come back under Snowflake's names, also through a subquery's `*` and in `UNION ALL`, and `INSERT … SELECT` accepts them. A wildcard that repeats a name (`select *, a from t`, `select t.*, t.*`; recorded in #142) is expanded to the table's columns when the table is known (one table, or a qualified wildcard), and the repeats are aliased the same way. A wildcard over a subquery or CTE (`select *, a from (select 1 a)`, `with c as (…) select b, *, a from c`; recorded in #236) is expanded the same way when the SELECT list of that subquery or CTE names every column. A reference to a name that a subquery, a CTE or the SELECT list repeats (a column in WHERE, SELECT, ON, or an unqualified name in ORDER BY) fails with `002028` / `42601` `ambiguous column name 'A'`, as on Snowflake; `order by 1`, `select *` and `count(*)` over such a result are fine. A CTE's column list decides which names it repeats (`with c(b, a) as (select 1 a, 2 a) select a from c` works, `c(a, a)` is ambiguous); a column list on a derived table or a CTE reference does not (`select a from (select 1 a, 2 a) d(b, a)` is still ambiguous). Two more places fail with `002028` (recorded in #236): a `GROUP BY` that names an alias the SELECT list repeats, unless the FROM gives a column of that name (`select 1 a, 2 a from (select 5 a) group by a` is fine, `group by 1` too), and a subquery that names a repeated name of the outer query's FROM when no FROM between them gives it (`select (select a) from (select 1 a, 2 a)`, also through a nested subquery, an expression or `where x.a in (select 1)`; `select (select a from (select 9 a)) from (select 1 a, 2 a)` and a subquery's own alias, `select (select 5 a order by a) from (select 1 a, 2 a)`, are fine). A `GROUP BY` that names something on a SELECT without a FROM goes to the engine, not the constant path; `group by 1` stays engine-free. The GROUP BY and subquery cases, including `group by a + 1` and `group by a, 1`, were recorded on 2026-12-19 (#236).
   - **Computed names.** An unaliased item that is not a column reference is named after its text in the statement, upper-cased (recorded in #149): `a+1` stays `A+1`, `abs( a )` stays `ABS( A )`, and string literals and quoted identifiers inside are upper-cased too (`'x'||"b"` is `'X'||"B"`). Comments, spaces and line breaks inside the item are kept; those around it are dropped. A name stops at 255 characters. A column in parentheses, `(a)`, is still named `A`. The parser's spans leave out parts of some expressions (a unary minus, parentheses, a cast's type), so `source.rs` finds each item by parsing the projection again from the statement's tokens. A bind keeps its placeholder in the name (`a+?` is `A+?`), because binds are substituted into the parsed query, not into the text.
   - **Printing.** The rewritten query goes to the engine as text, always through `sql_text` (`print.rs`), which escapes every quoted name and constant first. A name in single quotes (an alias, the key of an object) is escaped like a constant, because it is read like one. sqlparser's `to_string` alone doesn't: it takes a quote after a backslash, or next to another quote, for one that is escaped already. A value then ends early and the rest of it is read as SQL. Column defaults, the argument of `GETVARIABLE` and other text that is parsed again are written the same way.
   - **Routing.** Engine-free `SELECT`s (constants, context functions, binds) keep their own path. Anything else is a `Compiled::Query`.
4. **`snowmock-service`** (`data_exec.rs`) resolves every table name through the session context, as DDL does, and loads the table's columns and current partitions from the catalog.
   - A name that is a view is replaced by the view's query first, and `CREATE TABLE … AS SELECT` runs a query through the same path: see [views and CTAS](views-and-ctas.md).
   - It renders the SQL with fully qualified names and calls the engine.
   - For `INSERT` it maps the target columns, adds `DEFAULT` expressions for omitted columns, and appends the engine's new partitions to the table.
   - For `INSERT OVERWRITE INTO` the new partitions become the table's only ones: the catalog swaps the list, as for `TRUNCATE`, instead of appending to it. The source reads the version before, so it can read the table itself (`insert overwrite into t select … from t`), and a statement whose rows can't be written (a value that doesn't fit, a NULL in a NOT NULL column) leaves the old rows. Array binds give one statement with all their rows, as for `INSERT`. The table's load history is emptied, as by `TRUNCATE`. The result counts the inserted rows only ([INSERT](https://docs.snowflake.com/en/sql-reference/sql/insert) describes `OVERWRITE` as truncating the table before the insert).
   - For `DELETE` and `UPDATE` see [below](#update-delete-and-truncate).
5. **`snowmock-exec` (compute)** registers each table with DataFusion under its three-part name and runs the SQL with identifier normalisation off.
   - Each table is a `SnowTable` provider. When a query scans it, the provider first prunes partitions with their statistics, then reads only the rest. See [pruning](pruning.md).
   - **Older partitions.** The provider matches the table's columns to a file's by column id (by name in files written before ids existed). A column the file doesn't have was added later, and its rows read the column's DEFAULT, or NULL. A column that was dropped and added again therefore reads NULL in old rows, as recorded on Snowflake (#153).
   - **Type mapping.** `NUMBER(p,s)` becomes `Decimal128(p,s)`, so values stay exact. `VARCHAR` → `Utf8`, `DATE` → `Date32`, `TIMESTAMP_NTZ` → nanosecond timestamps.
   - **INSERT casting** (`assign.rs`). Each source column is cast to its target type with Arrow's strict casts. Failures have Snowflake's errors, which name the table and the column: `100038` for text that is no number, `100039` and `100046` for a number out of range, `100037` for booleans, `100040` for dates, `100078` for too-long strings, `100072` for NULL in a NOT NULL column. `002023` is a type that the column doesn't take, and `002020` a wrong column count. The values of a `VALUES` list go to the engine as text, since each is converted on its own; when that fails, the list runs again with its own types, which decide about the error.
   - **Result types.** A result column that is a plain table column keeps its declared type (`VARCHAR(20)`, `NUMBER(10,2)`). Computed columns get the type of their Arrow result.
   - **Runtime.** The engine owns a small Tokio runtime and its API is synchronous. The server runs statements on a blocking thread.

## UPDATE, DELETE and TRUNCATE

Partitions are never edited, so these statements are copy-on-write: each writes the table's next version, and the catalog swaps the table's list of partitions for the new one. The old files stay in the store.

- **`UPDATE` and `DELETE`** run through the same code as `MERGE` ([merge](merge.md)). The engine reads the table with a number for each row (`SnowTable` counts them, also over partitions that it prunes), finds the rows that the `WHERE` matches with a query of its own, and writes all rows again with the changes.
- **`TRUNCATE`** replaces the list with an empty one, without the engine. It also empties the table's load history, so that a `COPY` loads the same staged files again ([stages](stages.md)); a `DELETE` doesn't.
- `UPDATE` returns `number of rows updated` and `number of multi-joined rows updated`; the second is 0 without `FROM`. The server reports the statement type ids recorded for the three ([catalog](catalog.md)); with them the Python connector's `rowcount` is the number of changed rows.

## The log of added rows

An append-only stream gives each row as it was added, also when the row was changed or removed since. The partitions that a table has now can't tell that, so a table with such a stream has a log ([ADR 0020](../adr/0020-append-only-streams-from-a-log.md)). A query reads it, and `INSERT … SELECT` and `CREATE TABLE … AS` consume it; the other statements that would, and an `INSERT` in a transaction, are still refused (#1562).

- **What is logged**: the partitions with new rows only. Each write names them to the catalog (`Added`), which enters them in the commit that changes the table's list. `INSERT`, `INSERT OVERWRITE`, `INSERT ALL` and `COPY` name what they wrote, `UPDATE`, `DELETE` and `TRUNCATE` nothing. A `MERGE` writes the rows it inserts into partitions of their own, behind the others, and names those.
- **Where**: `stream_sources` has the tables, `stream_rows` the entries and `stream_offsets` the streams (`sqlite/streams.rs`; the memory store has the same). An entry refers to the table's own file. It goes when no stream needs it, and the files stay, as all do.
- **Moving an offset**: `consume_stream` moves it only when it is still where the read began, so no two take the same rows. For an open transaction the store remembers in memory (`stream_moves`, a temporary table of the connection) where it was and which entries were read, until `settle_streams` ends the transaction and puts back what is to go back. Those entries stay in the log meanwhile, and when another server takes them away they are written again. Until then the stream gives them as before, also to the other sessions of this server. With two servers on a directory, what one has open is not known to the other: when both have moved an offset and the first rolls back, the offset stays and the `ROLLBACK` can say so, but the rows it had read are then given to nobody, also when the second rolls back too. No transaction does this yet (#1562).
- **Which streams**: those with `APPEND_ONLY = TRUE` on a table that isn't temporary, without `AT`, `BEFORE` and `SHOW_INITIAL_ROWS = TRUE`. `APPEND_ONLY = $<variable>`, at which Snowflake fails, doesn't count as `TRUE`. Their offset is the end of the log when they are made.
- **An older version** writes without the log. Two triggers in the database, which run in that version too, raise a counter of the table. Every change by this version puts it back, so a stream whose table has another count is known to miss rows.
- **A transaction's entries** are marked, and no stream has them until `settle_added` ends it. A server that starts settles those that a stopped one left open, since their rows are in the tables. It leaves those of a server that runs on the same directory alone, which it knows by a locked file `metadata.sqlite3.open-<number>` (`sqlite/server.rs`). A server makes that file with its first entry and can leave it when it ends. The lock goes with the process, so the file holds nothing then, and the next start deletes it. An older version doesn't look at it. Where the file can't be made or locked, the statement works and the server's log has a warning. The entries for a table without a stream are held in memory. They are written only when a stream is made on it before the transaction ends, or when another table is made at the same microsecond, because a held entry knows its table by that time. So most transactions write nothing here.
- **`ADD COLUMN`** takes an id that the log doesn't have either: else a dropped column's values would show through the new one.

- **Reading** (`streams.rs` in the service, recorded 2026-12-31): a stream is the partitions behind its offset, read as a table is, with the columns that the table has now. Behind them stand `METADATA$ACTION` (`INSERT`), `METADATA$ISUPDATE` (false) and `METADATA$ROW_ID`, which the scan makes (`stream_columns.rs`): the SHA-1 of the partition's path and the row's place in it, so a row has one id in every stream and at every read. `WHERE` prunes the partitions as those of a table.
- **What reads one**: a `SELECT`, also through a view, a SQL function, a cursor or a variable's value, and its `EXPLAIN`. None of them moves the offset. Nor does the `EXPLAIN` of a statement that would.
- **What consumes one** (`consuming.rs`, recorded 2026-12-31): `INSERT … SELECT` and `INSERT OVERWRITE` outside a transaction, and `CREATE TABLE … AS`, which commits one first. The stream's name in the statement decides, not the rows: also with `LIMIT 0`, in a subquery that nothing asks for, in a named query that isn't used, through a view or a SQL function. The offset moves to the end of the log as it was when the statement began to read, in the commit that writes the rows. A `CREATE TABLE … AS` that commits an open transaction reads the stream as it was in that: up to where the transaction began, without its rows, which the stream gives afterwards. `SYSTEM$STREAM_HAS_DATA` in it answers for the same. A statement that fails moves nothing, nor does a `CREATE TABLE IF NOT EXISTS … AS` that finds its table. A temporary table is in memory; there the offset is committed first. Any other statement that writes and reads a stream is `SNOWMOCK-0001`, because the rows would come twice.
- **Two that consume one stream** take turns (`stream_turns.rs`), and the second starts where the first ended. A statement finds its streams while it is planned, when it can have others or its table already. So it takes one that is free at once, and never waits for one while it holds anything: it gives up all it has, waits for its streams in one order and starts over, before anything is written. The other server on a directory doesn't take part in this. That it was first is found when the offset is moved, and then the statement starts over too.
- **`CREATE VIEW`** over a stream that can be read is checked as one over a table (recorded 2026-12-31): a column that the stream doesn't have is `000904`, a name that two columns have `002025`, an expression without a name `002022`, a list of names of another length `002026`, a `SAMPLE` of the stream `095212`, and a stream whose table is gone `091901`. A view that only asks about such a stream with `SYSTEM$STREAM_HAS_DATA` is made. A view over a stream that only snowmock can't read is made.
- **`SYSTEM$STREAM_HAS_DATA('<stream>')`** (`stream_checks.rs`, recorded 2026-12-31) is whether a `SELECT` would give a row. It is a constant that is settled when the statement is compiled, also where nothing asks for its value, so a name that no stream has always fails (`001046`). It consumes nothing, and a statement that writes can call it. In a view the name is looked up in the view's schema, whoever reads it; in a SQL function and in a column's `DEFAULT`, which asks when it is used, in the session's.
- **Errors**: `091901` when the table was dropped or replaced, with the name it had when the stream was made (`002037` around it through a view); `002025` when the table has a column with the name of one of the three; `095212` for a `SAMPLE` of a stream. A `SAMPLE` of a subquery, a view or a named query that reads one is `SNOWMOCK-0001`, and so is one of any named query when another one in the statement reads a stream; Snowflake fails with an internal error (`000603`).

Transactions: see [there](transactions.md#how-snowmock-does-it), step 7.

**Differences** from Snowflake, beyond what [the ADR](../adr/0020-append-only-streams-from-a-log.md) refuses:

- An `INSERT … VALUES` with a subquery that reads a stream runs and consumes it, as snowmock takes subqueries there. On Snowflake it fails with `002014`.
- While a temporary table hides the stream's table, the stream gives the rows of the permanent one. On Snowflake reading fails with `000707`.
- A row that was added before the table got a `NOT NULL` column has NULL there. On Snowflake a query with an `ORDER BY` fails with `000603`.
- A column whose type was narrowed can't be read while the stream has an older value that doesn't fit (`100046`). Snowflake gives the value as it was, and `000603` with an `ORDER BY`.
- With `AUTOCOMMIT` off, each statement that reads tables or the catalog begins a transaction here, also a `SHOW`, a `DESCRIBE` and a `LIST` ([transactions](transactions.md#how-snowmock-does-it), step 2), and so fixes where every stream ends until the `COMMIT`. Whether those three do on Snowflake isn't recorded.
- `091901` and `095212` have the place of the stream only in a query, an `INSERT` and a `CREATE TABLE … AS`, and not in an `EXPLAIN`, a `SET` or a view.
- `METADATA$ISUPDATE` and `SYSTEM$STREAM_HAS_DATA` are reported as nullable, as every `BOOLEAN` column is here.
- `SYSTEM$STREAM_HAS_DATA` of a stream that can't be read here is `SNOWMOCK-0001`. Its argument can be any constant text, but not one that a SQL function gives (`001015`; Snowflake's answer isn't recorded). Snowflake refuses a cast of a constant (`001015`), which is taken here. For a column, that error has its name in quotes, and not with its table.

## Statements that change one table at once

`UPDATE`, `DELETE`, `MERGE` and an `INSERT OVERWRITE` whose source reads a table wait for one another when they change the same table (`table_writes.rs`), as on Snowflake: five such statements at once all succeed there (recorded 2026-12-26). `INSERT` and `COPY` don't wait. A statement whose table got rows while it ran starts again and reads them; when that has happened 15 times, the next attempt replaces only what it has read, and the rows added meanwhile stay, as if it had run before them. An `INSERT OVERWRITE` of a table with a load history doesn't do that: it would forget the files of rows that stay.

## A server that stops while a statement runs

On Ctrl-C and SIGTERM the server takes no more requests and waits for the open statements, up to `--shutdown-wait` seconds (8, less than the 10 s after which `docker stop` kills a container). It counts them itself (`open.rs` in `snowmock-server`), since a statement runs on when its client has gone. Those that take longer are cut off, and the log has their number and the word that each starts with, not their text, which can hold credentials.

An `INSERT`, `INSERT OVERWRITE`, `UPDATE`, `DELETE`, `MERGE`, `COPY INTO <table>` or `CREATE TABLE … AS` that is cut off has changed nothing in its table. It writes its partition files first, each under a new name, and then lists them in the metadata store in one SQLite transaction, with the load history of a `COPY` (#1092). Until that is committed no table has them. 198 of these statements but `MERGE` and `COPY`, cut off at random moments, left each table as it was before the statement or as it is after it (2026-12-27, #342); 66 of them had written files already. The data directory could be read each time.

An `INSERT` into several tables and a `CLONE` of a database or schema change many objects, also in one SQLite transaction (`MetadataStore::atomically`, #1071): when the server ends before it is committed, no table has a row of the `INSERT`, and no part of the clone is there. When a change of the store fails, the same holds, and a session's open transaction is as it was before the statement. Without a data directory nothing outlives the server, and a failure part-way would leave what was changed before it. The store has one connection, so while such a transaction is written every other call of the store waits for it. It holds no file writes: the partitions are written before it, and a clone shares the source's files. A statement that reads several tables reads each at its own moment, so it can find one table before the commit and another after it. Temporary tables are in memory; a multi-table `INSERT` writes them after the transaction.

Statements that write in several steps can be half done, as after `kill -9` (#1070):

- `COPY INTO <table>` with `PURGE = TRUE` removes the files after the rows are committed, and `REMOVE` one file after the other. Files that are left are in the load history, so the same `COPY` doesn't purge them again.
- `COPY INTO <location>` stores one file after the other, and a `PUT` over an existing file its bytes before their size and digest.
- Each statement of a script or procedure is committed by itself. The same holds for an open transaction: it is lost when the server stops, and what it changed stays ([transactions](transactions.md)).

## A table that changes its name while a statement runs

A statement reads its table once and writes to that table, not to its name. Before it writes, it looks for the table by name and creation time, and until it has written no other session can create, drop, rename or write to a table:

- The table was renamed: the rows go to it under its new name.
- It was dropped or replaced, or its schema was: the statement succeeds with its usual counts and writes nothing. A new table of the name keeps its rows, and after a `COPY` it has no load history.

This holds for `INSERT`, `INSERT OVERWRITE`, `UPDATE`, `DELETE`, `MERGE`, `COPY` and `TRUNCATE`. The values of an `AUTOINCREMENT` column come from the same table, so a new table of the name starts with its own first value.

`CREATE TABLE … AS` writes its rows to the table that it creates and to no other: the catalog stores both after the query has run, and no other statement that writes gets in between. When another session has made a table of the name by then, a plain `CREATE` fails with `002002`, `IF NOT EXISTS` leaves that table alone, and `OR REPLACE` replaces it. A table that was renamed meanwhile keeps its rows.

## Differences

- What a statement writes to a table that was dropped or replaced meanwhile is lost. On Snowflake it is in the dropped table, and `UNDROP TABLE` shows it; here `UNDROP TABLE` brings the table back without it.
- A statement fails with `SNOWMOCK-0001` and writes nothing when its table was renamed meanwhile to the name of a temporary table of the session.
- An `INSERT OVERWRITE` that reads its table through a view can lose a row in a rare case: another session changes and renames the table and replaces the view by one that reads the new name, so that the statement starts again, and then a row is added while it runs the second time.
- **While it waits**, a large statement keeps what it compiled, beside the three whose turn it is ([statement limits](statement-limits.md)). Under a stream of inserts a statement computes 16 times, and takes identity values each time.
- **Who waits.** Snowflake's statement waits for the lock and then runs once. Here a `TRUNCATE`, a `ROLLBACK` or a replaced partition list of another kind can still make a statement start again, 16 times at most; then it fails with an internal error. The wait has no `LOCK_TIMEOUT`.
- Pruning uses min, max and NULL count only, and its numbers are in the server log rather than a query profile (see [pruning](pruning.md)). Metadata-only `COUNT(*)`/MIN/MAX and `GET_QUERY_OPERATOR_STATS` come next.
- Partition files of dropped or replaced tables, and of statements that failed or were cut off, stay in the store; there's no garbage collection or Time Travel retention yet. [A clone](catalog.md#create-table--clone) lists the files of its source, so a garbage collection has to look at every table's list.
- Each INSERT, UPDATE, DELETE, MERGE and TRUNCATE is its own version, written immediately, also inside a transaction, which only remembers how to undo it ([transactions](transactions.md)).
- `UPDATE` and `DELETE` write every row that stays into new partitions, also the rows they don't change. Snowflake replaces only the partitions that hold changed rows. The whole table is held in memory while it is written. Their other differences are in [merge](merge.md#differences).
- Outside a transaction `COMMIT` and `ROLLBACK` succeed and do nothing. Inside one, a `ROLLBACK` brings back what an `UPDATE`, a `DELETE` or an `INSERT OVERWRITE` changed, but not what a `TRUNCATE` removed.
- An expression in a `VALUES` list that fails or that isn't simple is `002014` on Snowflake (`values (1 / 0)`, `values (repeat('x', 300))`). snowmock computes it, and reports what fails in it, except for the calls it refuses too ([casts](casts.md)).
- Unsupported so far, reported as `SNOWMOCK-0001`:
  - `* RENAME …` over anything but a plain table, a join with `USING` or `NATURAL` whose columns are known, or a wildcard that also has an `ILIKE` or `REPLACE` (#145);
  - Time Travel (`AT`, `BEFORE`) and `CHANGES`. Snowflake reads an old version or the changes; for a table without history it fails with `000707` or `000709`, and without change tracking with `091930` (recorded 2026-12-24, #354). snowmock refuses all of them, whatever the table.
- `FOR UPDATE` fails with `000002` as on Snowflake (recorded, #354).
- The engine's planner reads only the fields of the parsed statement that it knows, so a clause in any other field would be dropped without an error. `ignored.rs` in `snowmock-sql` refuses each such clause, in a query at any depth, the source of an `INSERT` and the query of a `SET`. Its patterns name every field of the parser's `Query`, `Select`, `Join` and of the three table factors that the engine plans (a table, a subquery, a function), so a parser update that adds a field to one of them doesn't compile until someone decides about it. Other types aren't covered: the types of an alias's columns (`t AS x (a INT)`) are still dropped.
- Functions and operators are DataFusion's. Many match Snowflake's names and behaviour, but not all.
  - Unknown functions fail with `002139`. Context functions (`CURRENT_USER()`, …) are answered before the engine plans a statement ([sessions](sessions.md)).
  - Result types of arithmetic follow Snowflake's rules for number literals and `+ - * / %`; see [arithmetic](arithmetic.md).
- Repeated result names: a reference to a repeated name is `002028` as on Snowflake, but only where the SQL layer sees the repeat. A wildcard over a subquery or CTE is expanded only when that query's SELECT list names every column (no wildcard in it; a list after the name of a `WITH` query, and one after an alias, are read), and only when it is the one source of the FROM: `select *, a from (select * from t)` and `select *, a from (select 1 a) d, (select 2 b) e` still fail in the engine (`000013`). A reference through them is `002028` ([joins](joins.md#a-subquery-in-from-without-an-alias)). `HAVING` over a repeated alias isn't checked (leftovers in #249; recorded in #142, #236).

## Recorded on Snowflake

Run on 2026-12-25 against Snowflake 10.44 (AWS). The statements and their answers are in `crates/service/tests/recorded/` and are replayed by a test. [merge](merge.md#recorded-on-snowflake) has what concerns new values, conditions and joins; the rest:

- A clause of another database after or inside an `INSERT`, `UPDATE` or `DELETE` (`RETURNING`, `ON CONFLICT`, `ON DUPLICATE KEY`, `OR REPLACE`, `REPLACE`, `OVERRIDING`, `OUTPUT`, `PARTITION`) is a syntax error at its first word (2026-12-26). snowmock ran the `INSERT` without it up to v0.14.13.
- **Counts** are `NUMBER(19,0)` and not nullable.
- **`WHERE`** has to be a boolean: `where 1`, `where 'yes'` and `where id` are `002034` (`22000`), in a `SELECT` too. A condition that is NULL matches nothing.
- **A qualifier** is the table's alias or, without one, its name, also with schema and database. With an alias the name is `000904`.
- **Missing tables** are `002003` (`42S02`), called `Object` by `UPDATE`, `DELETE` and `MERGE` and `Table` by `INSERT` and `TRUNCATE`.
- **Views** as the target are `001759` (`42601`), and `002203` (`02000`) for a `TRUNCATE`, also with `IF EXISTS`.
- **`TRUNCATE`** answers `Statement executed successfully.`, also with `IF EXISTS` for a missing table; a missing schema is an error.
- **Conversions**: `UPDATE` rounds to the column's scale, half away from zero; a boolean column takes numbers and `'yes'`; `1.50` in a text column is `1.5`; a date column takes a timestamp's date.
- **`INSERT OVERWRITE INTO`** returns `number of rows inserted` and counts the new rows only. The source sees the old rows. A statement that fails keeps them. `INTO` is required, and `TABLE` is a syntax error, for `INSERT` too. So is `BY NAME`, in `INSERT INTO` and in `INSERT OVERWRITE INTO`; a `MERGE` has it.
- **The load history** is empty after an `INSERT OVERWRITE`, so a `COPY` loads the same file again. A `ROLLBACK` brings back the rows and the history.
- **A table replaced, dropped or renamed while a statement runs** (2026-12-26; `scripts/record/cases/round2/54_replaced_tables.sql`): the statement succeeds. `INSERT`, `INSERT OVERWRITE`, `UPDATE`, `DELETE` and `MERGE` leave the new table of the name alone. After `DROP TABLE` and `UNDROP TABLE` the inserted rows are there, and after a rename they are in the renamed table. `COPY` was not recorded; snowmock treats it like `INSERT`.
- **`CREATE TABLE … AS` in the same race** (2026-12-26, same script): as described above.
- **Rows added while an `INSERT OVERWRITE` runs** are gone when it finishes, if its source doesn't read the table (2026-12-26).
- A scalar subquery with several rows is `090150`; a correlated one without an aggregate is `002031`.

## Not verified against Snowflake

- [ ] Array binds (`executemany`) with `INSERT OVERWRITE INTO t VALUES (?, ?)`. snowmock: one overwrite that keeps every bound row, and a describe that says array binds are supported.
- [ ] An `INSERT OVERWRITE` whose source reads the table itself, while another session adds rows. snowmock: it starts again and reads them, like an `UPDATE`.

## Try it

```sql
CREATE DATABASE shop;
CREATE TABLE orders (id INT NOT NULL, price NUMBER(10,2), note VARCHAR(20), status STRING DEFAULT 'new');
INSERT INTO orders (id, price, note) VALUES (1, 12.50, 'first'), (2, NULL, NULL);
SELECT id, price, status FROM orders WHERE price IS NOT NULL;   -- 1, 12.50, new
SELECT COUNT(*), SUM(price) FROM orders;
SHOW TABLES;                                                     -- rows / bytes now reflect the data
UPDATE orders SET price = price * 2, note = UPPER(note) WHERE id = 1;  -- 1 row updated
DELETE FROM orders WHERE price IS NULL;                          -- 1 row deleted
TRUNCATE TABLE orders;
```
