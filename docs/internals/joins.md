# Joins with USING and NATURAL

Notes on the merged key column of `JOIN … USING (…)` and `NATURAL JOIN`. Recorded on Snowflake 2026-12-24 (#350).

## How Snowflake does it

A join with `USING` or `NATURAL` merges each key column of the two sides ([JOIN](https://docs.snowflake.com/en/sql-reference/constructs/join)):

- The unqualified name is the first value that isn't NULL over the joined tables, in every clause and in subqueries too. In `a RIGHT JOIN b` it is `b`'s value, and in a chain of full joins it is the first one any table has.
- A qualified name (`a.id`) is that table's own column, NULL where the table has no row.
- `*` gives the keys first, in the order of the `USING` list, and then the other columns table by table. `a.*` gives all of `a`'s columns, the key included.
- The key has the type of the column it is read from: the left one's for inner and left joins, the right one's for right joins. A full join gives the common type (`INT` and `NUMBER(10,2)` give `NUMBER(38,2)`).
- A `NATURAL` join's keys come in the left table's order. In `a JOIN b USING (id) JOIN c USING (x)` `*` gives the last join's key first: `X`, then `ID`.
- A qualifier in the list is ignored, even one that names no table (`USING (zz.id)`).
- A key that one side doesn't have fails with `002004`, one that a side has twice (`a JOIN b ON … JOIN c USING (id)`) with `002028`, and one listed twice with `002025`. `002028` also reports an unqualified key that a later table has too, and an `EXCLUDE` of a name that two tables have. Two tables with one alias fail with `002027`.

## How snowmock does it

The engine keeps the key columns of both sides and reads an unqualified name from the table whose name sorts first, so `using.rs` in `snowmock-sql` rewrites such a statement before the engine sees it. `SqlQuery::render_checked` calls it with the catalog's columns.

- The condition becomes `ON a.id = b.id`. In a chain the left operand is the key merged so far.
- An unqualified key becomes the column it stands for: the left one for inner, left and `ASOF` joins, the right one for right joins, and `COALESCE` of both only for full joins. A plain column keeps [pruning](pruning.md) and join planning as they are with `ON`.
- Wildcards over such a join are written out, with `EXCLUDE`, `REPLACE` and `RENAME` applied to the merged list.
- Names are resolved from the innermost query outwards: a subquery's own column comes before a key of the query around it.
- A join in parentheses with an alias becomes a subquery that gives the merged columns.
- A statement without `USING` or `NATURAL` isn't touched.

The columns of some sources aren't known to `snowmock-sql` (a table function, for one). Such a source can still be joined, but a statement whose meaning depends on its columns fails with `SNOWMOCK-0001` instead of guessing.

## Differences

- **A natural join without a common column.** Snowflake makes `a NATURAL LEFT JOIN b` a cross join (recorded 2026-12-24). snowmock joins on `TRUE`, which gives the same rows unless `b` is empty: then it keeps `a`'s rows. Snowflake's answer for an empty `b` isn't recorded.
- **Two tables of one name.** Only two tables or CTEs with the same written alias fail with `002027`. Any other pair of sources with one name in such a FROM (`a JOIN a USING (id)`) fails with `SNOWMOCK-0001`; Snowflake's answer isn't recorded.
- **Rejected statements.** `* ILIKE` over such a join (#351), a wildcard option that names a missing column, a qualified one (`EXCLUDE (a.x)`) or one twice (`EXCLUDE (x) REPLACE (… AS x)`), lambdas in such a statement, and such a join inside the `ORDER BY` of a set operation or in `LIMIT` fail with `SNOWMOCK-0001`.
- **`ORDER BY` over a name that is a column of the result and the key.** `SELECT a.id FROM a FULL JOIN b USING (id) ORDER BY ABS(id)` fails with `SNOWMOCK-0001`. Snowflake runs it (recorded 2026-12-24), but the rows recorded don't show which of the two `ABS` reads.
- **`HAVING` over an alias named like the key.** `SELECT MAX(x) AS id FROM a JOIN b USING (id) HAVING id > 1` fails with `SNOWMOCK-0001`, where Snowflake reports `000979` / `42601` (recorded 2026-12-24). In `WHERE`, `GROUP BY`, `HAVING` and `QUALIFY` snowmock takes the key before such an alias, and in `ORDER BY` the alias; other statements of this kind aren't recorded.

## Try it

```sql
CREATE TABLE a (id INT, x INT);
CREATE TABLE b (id INT, y INT);
INSERT INTO a VALUES (1, 10), (2, 20);
INSERT INTO b VALUES (2, 200), (3, 300);
SELECT id, a.id, b.id FROM a FULL JOIN b USING (id) ORDER BY id;  -- 1 1 NULL, 2 2 2, 3 NULL 3
SELECT * FROM a RIGHT JOIN b USING (id) ORDER BY id;              -- ID X Y: 2 20 200, 3 NULL 300
```
