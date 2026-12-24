# Joins

Notes on the merged key column of `JOIN … USING (…)` and `NATURAL JOIN`, recorded on Snowflake 2026-12-24 (#350), and on the [order of inner joins](#the-order-of-inner-joins) (#361).

## How Snowflake does it

A join with `USING` or `NATURAL` merges each key column of the two sides ([JOIN](https://docs.snowflake.com/en/sql-reference/constructs/join)):

- The unqualified name is the first value that isn't NULL over the joined tables, in every clause and in subqueries too. In `a RIGHT JOIN b` it is `b`'s value, and in a chain of full joins it is the first one any table has.
- A qualified name (`a.id`) is that table's own column, NULL where the table has no row.
- `*` gives the keys first, in the order of the `USING` list, and then the other columns table by table. `a.*` gives all of `a`'s columns, the key included.
- The key has the type of the column it is read from: the left one's for inner and left joins, the right one's for right joins. A full join gives the common type (`INT` and `NUMBER(10,2)` give `NUMBER(38,2)`).
- A `NATURAL` join's keys come in the left table's order. In `a JOIN b USING (id) JOIN c USING (x)` `*` gives the last join's key first: `X`, then `ID`.
- A `NATURAL` join without a common column pairs every row of one side with every row of the other. An outer one keeps the rows of its outer side when the other side is empty.
- A qualifier in the list is ignored, even one that names no table (`USING (zz.id)`).
- A key that one side doesn't have fails with `002004`, one that a side has twice (`a JOIN b ON … JOIN c USING (id)`) with `002028`, and one listed twice with `002025`. `002028` also reports an unqualified key that a later table has too, and an `EXCLUDE`, `REPLACE` or `RENAME` of a name that two tables have. Two tables with one alias fail with `002027`, also when the tables differ. A join in parentheses takes no alias (`000989`).
- In `SELECT a.id … ORDER BY ABS(id)` the `id` is the output column, `a.id`, not the key. The same holds with `DISTINCT` or `GROUP BY a.id`, in `RANK() OVER (ORDER BY id)`, and for a computed output (`-y AS id`). In the SELECT list and in `WHERE`, `id` is the key even beside `-y AS id`.

## How snowmock does it

The engine keeps the key columns of both sides and reads an unqualified name from the table whose name sorts first, so `using.rs` in `snowmock-sql` rewrites such a statement before the engine sees it. `SqlQuery::render_checked` calls it with the catalog's columns.

- The condition becomes `ON a.id = b.id`. In a chain the left operand is the key merged so far.
- An unqualified key becomes the column it stands for: the left one for inner, left and `ASOF` joins, the right one for right joins, and `COALESCE` of both only for full joins. A plain column keeps [pruning](pruning.md) and join planning as they are with `ON`.
- Wildcards over such a join are written out, with `EXCLUDE`, `REPLACE` and `RENAME` applied to the merged list.
- Names are resolved from the innermost query outwards: a subquery's own column comes before a key of the query around it.
- `ORDER BY a.id` makes the engine add `a.id` to the SELECT list, where it refuses it beside the unqualified key `id`. It takes a plain `a.id AS id`, so this concerns only a key that is computed, that of a full join. The key then gets a hidden name (`ID`, U+001F, `0`) that is dropped from the result like that of a [repeated name](micro-partitions.md). A subquery in `FROM` or a CTE gives the name back in its alias (`(…) q(id, y)`), which leaves its `ORDER BY` and `LIMIT` as they are. Only under an `ORDER BY` of its own, or as a branch of a `UNION BY NAME`, does the query get another SELECT around it; an `ORDER BY` without `LIMIT` has no effect there.
- The engine calls the second `id` of a wildcard `id:1`. In a statement with such a join, a wildcard of a subquery, a CTE or a side of `INTERSECT` or `EXCEPT` that repeats a name is therefore written out, with snowmock's names for the repeats. As elsewhere, using the repeated name itself then fails with `002028`.
- A statement without `USING` or `NATURAL` isn't touched.

The columns of some sources aren't known to `snowmock-sql` (a table function, for one). Such a source can still be joined, but a statement whose meaning depends on its columns fails with `SNOWMOCK-0001` instead of guessing.

### The order of inner joins

The engine takes a tree of inner, comma and cross joins apart and joins the inputs again in an order in which each has an `=` with those before it, where there is one (`eliminate_cross_join`). In DataFusion 56 that lost conditions, and `snowmock-exec` (`join_order.rs`) has its own version of the rule (#361):

- An `ON` with a side over two inputs, as in `a JOIN (c JOIN m ON c.id = m.id) ON a.id = COALESCE(c.id, m.id)`, was dropped when the new order had no step to test it in, and the join returned every combination of rows. Now the join starts from `c` and `m` when that makes the condition a key, and a condition that no join could use is tested in a filter above the tree.
- `=` and `IS NOT DISTINCT FROM` in one tree were both evaluated as the top join has it. Each now keeps its meaning. A hash join treats NULLs one way for all its keys, so beside an `=` the other kind is tested in the join's filter. The engine's `extract_equijoin_predicate` mixed them too, and is wrapped.
- Conditions of a join in parentheses come before those of the join around it, so that they guard it (see [casts](casts.md)).

Which rows a key reads depends on the order, so it matters when a key can fail, as `a.id = COALESCE(b.s::INT, c.x)` can (`guard.rs` decides that, see [casts](casts.md)). Within one tree the order is free, and the rule takes the next input like this:

1. The first one with a key that can't fail (an `=`, or an `IS NOT DISTINCT FROM`). In `FROM d, b JOIN c ON b.id = c.id JOIN a ON a.id = COALESCE(b.s::INT, c.x) WHERE d.id = b.id` that is `d` before `a`, so the conversion reads only rows of `b` that `d` has too. An input that other pairs also connect to the one waiting for its key isn't taken: alone, its key could match far more rows.
2. One that can't get a key any more but is compared by a condition that can't fail, such as `b.day >= p.lo`, if it is written before the input whose key can fail. `e.k + b.id = c.x` is such a condition too, since each side needs one of the tables already joined.
3. The input whose key can fail, still as a hash join. As a filter above a cross join the key would read every combination.
4. The next one as written, as a cross join.

Snowflake returned the rows for each of the forms recorded (2026-12-24): `d` or `p` before a comma, `d` joined before or after the chain, and a key over one table or two.

When no key can fail, the order is the engine's, except where that loses a condition, and that an `IS NOT DISTINCT FROM` in the `WHERE` counts as a key too. The engine has fixes for the lost and mixed conditions after version 56 ([datafusion#27066](https://github.com/apache/datafusion/pull/27066), [datafusion#27222](https://github.com/apache/datafusion/pull/27222)). With them it still joins `a` with every row of `c` in the first example, and takes no care of keys that can fail.

## Differences

- **A conversion in an `ON` can read rows that another join excludes.** Snowflake returns the rows for the first four, and for a key over one table in any order of the tables (recorded 2026-12-24, #361). With text in `b.s` that isn't a number, in a row that `d` excludes, these fail here with `100038`:
  - a key over one table, or over the tables of one outer join (this one isn't recorded), when `a` is joined first: `a JOIN (b JOIN d ON d.bid = b.id) ON a.id = b.s::INT`. The engine computes such a key before it joins `b`. `(b JOIN d …) JOIN a` works. `COALESCE(b.s::INT, c.x)` is such a key when `b.s` is `NOT NULL`, since only `b.s::INT` is left of it;
  - when `d` is joined outside a `WITH` or derived table that has the conversion: `WITH v AS (SELECT b.id FROM b JOIN c … JOIN a ON a.id = COALESCE(b.s::INT, c.x)) SELECT d.id FROM d JOIN v ON v.id = d.id`;
  - when `d` is in a subquery: `… WHERE b.id IN (SELECT id FROM d)`;
  - `b JOIN e ON e.id = b.s::INT` with an empty `e`, when the engine reads `b` first, which it does when it expects `e` to be the larger side;
  - when the excluding table has no key and is written after `a`: `FROM b JOIN c … JOIN a ON a.id = COALESCE(b.s::INT, c.x), p WHERE b.day >= p.lo` (not recorded);
  - when the excluding condition compares `b` with `a` itself by `<` or `>`: `FROM a, b JOIN c … WHERE a.id = COALESCE(b.s::INT, c.x) AND b.day >= a.day` (not recorded). Both belong to the join with `a`, and testing the comparison first would pair every row of `a` with every row of `b`. Versions up to v0.14.8 did that when `a` was written first;
  - for a condition with `<` or `>` over several tables, since the engine copies it to other joins through equal keys (not recorded).
- **Keys that can't fail come first even when they match many rows.** snowmock doesn't know how many. With 300,000 rows in `f` and 2,000 in the other tables, `f JOIN a ON a.id = f.s::INT JOIN z ON z.flag = f.flag WHERE a.x < 2` takes 0.7 s, against 0.02 s with `a` joined first. Comparing with a table before the conversion costs in the same way.
- **Versions up to v0.14.8** returned too many rows for an inner join whose `ON` compares with a value over several joined tables, and wrong rows for some statements with both `=` and `IS NOT DISTINCT FROM` in their joins (#361).
- **Two tables of one name.** Only two tables or CTEs with the same written alias fail with `002027`. Any other pair of sources with one name in such a FROM (`a JOIN a USING (id)`) fails with `SNOWMOCK-0001`; Snowflake's answer isn't recorded.
- **Rejected statements.** `* ILIKE` over such a join (#351), a `RENAME` or `REPLACE` of a missing column, an `EXCLUDE` of a qualified name (`a.x`), a wildcard that names one column twice (`EXCLUDE (x) REPLACE (… AS x)`), lambdas in such a statement, and such a join inside the `ORDER BY` of a set operation or in `LIMIT` fail with `SNOWMOCK-0001`.
- **`ORDER BY` with an expression over a name that is both an output column and the key.** `SELECT a.id … ORDER BY ABS(id)` reads the output column, as in Snowflake. These fail here with `SNOWMOCK-0001`:
  - with `DISTINCT` or `GROUP BY`. Snowflake reads the output column there too: for `a.id` = 5 and other keys -9 and 1, `SELECT DISTINCT a.id … ORDER BY ABS(id)` gives 5, NULL, and so does `GROUP BY a.id` (recorded 2026-12-24);
  - with a later `ON` join that has a column of the key's name (`a JOIN b USING (id) JOIN c ON a.id = c.id`; not recorded);
  - in some window functions, such as `RANK() OVER (ORDER BY ABS(id))`, or `RANK() OVER (ORDER BY id)` over `x + 1 AS id` (not recorded).

  In the first two, giving the output another name (`a.id AS k … ORDER BY ABS(k)`) works.
- **An alias on a join in parentheses** fails with `000989` only in a FROM with a `USING` or `NATURAL` join. Elsewhere it is accepted, but its columns aren't found.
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
