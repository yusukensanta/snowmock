# Common table expressions

Notes on the names of `WITH` queries. The types of a recursive CTE's columns are in [arithmetic](arithmetic.md).

## How Snowflake does it

A recursive CTE ([WITH](https://docs.snowflake.com/en/sql-reference/constructs/with)) reads itself in the part after `UNION ALL`. There its name is a table name like any other (recorded 2026-12-24 and 2026-12-26, #352):

- `r.id` is a column of the reference `FROM r`, also in `JOIN r ON …` and `WHERE`.
- With an alias, `FROM r q`, the column is `q.id`, and `r.id` fails with `000904`.
- A quoted name that isn't upper-case, `WITH RECURSIVE "r" …`, fails with `001100`, `'r' is an invalid Recursive CTE`.

A recursion doesn't need the word `RECURSIVE` (recorded 2026-12-26).

What a name means (recorded 2026-12-26, #360 and #391):

- A `WITH` query can be read by those after it in its `WITH` and by the query of that `WITH`. Anywhere else its name is a table's: in `WITH b AS (SELECT * FROM a), a AS (…)`, `b` reads the table `a`.
- Of the `WITH` queries of one name that can be read, the **first** counts: the one furthest out, not the nearest. In `WITH w AS (SELECT 1 k) SELECT * FROM (WITH w AS (SELECT 2 k) SELECT k FROM w) p` the answer is 1. The same holds in a subquery, in a branch of a `UNION` and for two queries of one name in one `WITH`. The query that loses is still compiled, so an unknown column in it fails.
- A view's `WITH` queries are its own.
- A `WITH` query that reads its own name is a recursion. It fails with `001100` when it isn't a set operation whose first part reads something else, or when it reads itself from a subquery; `UNION` without `ALL` isn't allowed in it.

## How snowmock does it

The engine and the other passes take the nearest `WITH` query and have one namespace for all of them. So `cte_names.rs` in `snowmock-sql` renames, before anything else reads the statement, a `WITH` query that loses to an earlier one, and one whose name is also read as a table; references that mean it keep the old name as their alias. It also writes `RECURSIVE` where a query reads itself. The `001100` check runs on the statement as parsed.

`snowmock-sql` (`query.rs`) finds a recursive CTE by its reading its own name under `WITH RECURSIVE`. The engine registers the rows of the previous step under that name in lower case, so it didn't find `r.id` under `R`. `alias_itself` therefore gives each reference to itself the CTE's name as an alias, unless one is written. The replayed statements are in `crates/service/tests/recorded/ctes.txt`.

The engine plans every `UNION` under `WITH RECURSIVE` from its two sides alone, also in a `WITH` query that reads nothing of itself, and would drop its `ORDER BY`, `LIMIT` and own `WITH`. `keep_clauses` puts such a body in parentheses, which the engine plans whole (#1159). A recursion's own `ORDER BY` and `LIMIT` are ignored, as on Snowflake (recorded 2026-12-28).

A wildcard beside a column of the same name, `SELECT r.id, r.* FROM r`, is written out as its columns, under the names of a list after the name of the `WITH` query if it has one (`cte_column_list_wildcard.txt`, recorded 2026-12-27, #749). So are the names of a list after the alias of a table or a subquery, and `COLUMN1`… of a `VALUES` list (`alias_column_list_wildcard.txt`, #1025).

### A column list after an alias

As recorded on Snowflake 2026-12-27 (#1042): a list that names fewer columns than the source has renames the first ones; one that names more is `001087` under the alias; after a reference to a `WITH` query it is ignored, however long, so `cte_names.rs` drops it there. That holds for a recursion's reference to itself too (recorded 2026-12-28, #1084), where its names name nothing. The engine takes only a list that names every column, so `alias_columns.rs` in `snowmock-exec` plans the source without the alias, counts its columns and completes the list or refuses it.

A `WITH` query is computed once: every place that reads it has the same values of `RANDOM()`, `UUID_STRING()`, `SEQ4()` and `seq.NEXTVAL`, also through other `WITH` queries (recorded 2026-12-26, #634). The engine plans the query in each place. `SEQn` counts the rows of its place and so gives the same there; for the others `computed_once.rs` refuses a statement that would compute such a query more than once. It runs when the statement is rendered, with sequences and SQL functions written out.

The rows a step reads back have the lengths and nullability of the CTE's result, which the engine's plan of the self-reference hasn't, so the step reads them through a projection of its own (`recursive_types.rs`). Without it a step joined by `OR`, as `CONNECT BY a OR b` writes one, failed with `SNOWMOCK-0001` (#1269).

## CONNECT BY

A hierarchical query ([CONNECT BY](https://docs.snowflake.com/en/sql-reference/constructs/connect-by)), recorded on 2026-12-26 and 2026-12-28 (#661) and replayed by `crates/service/tests/recorded/connect_by.txt`:

- Rows with a `START WITH` condition are the roots; without the clause every row is one. A child is found by `PRIOR` equalities.
- `LEVEL` is 1 for a root. It can be read in the SELECT list only, also as `t.LEVEL`, and wins over a column of the table with that name there. In `WHERE` it is the table's column, or `000904` without one. `CONNECT_BY_ROOT LEVEL` is the row's own level, and the value of `SYS_CONNECT_BY_PATH` reads the table's columns only.
- An aggregate reads the table's columns only: `MAX(LEVEL)` is `000904`, or the table's own column `LEVEL` if it has one, `MAX(t.LEVEL)` is `000904`, and `SYS_CONNECT_BY_PATH` in an aggregate is `002139`. Aggregated outside, over a subquery or a `WITH` query with the hierarchy, `LEVEL` is a column as any other.
- An aggregate stands alone in its item: `MAX(id) + 1` is `000979`, `MAX(id + 1)` runs. A window function in the SELECT list is `001123`.
- Two columns of the result with one name are `002025`, also when one comes from a wildcard. A list with an aggregate may have them. `CREATE VIEW` fails so too, also with a column list of its own.
- `TOP n` is read and ignored, `TOP 0` too: every row comes back. `LIMIT` works, and so does a `TOP` of a query around the hierarchy. Recorded on 2026-12-28, also with `ORDER BY` and `DISTINCT`.
- `NOCYCLE`, `GROUP BY`, `HAVING`, `QUALIFY`, `ORDER SIBLINGS BY` and `START WITH` without `CONNECT BY` are syntax errors (`001003`). There is no `CONNECT_BY_ISLEAF` or `CONNECT_BY_ISCYCLE` (`000904`).
- Seen by hand on 2026-12-28 and not replayed: without `ORDER BY` the rows of a table of 4000 rows and 7 levels came level by level, the children in the order of their parents and those of one parent in the order of the table, three times the same; Snowflake promises no order. A chain of 3000 levels runs; a limit wasn't looked for further.
- `WHERE` is applied to the finished hierarchy. There `level` is the table's column, or a name of the SELECT list: `SELECT id, level … WHERE level = 2` filters by the level, and beside `level + 10 AS level` it reads that item (recorded 2026-12-30). A list that reads the level under another name only, as `level AS l`, gives no `level` to read (`000904`). Over a join it is `000904` here (see Differences). A table with a column `LEVEL` beside a list that reads the level is `002025`. A subquery's `level` is its own, and it can't read the hierarchy's.
- `START WITH` reads the table's column `LEVEL`, or fails with `000904`.
- `ORDER BY` reads the columns of the result only, also inside an expression. A name with a table's before it is `000904`, also the query's own table.
- A column list after an alias in `FROM` renames the first columns, as anywhere else.
- `t.*` and `EXCLUDE` work as in any SELECT list.
- The rows a hierarchy reads are numbered once, before the walk: `SEQn` and a seeded `RANDOM` there give each row one value, in the order of the source, and so do those of a subquery in the condition (recorded 2026-12-31, #1553). snowmock computes such a source once (`computed_once.rs`); up to v0.23.0 it was `SNOWMOCK-0001`, except through a view, which gave other numbers.
- A condition without `PRIOR`, such as `CONNECT BY LEVEL <= n`, is `001109`.
- A condition that is, as a whole, a `NOT`, a `BETWEEN`, `IS [NOT] NULL`, a `CASE`, `IFF`, `NVL`, `EQUAL_NULL` or `BOOLOR` is `001108`, also at `CREATE VIEW`; beside another condition by `AND` or `OR`, or as a side of a comparison, each runs (recorded 2026-12-31, #1269). Other functions weren't recorded and run. A view that an earlier version stored with one opens, and fails when read; `GET_DDL` writes it with the columns it was made with.
- `CONNECT_BY_ROOT c` is the root's value of the column, named `C`. `SYS_CONNECT_BY_PATH(value, separator)` puts the separator before each value from the root on; a `NULL` value or separator makes the path `NULL` for that row and those below. The separator needn't be a constant: each row puts its own before its value.
- A condition can read the child's columns beside the parent's (`PRIOR`), and needn't be an equality. It can call functions and use `IN (SELECT …)`; a correlated subquery is `002031`. A subquery there that reads a column which the hierarchy's table hasn't fails with `000904`, also the subquery's own column (seen 2026-12-28, not replayed), and so does `WHERE … IN (SELECT id …)` with `002025`.
- A cycle does not end by itself (a two-row one still ran after a minute and was cancelled).
- Over a join, `WHERE` is applied in two places (recorded 2026-12-28): a condition that reads several tables before the walk, one that reads a single table after it, but before it where the table is on the `NULL`-filled side of a `LEFT JOIN`. `ON` is part of the join. An aggregate over a join of two tables with a column `id` fails with `002025`.
- Over a join a hierarchy reads columns by their names, not by their tables (recorded 2026-12-28). A name that several tables have, read in `CONNECT BY`, is `002028` unless a column of the result has it. `START WITH`, the child's side of `CONNECT BY`, a `WHERE` that applies after the walk and `SYS_CONNECT_BY_PATH` fail with `002025` where they read `a.x` and the result's `x` is something else; the child's side also with an internal error. `PRIOR a.x` reads the result's `x`: `PRIOR m.id` beside `SELECT e.id` is `PRIOR e.id`, and `PRIOR name` beside `upper(name) AS name` is the upper-cased value, over one table too. `CONNECT_BY_ROOT` reads its own table's column.
- An item of the SELECT list can take a name that a column has, or a new one (recorded 2026-12-28). `PRIOR x` reads the item named `x`, over the parent's row: beside `k * 100 AS k`, `PRIOR k` is `PRIOR k * 100`, and beside `CONNECT_BY_ROOT id` (which is named `ID`) `PRIOR id` is the root's, so `CONNECT BY parent = PRIOR id` doesn't end there. `WHERE x` is `002025` where the table has a column `x` too, also from a subquery there, and reads the item otherwise; beside an aggregate named `x` it reads the column; after `CONNECT_BY_ROOT x` it reads the root's value. `START WITH`, the rest of `CONNECT BY`, `SYS_CONNECT_BY_PATH` and `CONNECT_BY_ROOT` read the column.
- A statement can have several hierarchies: in the branches of a set operation, in subqueries, `WITH` queries and views, and one over another's result. Each branch of a set operation is checked for repeated names (`002025`) on its own. A hierarchy written in the `START WITH`, `CONNECT BY` or `WHERE` of another fails (`001109`, an internal error and `002025`); through the name of a `WITH` query it runs in `START WITH`.

`connect_by.rs` in `snowmock-sql` writes the query as a recursive `WITH` query. `PRIOR` of an item's name is written as the item, each column of it under `PRIOR` (`connect_by/items.rs`); a name in `WHERE` that an item has is marked, and `unnamed.rs`, which knows the table's columns, fails it or gives it back. A join is first made one source (`connect_by/join.rs`): a subquery that selects each column written with a table's name, under a name of its own, with the conditions that go before the walk in its `WHERE`. The rows of the `FROM` are read through a `WITH` query, as the recursion reads them twice. Each row carries the values that `PRIOR` reads of it and of its ancestors; `snowmock_connect_path` (`snowmock-exec`, `connect_path.rs`) fails when one comes again, so a cycle ends with an error. Each hierarchy of a statement has its own names, and those of the branches of a set operation have their `WITH` queries in the query of that operation. Each subquery of a condition is a `WITH` query of its own, which can't be correlated, and the condition that has it is in the `WHERE` of the recursion's step, as the engine has no subquery in a join's condition. An `ORDER BY` of an expression sorts a query around the hierarchy, which so can't read another column. Two columns of one name are found when the statement is rendered (`unnamed.rs`), where the columns of a wildcard are known.

## Differences

- `CONNECT_BY_ROOT c` over a number is `NUMBER(38,0)`, on Snowflake the column's own type: `NUMBER(3,0)` over the literals `100` and `2` (recorded 2026-12-31, #1550).
- A column beside a wildcard of the same name still fails (`SNOWMOCK-0001`) where the `WITH` query's SELECT list has a wildcard or it is a `VALUES` list, so that its columns aren't known.
- The list of a `WITH` query itself, `WITH r(a, b) AS (…)`, has to name every column; Snowflake fails another length with `001087`, snowmock with `SNOWMOCK-0001`.
- A list that gives two columns one name, `(SELECT 1, 2) s(a, a)`, is `SNOWMOCK-0001`; Snowflake has both.
- `TABLE(GENERATOR(…)) g(a)` is `001080` under `SELECT *`; Snowflake's error is `001087`.
- `CONNECT BY` is supported over tables, `WITH` queries and subqueries in `FROM`, joined by a comma, `JOIN`, `CROSS JOIN` or `LEFT JOIN`. Over a join every column has to be written with its table's name (`h.id`), except in `ON`, as snowmock doesn't know the tables' columns where it writes the query. `SELECT *` and `t.*`, `RIGHT`, `FULL`, `NATURAL` and `LATERAL` joins, `USING`, an aggregate, a subquery in `WHERE` or one that reads the join's columns, and `LEVEL` in a condition that goes before the walk are `SNOWMOCK-0001` there, and so is a date part written without quotes (`DATEADD(day, …)`), which reads as a column. So is a `WHERE` condition on the table of a `LEFT JOIN` that another join or condition matches too, which is an internal error on Snowflake (seen 2026-12-28, not replayed). A condition can use comparisons, arithmetic, `AND`, `OR`, `NOT`, `IN` with a list or an uncorrelated subquery, `BETWEEN`, `LIKE`, `IS NULL`, `CASE`, casts and common functions of values (`UPPER`, `CHR`, `COALESCE`, `NVL`, `IFF`, `SUBSTR`, …; the list is in `connect_by.rs`) over columns, constants and `PRIOR` columns, and needs a `PRIOR`. Other functions, also user-defined ones, and `PRIOR` of an expression are `SNOWMOCK-0001`, and `PRIOR` inside brackets with `AND` or `OR` is `001003`. So are (`SNOWMOCK-0001`) a hierarchy written in the SELECT list or a condition of another, a wildcard in a function other than `COUNT(*)`, a hierarchy function in `WHERE`, and a cycle. Also `SNOWMOCK-0001`: a subquery in `FROM` or in a condition with `LIMIT`, `TOP`, `FETCH` or `SAMPLE`, rows or a condition's subquery with a value that differs each time (`RANDOM`, `SEQn`, a sequence; also from a view), a branch whose `PRIOR` values take more than 512 KiB, and an `ORDER BY` with a subquery, an aggregate or a window function. Some conditions with `OR` fail in the engine. `CONNECT_BY_ROOT` takes a column and stands alone as an item of the SELECT list: inside an expression it fails. Without `CONNECT BY`, an item of the SELECT list that is `CONNECT_BY_ROOT` of a column is that column, named as the column; inside an expression, in `WHERE` or in `ORDER BY` it fails on both (recorded 2026-12-31). In the body of a user-defined function and in the query of an unload it still fails here.
- The parser reads `PRIOR` only outside brackets, so `prior_brackets.rs` writes each `PRIOR name` in brackets after `CONNECT BY` as a call before parsing and makes it `PRIOR` again after (#1269). A function of the parent's row in brackets (`PRIOR upper(x)`) fails here.
- Over a join, a statement that is both `002028` and `002025` by the rules above is `002025` here; Snowflake names the ambiguous column.
- Over a join, `level` in `WHERE` beside a SELECT list that reads the level is `000904`; Snowflake filters by the list's `LEVEL`, or fails with `002025` beside a column `LEVEL` of a table.
- A view over a hierarchy whose `WHERE` reads a name of its SELECT list (also `level`) is created, and reading it fails with `000904` (#1269).
- `PRIOR x` of an item that has what a condition can't (another function, a subquery, `CONNECT_BY_ROOT`, a path, an aggregate) is `SNOWMOCK-0001`, and so is `WHERE x` after `CONNECT_BY_ROOT x`. So is a subquery of `WHERE` with a `FROM` that names such an `x` without a table, which may be its own column or the hierarchy's. Where the columns of the source aren't known (`* RENAME`), a name of the list in `WHERE` is `SNOWMOCK-0001`. Over a join, `PRIOR x` beside an expression named `x` is `SNOWMOCK-0001`.
- A new name of the SELECT list in `SYS_CONNECT_BY_PATH` or `CONNECT_BY_ROOT` reads the item on Snowflake, and fails here (#1269). Not recorded, and run here as written: a name that only an expression of the SELECT list or `CONNECT_BY_ROOT` reads.
- A subquery in a condition or in `WHERE` runs here, also where it reads a column that the hierarchy's table hasn't, which Snowflake fails. A correlated one in a condition is `000904` here, `002031` on Snowflake.
- A hierarchy whose `START WITH` or rows read the outer query, as in `LATERAL` or `EXISTS`, and a hierarchy as the first part of a recursive `WITH` query fail in the engine (`SNOWMOCK-0001`). One that reads the outer query only in `WHERE` can run here; Snowflake fails a correlated hierarchy in `EXISTS` or `LATERAL` with `002025` (seen 2026-12-28, not replayed). A `WITH` query with a hierarchy that a `CONNECT BY` condition reads runs here; Snowflake has an internal error (seen 2026-12-28, not replayed).
- `SELECT *` over an alias with a column list, and some subqueries in `WHERE`, are internal errors on Snowflake (seen 2026-12-28, not replayed); they run here.
- `CREATE VIEW` over a query with a clause that is `001003` beside `CONNECT BY` (`NOCYCLE`, `GROUP BY`, `HAVING`, `QUALIFY`, `ORDER SIBLINGS BY`, `START WITH` alone), or with `SYS_CONNECT_BY_PATH` in an aggregate (`002139`), succeeds here and every read of the view fails. Snowflake fails the `CREATE VIEW`, recorded for `NOCYCLE` and for the aggregate.
- Without `ORDER BY` the rows mostly come in the same order here, but with a `WHERE` they can come in another one from run to run.
- A scalar subquery in the SELECT list beside `CONNECT BY` runs here; Snowflake fails with an internal error (`000603`, seen 2026-12-28, not replayed). A column beside an aggregate, `SELECT id, COUNT(*)`, is `000979` here; Snowflake leaves the column out of the result.
- A `WITH` query with `RANDOM()` or `RAND()` without a seed, `UUID_STRING()` without arguments, `ZIPF`, a sample or a sequence that is read more than once is computed once, as Snowflake does: `snowmock-sql` (`computed_once.rs`) marks it, and `snowmock-exec` (`order_by_all.rs`) sets the engine's `MATERIALIZED` on it (#895). Not supported (`SNOWMOCK-0001`): one that a recursive step reads, a recursive one, and one that reads the outer row. Versions up to v0.14.13 gave other values in each place without an error. A view with such a value that a statement reads twice is not covered; what Snowflake does there isn't recorded.
- Without the word `RECURSIVE`, a recursion with `UNION` instead of `UNION ALL` is refused (`SNOWMOCK-0001`); Snowflake refuses it with or without the word, and here it runs with it.
- A recursion that reads itself from a subquery in its recursive part, `UNION ALL SELECT id + 1 FROM (SELECT * FROM a) q`, runs here; Snowflake fails with `001100` (recorded 2026-12-26).
- A recursive CTE with a quoted name that isn't upper-case runs here; Snowflake fails with `001100`.
- A recursive part that reads a table of the CTE's name by its full name, such as `db.s.r` beside `r`, fails on Snowflake as a second self-reference (recorded 2026-12-26). snowmock refuses it without an alias (`SNOWMOCK-0001`), where the engine would return other rows, and runs it with one.

## Try it

```sql
WITH RECURSIVE r(id) AS (
  SELECT 1 UNION ALL SELECT r.id + 1 FROM r WHERE r.id < 3
)
SELECT * FROM r;  -- 1, 2, 3
```
