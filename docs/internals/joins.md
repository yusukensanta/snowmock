# Joins with USING and NATURAL

Notes on the merged key column of `JOIN … USING (…)` and `NATURAL JOIN`. The recordings are in #350.

## How Snowflake does it

A join with `USING` or `NATURAL` merges each key column of the two sides ([JOIN](https://docs.snowflake.com/en/sql-reference/constructs/join)):

- The unqualified name is the first value that isn't NULL over the joined tables, in every clause and in subqueries too. In `a RIGHT JOIN b` it is `b`'s value, and in a chain of full joins it is the first one any table has.
- A qualified name (`a.id`) is that table's own column, NULL where the table has no row.
- `*` gives the keys first, in the order of the `USING` list, and then the other columns table by table. `a.*` gives all of `a`'s columns, the key included.
- A key that one side doesn't have fails with `002004`.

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

- **Type of the key.** An inner, left or right join gives the key the type of the side it is read from. What Snowflake does when the sides' types differ (`INT` and `NUMBER(10,2)`) isn't recorded.
- **Order of a `NATURAL` join's keys.** With several common columns `*` gives them in the left table's order, as PostgreSQL does. Snowflake's order isn't recorded.
- **Joins with different keys.** In `a JOIN b USING (id) JOIN c USING (x)` `*` gives the last join's key first (`X`, then `ID`), as PostgreSQL does. Not recorded.
- **A key that a side has twice**, as in `a JOIN b ON … JOIN c USING (id)`, fails with `002028`. Snowflake's answer isn't recorded.
- **Rejected statements.** Two tables of one name or alias in such a FROM, a column twice in one `USING` list, `* ILIKE` over such a join (#351), a wildcard option that names a missing column, a qualified one (`EXCLUDE (a.x)`) or one twice (`EXCLUDE (x) REPLACE (… AS x)`), lambdas in such a statement, and such a join inside the `ORDER BY` of a set operation or in `LIMIT` fail with `SNOWMOCK-0001`.
- **An alias named like the key.** In `WHERE`, `GROUP BY`, `HAVING` and `QUALIFY` the key comes before an alias of the SELECT list, and in `ORDER BY` the alias comes first. An `ORDER BY` expression over a name that is both can be ambiguous to the engine and fail. Not recorded.

## Try it

```sql
CREATE TABLE a (id INT, x INT);
CREATE TABLE b (id INT, y INT);
INSERT INTO a VALUES (1, 10), (2, 20);
INSERT INTO b VALUES (2, 200), (3, 300);
SELECT id, a.id, b.id FROM a FULL JOIN b USING (id) ORDER BY id;  -- 1 1 NULL, 2 2 2, 3 NULL 3
SELECT * FROM a RIGHT JOIN b USING (id) ORDER BY id;              -- ID X Y: 2 20 200, 3 NULL 300
```
