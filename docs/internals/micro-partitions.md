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
   - It returns each partition's statistics: min, max and NULL count per column, computed with Arrow's comparators and rendered as text. A `VARIANT`, `OBJECT` or `ARRAY` column has a NULL count and no min or max ([semi-structured](semi-structured.md)).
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
   - It renders the SQL with fully qualified names and calls the engine.
   - For `INSERT` it maps the target columns, adds `DEFAULT` expressions for omitted columns, and appends the engine's new partitions to the table.
   - For `INSERT OVERWRITE INTO` the new partitions become the table's only ones: the catalog swaps the list, as for `TRUNCATE`, instead of appending to it. The source reads the version before, so it can read the table itself (`insert overwrite into t select … from t`), and a statement whose rows can't be written (a value that doesn't fit, a NULL in a NOT NULL column) leaves the old rows. Array binds give one statement with all their rows, as for `INSERT`. The table's load history is emptied, as by `TRUNCATE`. The result counts the inserted rows only ([INSERT](https://docs.snowflake.com/en/sql-reference/sql/insert) describes `OVERWRITE` as truncating the table before the insert).
   - For `DELETE` and `UPDATE` see [below](#update-delete-and-truncate).
5. **`snowmock-exec` (compute)** registers each table with DataFusion under its three-part name and runs the SQL with identifier normalisation off.
   - Each table is a `SnowTable` provider. When a query scans it, the provider first prunes partitions with their statistics, then reads only the rest. See [pruning](pruning.md).
   - **Older partitions.** The provider matches the table's columns to a file's by column id (by name in files written before ids existed). A column the file doesn't have was added later, and its rows read the column's DEFAULT, or NULL. A column that was dropped and added again therefore reads NULL in old rows, as recorded on Snowflake (#153).
   - **Type mapping.** `NUMBER(p,s)` becomes `Decimal128(p,s)`, so values stay exact. `VARCHAR` → `Utf8`, `DATE` → `Date32`, `TIMESTAMP_NTZ` → nanosecond timestamps.
   - **INSERT casting.** Each source column is cast to its target type with Arrow's strict casts. Failures become Snowflake's errors: `100038` for numbers, `100037` for booleans, `100040` for dates, `100074` for too-long strings, `100072` for NULL in a NOT NULL column, and `002020` for a wrong column count.
   - **Result types.** A result column that is a plain table column keeps its declared type (`VARCHAR(20)`, `NUMBER(10,2)`). Computed columns get the type of their Arrow result.
   - **Runtime.** The engine owns a small Tokio runtime and its API is synchronous. The server runs statements on a blocking thread.

## UPDATE, DELETE and TRUNCATE

Partitions are never edited, so these statements are copy-on-write: each writes the table's next version, and the catalog swaps the table's list of partitions for the new one. The old files stay in the store.

1. **`snowmock-sql`** (`dml.rs`) turns the statement into a query over the table's current version. It gives the table's columns, then a flag that is true for the rows the `WHERE` matches, then, for an `UPDATE`, one column per assignment with the row's new value.
   - `delete from t where a > 1` becomes `SELECT *, ("A" > 1) IS TRUE AS "__SNOWMOCK_MATCHED" FROM "T"`. `IS TRUE` makes a condition that is NULL keep the row, and a statement without `WHERE` matches every row.
   - `update t set a = a + 1 where b = 2` becomes `SELECT *, CASE WHEN "__SNOWMOCK_MATCHED" THEN "A" + 1 END AS "__SNOWMOCK_SET_0" FROM (SELECT *, ("B" = 2) IS TRUE AS "__SNOWMOCK_MATCHED" FROM "T") AS "T"`. The `CASE` computes a new value only for the rows that match, so `set a = 1 / b where b <> 0` never divides by zero. Every expression reads the row as it was before the statement.
   - The query is built from the statement's parsed expressions and goes through `SqlQuery` like any `SELECT`, so names, casts, subqueries, session variables and binds behave the same. In the `UPDATE` query the assignments come before the subquery with the condition, as `SET` comes before `WHERE` in the statement: `?` placeholders keep their numbers.
   - The subquery has the table's alias, or its name, so `t.a` and `x.a` (with `update t x`) work in `SET` and `WHERE`.
   - `SET (a, b) = …`, Time Travel clauses, joins and several tables in `TRUNCATE` are rejected with `SNOWMOCK-0001`. `MERGE`, `UPDATE … FROM` and `DELETE … USING` have their own note: [merge](merge.md).
2. **`snowmock-service`** (`data_exec.rs`, `run_change`) loads the table and its partitions, maps the assigned columns (`000904` for one the table doesn't have), and gives the query to the engine.
   - When the engine has written the new partitions, the catalog replaces the list, but only if it is still the one the statement read. If another statement changed the table meanwhile, this one starts again (up to 16 times).
   - A statement that matches no row writes nothing and keeps the version.
   - `TRUNCATE` replaces the list with an empty one, without the engine. It also empties the table's load history, so that a `COPY` loads the same staged files again ([stages](stages.md)); a `DELETE` doesn't.
3. **`snowmock-exec`** (`Engine::rewrite_as`) runs the query and builds the next version in memory.
   - `DELETE` drops the matched rows. `UPDATE` casts each new value to its column's type with INSERT's casts and errors, and puts it in the matched rows. Then INSERT's NOT NULL check runs over all rows.
   - The rows are written through `PartitionStore::write`, so the next version is split into partitions again. Columns added later are written out with their DEFAULT, and dropped ones are left out.
4. **Results.** `DELETE` returns one row with `number of rows deleted`. `UPDATE` returns `number of rows updated` and `number of multi-joined rows updated`; the second is 0 without `FROM`. `TRUNCATE` returns the status `Statement executed successfully.` The server reports the statement type ids recorded for `UPDATE`, `DELETE` and `TRUNCATE TABLE` ([catalog](catalog.md)); with them the Python connector's `rowcount` is the number of changed rows.

## Differences

- Pruning uses min, max and NULL count only, and its numbers are in the server log rather than a query profile (see [pruning](pruning.md)). Metadata-only `COUNT(*)`/MIN/MAX and `GET_QUERY_OPERATOR_STATS` come next.
- Partition files of dropped or replaced tables stay in the store; there's no garbage collection or Time Travel retention yet.
- Each INSERT, UPDATE, DELETE, MERGE and TRUNCATE is its own version, written immediately, also inside a transaction, which only remembers how to undo it ([transactions](transactions.md)).
- `UPDATE` and `DELETE` write every row that stays into new partitions, also the rows they don't change. Snowflake replaces only the partitions that hold changed rows. The whole table is held in memory while it is written.
- Nothing about `UPDATE`, `DELETE` and `TRUNCATE` is recorded from Snowflake yet. Best knowledge, to be compared with a real account:
  - the result columns, their types and `TRUNCATE`'s status text;
  - the errors: a value that doesn't fit its column fails as in INSERT (`100038`, `100037`, `100040`, `100074`, `100072`), an unknown table with `002003` and an unknown column with `000904`, and their messages and positions are INSERT's and SELECT's;
  - a number with more digits after the point than its column is rounded, and a number is written into a `VARCHAR` column as text, as INSERT does;
  - `TRUNCATE TABLE IF EXISTS` of a missing table succeeds with the same status text;
  - `UPDATE` that sets one column twice is rejected with `SNOWMOCK-0001`; Snowflake's error isn't known.
- The `WHERE` of an `UPDATE` or `DELETE` is computed as a column, not as a filter, so the order of its conditions doesn't protect a conversion as it does in a `SELECT`: `DELETE FROM y WHERE k = 'd' AND s::DATE >= '2024-01-01'` can fail for a row whose `k` isn't `'d'` and whose `s` isn't a date. The statement then changes nothing.
- Outside a transaction `COMMIT` and `ROLLBACK` succeed and do nothing. Inside one, a `ROLLBACK` brings back what an `UPDATE` or `DELETE` changed, but not what a `TRUNCATE` removed.
- `SET a = DEFAULT` isn't supported. A window function in the `SET` or the `WHERE` of an `UPDATE`, or in the `WHERE` of a `DELETE`, is refused with `SNOWMOCK-0001`: it would be computed over every row of the table. One inside a subquery there is the subquery's own, and works (`where id in (select id from t qualify row_number() over (…) > 1)`). With a column named `__SNOWMOCK_MATCHED` or `__SNOWMOCK_SET_<n>`, the names the rewrite uses, an `UPDATE` or a `DELETE` can fail; it then changes nothing, and it never writes a NULL in place of a value.
- `INSERT OVERWRITE` isn't recorded from Snowflake. To check there (`insert.overwrite_*` in `scripts/record/cases/round1/14_insert.sql`):
  - [ ] the result of `INSERT OVERWRITE INTO i2 VALUES (10, 'x')`. snowmock: `number of rows inserted`, 1;
  - [ ] `INSERT OVERWRITE i5 VALUES (1)` and `INSERT OVERWRITE TABLE i5 VALUES (1)`. snowmock: `SNOWMOCK-0001`;
  - [ ] whether a `COPY` loads the same staged file again after an `INSERT OVERWRITE`. snowmock: yes, as after a `TRUNCATE`;
  - [ ] array binds (`executemany`) with `INSERT OVERWRITE INTO i2 VALUES (?, ?)`. snowmock: one overwrite that keeps every bound row, and a describe that says array binds are supported;
  - [ ] `INSERT OVERWRITE` inside a transaction, then `ROLLBACK`. snowmock: the old rows are back ([transactions](transactions.md)), but the load history that the overwrite emptied stays empty, so a `COPY` loads a file again that was loaded before the transaction;
  - [ ] a statement that runs while another overwrites the table. snowmock: the overwrite replaces whatever the table holds when it finishes, also rows that were added while it ran. When its source reads the table itself, it starts again instead, like an `UPDATE`.
- A column in `SET` or `WHERE` can be qualified with the table's alias or name, not with its schema or database (`update s.t set s.t.a = 1` fails).
- A `WHERE` that isn't a boolean (`where 1`) fails in the engine with `SNOWMOCK-0001`, as it does in a SELECT.
- A concurrent statement makes an `UPDATE` or `DELETE` start again, so one with a function like `RANDOM()` can be evaluated more than once; Snowflake locks the table instead.
- Unsupported so far, reported as `SNOWMOCK-0001`:
  - `VARIANT`/`OBJECT`/`ARRAY`/`TIMESTAMP_TZ` columns with data;
  - multi-table INSERT, and `INSERT OVERWRITE` written without `INTO` or with `TABLE`;
  - views;
  - `* RENAME …` over anything but one plain table, which the engine doesn't implement (#145);
  - `UPDATE … SET (a, b) = …`;
  - Time Travel (`AT`, `BEFORE`), `CHANGES`, `SAMPLE`/`TABLESAMPLE` and `CONNECT BY`. Snowflake reads an old version, the changes or a part of the rows; for a table without history it fails with `000707` or `000709`, and without change tracking with `091930` (recorded 2026-12-24, #354). snowmock refuses all of them, whatever the table.
- `FOR UPDATE` fails with `000002` as on Snowflake (recorded, #354).
- The engine's planner reads only the fields of the parsed statement that it knows, so a clause in any other field would be dropped without an error. `ignored.rs` in `snowmock-sql` refuses each such clause, in a query at any depth, the source of an `INSERT` and the query of a `SET`. Its patterns name every field of the parser's `Query`, `Select`, `Join` and of the three table factors that the engine plans (a table, a subquery, a function), so a parser update that adds a field to one of them doesn't compile until someone decides about it. Other types aren't covered: the types of an alias's columns (`t AS x (a INT)`) are still dropped.
- Functions and operators are DataFusion's. Many match Snowflake's names and behaviour, but not all.
  - Unknown functions fail with `002140`. Context functions (`CURRENT_USER()`, …) only work in engine-free SELECT statements.
  - Result types of arithmetic follow Snowflake's rules for number literals and `+ - * / %`; see [arithmetic](arithmetic.md).
- Repeated result names: a reference to a repeated name is `002028` as on Snowflake, but only where the SQL layer sees the repeat. A wildcard over a subquery or CTE is expanded only when that query's SELECT list names every column (no wildcard in it, no column list on it), and only when it is the one source of the FROM: `select *, a from (select * from t)` and `select *, a from (select 1 a) d, (select 2 b) e` still fail in the engine (`000013`). A reference through them is `002028` ([joins](joins.md#a-subquery-in-from-without-an-alias)). `HAVING` over a repeated alias isn't checked (leftovers in #249; recorded in #142, #236).
- Error codes for conversion failures are snowmock's best knowledge until compared with recorded output (#36).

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
