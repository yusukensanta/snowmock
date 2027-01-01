# Joins

Notes on the merged key column of `JOIN … USING (…)` and `NATURAL JOIN`, recorded on Snowflake 2026-12-24 (#350), on the [order of inner joins](#the-order-of-inner-joins) (#361), and on the [names inside a subquery without an alias](#a-subquery-in-from-without-an-alias) (#362).

## How Snowflake does it

A join with `USING` or `NATURAL` merges each key column of the two sides ([JOIN](https://docs.snowflake.com/en/sql-reference/constructs/join)):

- The unqualified name is the first value that isn't NULL over the joined tables, in every clause and in subqueries too. In `a RIGHT JOIN b` it is `b`'s value, and in a chain of full joins it is the first one any table has.
- A qualified name (`a.id`) is that table's own column, NULL where the table has no row.
- `*` gives the keys first, in the order of the `USING` list, and then the other columns table by table. `a.*` gives all of `a`'s columns, the key included.
- The key has the type of the column it is read from: the left one's for inner and left joins, the right one's for right joins. A full join gives the common type (`INT` and `NUMBER(10,2)` give `NUMBER(38,2)`).
- A `NATURAL` join's keys come in the left table's order. In `a JOIN b USING (id) JOIN c USING (x)` `*` gives the last join's key first: `X`, then `ID`.
- A `NATURAL` join without a common column pairs every row of one side with every row of the other. An outer one keeps the rows of its outer side when the other side is empty.
- A qualifier in the list is ignored, even one that names no table (`USING (zz.id)`).
- A column that both sides of a `USING` or `NATURAL` join have, and that is no key of it, means the left side's when unqualified, also in a right or full join and through later joins. `*` and a qualified name see both, and a join that brings another column of that name by `ON` or a comma makes it ambiguous again, as does `USING` it (`002028`; recorded 2026-12-26, `using_shared_columns.txt`, #799).
- A `USING` or `NATURAL` join keeps, of each side that is itself a join, only the first column of each name in `*`, whatever made the repeat: an earlier `USING`, an `ON` or a `CROSS JOIN`, also in parentheses (recorded 2027-01-01, #1678). In `l JOIN r USING (a) JOIN w USING (a)` over `l(a, b)`, `r(a, b)` and `w(a, c)`, `*` is `A, B, C` with `l`'s `B`, and an unqualified `b` means it. `r.*`, `r.b` and `$n` over the `FROM` still see the dropped column. It is no key of a join after that one, so `… JOIN v USING (b)` works there, while the join that drops it still sees both and fails with `002028` for `USING (b)`. The columns that one subquery repeats all stay, and so do those of two items of a comma list.
- A key that one side doesn't have fails with `002004`, one that a side has twice (`a JOIN b ON … JOIN c USING (id)`) with `002028`, and one listed twice with `002025`. `002028` also reports an unqualified key that a later table has too, and an `EXCLUDE`, `REPLACE` or `RENAME` of a name that two tables have. Two tables with one alias fail with `002027`, also when the tables differ. A join in parentheses takes no alias (`000989`).
- In `SELECT a.id … ORDER BY ABS(id)` the `id` is the output column, `a.id`, not the key. The same holds with `DISTINCT` or `GROUP BY a.id`, in `RANK() OVER (ORDER BY id)`, and for a computed output (`-y AS id`). In the SELECT list and in `WHERE`, `id` is the key even beside `-y AS id`.

A subquery in `FROM` needs no alias, and nothing outside it sees its tables (recorded 2026-12-24, #362). With `a(id, x)` and `b(id, y)`:

- In `SELECT id FROM a WHERE EXISTS (SELECT 1 FROM (SELECT id FROM a WHERE id = 1) WHERE id = a.id)` the last `a.id` is the outer row's.
- `SELECT b.y FROM (SELECT * FROM b)` fails with `000904`, `invalid identifier 'B.Y'`.
- `SELECT a.id FROM a, (SELECT id FROM a WHERE id = 1)` reads the first `a`.
- `SELECT id FROM (SELECT id FROM a) ORDER BY a.id` and the full name, `SELECT db.public.b.y FROM (SELECT * FROM b)`, fail with `000904` too.
- A name that such a subquery repeats is ambiguous (`002028`), as in `SELECT id FROM (SELECT * FROM a, b)`: also in `WHERE`, `ORDER BY`, `MAX(id)` and `INSERT … SELECT`, and also when further subqueries of `SELECT *`, `SELECT DISTINCT *`, `SELECT *, 1 AS k` or `SELECT * EXCLUDE x` are in between. `SELECT x` works, and `SELECT *` returns the columns `ID, X, ID, Y`. The same holds with a written alias and in a CTE (#386).
- Two joined subqueries without an alias, as in `a JOIN (SELECT id k FROM b) ON id = k CROSS JOIN (SELECT 5 z)`, fail with `002027`, `duplicate alias 'values'`. The same holds for two such subqueries separated by a comma.
- `EXCLUDE`, `REPLACE` or `RENAME` of a name that the subquery repeats fails with `002028`. `SELECT * EXCLUDE x` over the same subquery works.

Where a name is looked up (recorded 2026-12-24, #362), with `q` for `(SELECT * FROM a, b) q`:

- `ORDER BY id` first looks at the output. A name that it has exactly once is that column, also when a wildcard gives it: `SELECT a.* FROM a, q ORDER BY id` and `SELECT x AS id FROM q ORDER BY id` work. A name that it has twice fails with `002028`, as in `SELECT a.*, b.* FROM a, b ORDER BY id`.
- After an inner `USING` or `NATURAL` join, the right table's own column of a key **is** the left one, with its value and type, in every clause and subquery, in `b.*`, `OBJECT_CONSTRUCT(b.*)` and a later `ON`. Over `INT` and `VARCHAR` keys, `b.id` is the number 1 where `b` stores `'01'` (recorded 2026-12-26, #551, #582; `crates/service/tests/recorded/using_key_types.txt` and `group_keys.txt`). So `SELECT b.id, COUNT(*) FROM a JOIN b USING (id) GROUP BY id` runs. A plain `ON`, a `LEFT`, `RIGHT`, `FULL` or `ASOF` join keep each side's own value. `using.rs` puts the left key in the place of the right column. In a subquery with a table that would take the left key's name, it first gives that table another name (`one_key.rs`). `ROLLUP(a.id, b.id)` over such a key has each row twice, as on Snowflake (#1300).
- `WHERE`, `GROUP BY` and `HAVING` look at `FROM` first: `SELECT a.* FROM a, q GROUP BY id, x` and `SELECT x AS id FROM q WHERE id = 1` fail with `002028`.
- A CTE is known by its name in the query that defines it and in those inside it, and the one furthest out counts ([CTEs](ctes.md)). Two subqueries can each have a `w` of their own.
- A date part without quotes is no name: `DATE_TRUNC(year, d1)`, `DATE_PART(year, d1)`, `DATEADD(day, 1, d1)`, `DATEDIFF(day, d1, d1)`, `LAST_DAY(d1, year)` and `EXTRACT(year FROM d1)` work over a subquery that repeats `year` and `day`. In `TRUNC(d1, year)`, `TIME_SLICE(d1, 1, day)` and `NEXT_DAY(d1, day)` it is one: these fail with `002028` there (recorded 2026-12-25). snowmock doesn't have `DATEADD`, `DATEDIFF` and `LAST_DAY` yet (`002139`).
- The list of an alias names the columns for an option: `SELECT * EXCLUDE a FROM (SELECT 1 a, 2 a) d(a, b)` gives `B` (recorded 2026-12-25).
- A subquery's name that two of its own tables have is ambiguous, whatever the query around it gives: `SELECT a.id FROM a WHERE EXISTS (SELECT 1 FROM b, b t WHERE id = a.id)` fails with `002028` (recorded 2026-12-25).
- A `LATERAL` subquery looks at its own `FROM` first and then at the sources before it. `SELECT k.v FROM q, LATERAL (SELECT MAX(b.y) v FROM b WHERE b.id = q.id) k` fails with `002028`; with `q.x` it works, and so does `b.id = id`, where `id` is `b`'s (recorded 2026-12-25).
- In the `ORDER BY` and `PARTITION BY` of a window in `QUALIFY`, and in `ROLLUP`, `CUBE` and `GROUPING SETS`, a repeated name fails with `002028` too (recorded 2026-12-25).

`UNION [ALL] BY NAME` (recorded 2026-12-26, #548) gives the columns of its left side and then those that only the right side has. A wildcard, its options, a `USING` list and an unqualified name see all of them. A name that one side has twice fails with `002028`, whichever side it is.

## How snowmock does it

The engine keeps the key columns of both sides and reads an unqualified name from the table whose name sorts first, so `using.rs` in `snowmock-sql` rewrites such a statement before the engine sees it. `SqlQuery::render_checked` calls it with the catalog's columns.

- The condition becomes `ON a.id = b.id`. In a chain the left operand is the key merged so far.
- An unqualified key becomes the column it stands for: the left one for inner, left and `ASOF` joins, the right one for right joins, and `COALESCE` of both only for full joins. A plain column keeps [pruning](pruning.md) and join planning as they are with `ON`.
- Wildcards over such a join are written out, with `EXCLUDE`, `REPLACE` and `RENAME` applied to the merged list.
- Names are resolved from the innermost query outwards: a subquery's own column comes before a key of the query around it.
- `ORDER BY a.id` makes the engine add `a.id` to the SELECT list, where it refuses it beside the unqualified key `id`. It takes a plain `a.id AS id`, so this concerns only a computed column: the key of a full join, and one that `REPLACE` gives (see Differences). The key then gets a hidden name (`ID`, U+001F, `0`) that is dropped from the result like that of a [repeated name](micro-partitions.md). A subquery in `FROM` or a CTE gives the name back in its alias (`(…) q(id, y)`), which leaves its `ORDER BY` and `LIMIT` as they are. Only under an `ORDER BY` of its own, or as a branch of a `UNION BY NAME`, does the query get another SELECT around it; an `ORDER BY` without `LIMIT` has no effect there.
- The engine calls the second `id` of a wildcard `id:1`. In a statement with such a join, a wildcard of a subquery, a CTE or a side of `INTERSECT` or `EXCEPT` that repeats a name is therefore written out, with snowmock's names for the repeats. As elsewhere, using the repeated name itself then fails with `002028`.
- A statement without `USING` or `NATURAL`, and without an option in a wildcard, isn't touched.

The columns of some sources aren't known to `snowmock-sql` (a table function, for one). Such a source can still be joined, but a statement whose meaning depends on its columns fails with `SNOWMOCK-0001` instead of guessing.

### `ASOF JOIN` of `FLOAT`s

Keys compare as `FLOAT`s do elsewhere: `NaN` matches `NaN`, `-0` matches `0` and NULL matches nothing. A `NUMBER` beside a `FLOAT` is compared as a `FLOAT`, in `ON` and in `MATCH_CONDITION`, so 2^53+1 matches 2^53 (recorded 2026-12-30). `coerce.rs` casts them, and as the engine takes no `FLOAT` as a key, `nan.rs` gives it each key's bits (#1300). Up to v0.23.0 a `FLOAT` key was `SNOWMOCK-0001`, and a `NUMBER` column beside a `FLOAT` one was compared as a `NUMBER(38,15)`: it missed such a match and failed on `NaN` with `100046`.

### `VALUES` behind a comma

`FROM t, VALUES (1), (2)` is a join with the two rows, without parentheses around them, as in `FROM VALUES …` and `JOIN VALUES …`. The parser reads `VALUES` behind a comma as a reserved word and ends the list, so `from_values.rs` puts the rows in parentheses in the tokens; the text of the statement stays as typed. A comma and a table can follow only where the rows have an alias: without one Snowflake has a syntax error, and so does snowmock (recorded 2026-12-30, #1460).

### `TABLE <name>`

`TABLE t` is a query: it answers as `SELECT * FROM t`, with the same columns and types, alone or wherever a query stands (parentheses, `WITH`, set operations, a view, `CREATE TABLE … AS`, `INSERT`, `RESULTSET`, the pipe operator). `ORDER BY`, `LIMIT` and a set operator can follow the name; `WHERE`, an alias and `SAMPLE` are syntax errors (recorded 2026-12-30, #1464). The parser reads it in few places, with names of at most two parts, so `table_query.rs` writes `SELECT * FROM` in the tokens; the text of the statement stays as typed, also in `GET_DDL`.

### `DIRECTED JOIN`

`DIRECTED` asks Snowflake to join the tables in the order written, and changes no answer. It stands between `INNER`, `LEFT`, `RIGHT` or `FULL [OUTER]`, or `CROSS`, and `JOIN`, also behind `NATURAL`. A bare `DIRECTED JOIN`, `NATURAL DIRECTED JOIN`, `ASOF DIRECTED JOIN` and `DIRECTED` before the join type are syntax errors, and `FROM t directed JOIN u` names `t` `directed` (recorded 2026-12-30, #1462). `directed_join.rs` takes the word out of the tokens; the text of the statement stays as typed.

### The order of inner joins

The engine takes a tree of inner, comma and cross joins apart and joins the inputs again (`eliminate_cross_join`): always the first one left that has an `=` with those before it, or else the first one left. Up to DataFusion 56.0.0 that lost conditions, and `snowmock-exec` (`join_order.rs`) has its own version of the rule (#361):

- **A tree whose conditions all fit the engine's order gets the engine's joins.** Up to 56.0.0 the engine evaluated `=` and `IS NOT DISTINCT FROM` in one tree both as the top join has it, which snowmock corrects. Its filters can differ from those of 56.1.0: two filters for one, the conditions of the joins in the order of 56.0.0, and the pair of the other kind in the join's filter rather than above the tree. A hash join treats NULLs one way for all its keys, so beside an `=` the other kind is tested in the join's filter. `extract_equijoin_predicate` mixed them too, and is wrapped.
- **Any other tree gets a new order.** In `a JOIN (c JOIN m ON c.id = m.id) ON a.id = COALESCE(c.id, m.id)` the engine joins `a` with `c` first. No later step can then use the outer `ON`, which was dropped up to 56.0.0: the join returned every combination of rows. The new order is the one with the fewest cross joins, then with the most conditions as keys: here `c`, `m`, `a`. Keys that can fail, such as `b.s::INT` (`guard.rs` decides that, see [casts](casts.md)), come after those that can't. A condition that still has no join is tested in a filter above the tree.
- **The engine's order stays where it has far fewer rows between the joins** (#374). The lost condition is then tested in the filter. In `s JOIN (b JOIN a ON b.region = a.region) ON s.b = b.id AND s.amt = b.p + a.p` with ten rows in `s` and five regions, the new order joined all of `b` and `a` by the region first: 20 million rows for tables of 10,000. The rows are estimated from the catalog's row counts and, for keys that are columns of whole numbers, from their smallest and largest values: a key with a range of five has at most five values. The engine's order needs as few cross joins as the new one, a known range for each of its keys before the last join, and at most a tenth of the rows. No condition of the joins or of the `WHERE` may be one that can fail, as the engine's order could evaluate it on rows that another join excludes. Otherwise the new order is taken, also if an input isn't one table with its filters and renamed columns.

- **In a small tree, a key that can fail comes after more of the other joins** (#366). In `a JOIN b ON a.id = b.s::INT JOIN d ON d.bid = b.id` the engine converts the text of every `b` first. Here `d` is joined before, and the conversion reads only the rows that are left. The new order must not need more cross joins, and it must compute each such key after all the joins that come before it in the engine's order, and one of them after more. A key that can fail moves only if the other side of its join is one table with rows that no filter and no key of another kind reads. With nothing on that side the engine may convert no text, and the statement works in the engine's order. No condition that can fail and is tested above the joins may become a key, and none may stand in an `ON` without being one. The tree is small if each input is one table, with its filters and renamed columns, there are at most 20, and the product of the row counts is at most 1,000,000: then no order can take long, whatever values the keys have. Other trees keep the engine's order.

Snowflake promises no order. Recorded 2026-12-27 for `b.s` with one text that is no number, in a row that `d` excludes: with a `d` of one row the statement works in each order that was tried, also with 1,000 rows in `a` and `b`. With 100,000 rows in `d` it fails with `100038` in each, also with `d` written first. Over `VALUES` lists it fails too.

DataFusion 56.1.0 has the fix for the lost and mixed conditions of this rule ([datafusion#27066](https://github.com/apache/datafusion/pull/27066)): it tests a condition that fits no join in a filter above the tree. It still joins `a` with every row of `c` in the example, so the rule of `snowmock-exec` stays. The conditions of the joins are tested in the order of 56.0.0, as that order can decide which of them fails first. A join whose keys take NULLs as equal is still kept from `extract_equijoin_predicate` until [datafusion#27222](https://github.com/apache/datafusion/pull/27222) is released.

### Options of a wildcard

Recorded on 2026-12-25 and replayed (`crates/service/tests/recorded/select_star.txt`):

- `ILIKE` compares names in any case; a backslash takes `%` and `_` for themselves. It can be followed by `REPLACE` or `RENAME`, not by `EXCLUDE`.
- `EXCLUDE`, `ILIKE`, `REPLACE` and `RENAME` apply in this order. A name that isn't among the columns left is `001431`, also in an `EXCLUDE`; one given twice in a `REPLACE` is `002025`.
- `REPLACE` keeps the column's place and name. `WHERE` reads the old value, `ORDER BY` the new one.
- A SELECT list left without columns is `001080`. `SELECT * EXCLUDE (id, x), 1 AS one` works.

The engine ignores an `ILIKE` and a `REPLACE` of a name it doesn't find. So `using.rs` in `snowmock-sql`, which knows the columns of a FROM, writes out a SELECT list with one of them.

### Keys of a subquery that is joined

The engine notes which columns of a plan determine others, and leaves out what it takes to be done already. The only such keys in snowmock are those of a `GROUP BY` or `DISTINCT` in a subquery. In DataFusion 56 a grouping over a join takes a key of one joined subquery for a key of the whole result. Over `(SELECT DISTINCT a.x, t.id i3 FROM a, (SELECT DISTINCT id FROM b) t) q` it left out `SELECT DISTINCT i3`, the second key of `ORDER BY i3, x` and the repeated rows of a `LEFT JOIN` on `i3`, and `OVER (ORDER BY i3)` had no ties (#388). `unique_keys.rs` in `snowmock-exec` therefore hides these keys from the engine's planner and from the rules that read them. The plan can keep a step it doesn't need. The answers were recorded on Snowflake on 2026-12-25 and are replayed (`crates/service/tests/recorded/unique_keys.txt`).

A `HAVING` with `RANDOM()` keeps or drops whole groups (recorded 2026-12-25). The engine tested it for each row below the grouping, so counts and sums were too small; `grand_totals.rs` keeps volatile conditions above it (#336).

### A limit above a window function or a grouping

Two rules of the engine let the limit of an `ORDER BY … LIMIT` take away rows that something below the sort needs (#533). `limits.rs` in `snowmock-exec` changes both; the answers were recorded on Snowflake on 2026-12-26 and are replayed (`crates/service/tests/recorded/limits.txt`).

- A grouping that returns its keys, or one `MIN` or `MAX`, forgets the groups that the limit drops. The engine looked for that grouping also below a window function, so `COUNT(*) OVER ()` over a `UNION` was too small, and it followed the sort's column by its name, so `SELECT -id AS id FROM (SELECT DISTINCT id FROM t) ORDER BY id LIMIT 1` kept the first `id`. snowmock's own rule follows the column by its position and stops at anything that doesn't pass on the rows as they are.
- When the rows are sorted already, as after a subquery with `ORDER BY … LIMIT` or a window function, the engine leaves out the outer sort and merges the partitions in order. It gave that merge the outer limit, even below a `WHERE`, a grouping and another window function. snowmock looks for such a merge in the result of that rule and, if there is one, has it planned again with the limit as an operator of its own, which the engine moves down only as far as it may.
- A grouping that forgets groups takes memory for as many as the limit says, about 200 bytes each in every partition, before it reads a row. `LIMIT 100000000` over two rows ended the server (#1302). It is therefore told of a limit and offset of up to 10,000 together; above that it keeps every group and the sort applies the limit. The rows are the same, except which of the groups with one `MIN` or `MAX` are first.

### An alias of the SELECT list

`SELECT id + 1 AS p, p * 2 AS q FROM t WHERE q > 4` works in Snowflake. The engine knows such an alias in `GROUP BY`, `HAVING`, `QUALIFY` and `ORDER BY`. For `WHERE`, the `ON` of a join and the later items of the list, `aliases.rs` in `snowmock-sql` writes the expression in the place of the alias (#544). The rules were recorded on 2026-12-26 and are replayed (`crates/service/tests/recorded/select_aliases.txt`):

- A column of the `FROM` wins over an alias of its name, in every clause. In `SELECT id + 1 AS id, id * 10 AS q` the second `id` is the column.
- An item sees the aliases before it, `WHERE` and `ON` see all. An alias that is given twice fails with `002028` where it is read, and the item `k` in `SELECT id AS k, k` counts as one more.
- A query inside sees none of them (`000904`). Its own aliases come before the columns of the query around it.
- `day` in `DATE_TRUNC(day, x)` and the parameter of a lambda are no aliases.
- A view reads them anew each time: if its table gets a column with the name of an alias, the view means the column from then on (`crates/service/tests/recorded/view_aliases.txt`).
- An alias of an aggregate function is `000990` in `WHERE` and `002083` in `ON`; one of a window function is `002063` in both. One of a subquery is `000993` in `ON`.

### A subquery in FROM without an alias

The engine hides the tables of a subquery only behind an alias. Without one it read `a.id` above from the inner `a`. So `unnamed.rs` in `snowmock-sql` gives each such subquery an alias, U+001F and `q1`, `q2` and so on. This happens after the other rewriting, so none of that takes it for a written alias, and it is taken out of the engine's error messages. `(a JOIN b)` in parentheses is a join and keeps its names.

Under an alias the engine calls the second `id` of a wildcard `id:1`. A wildcard that repeats a name, as in `(SELECT * FROM a, b)`, is therefore written out first, with snowmock's names for the repeats, and the same is done under a written alias and in a CTE. Where that isn't possible, because the columns aren't known or the wildcard has a `RENAME`, a subquery without an alias gets none if a name could repeat.

The `002028` check is in `ambiguous.rs`. It runs last, on the query as the engine gets it, and walks that query once, from the inside out. Each query gives the names of its columns, and which of them repeat, to the query that reads it, so a repeat is found at any depth and each subquery is resolved only once. A name is looked up in the scopes around it, innermost first, and a CTE by the `WITH` that is nearest. The rewriting before the check keeps CTEs by scope in the same way (`ctes.rs`). All of this runs on the statement's thread, and what is written out has a [limit](statement-limits.md).

The engine can't move a correlated condition out through an alias that hides the column it needs, as in `LATERAL (SELECT k FROM (SELECT MAX(y) k FROM b WHERE b.id = a.id))`. `hidden_aliases.rs` in `snowmock-exec` therefore turns a hidden alias above such a condition into a projection with the same column names, to which the engine can add the column. In a `LATERAL` it does so for a written alias and the name of a `WITH` query too (#616, `lateral_correlated_from.txt`); elsewhere those stay, because the engine runs some queries with them that it refuses without.

### LATERAL over an aggregate with a HAVING

An aggregate without `GROUP BY` gives a row for every outer row, so `LATERAL (SELECT COUNT(*) c FROM u WHERE u.id = t.id)` keeps them all, with 0 where nothing matches. A `HAVING` then takes outer rows away, unlike in a scalar subquery ([casts](casts.md)), where the value over no rows takes the place (recorded 2026-12-25, replayed by `crates/service/tests/recorded/lateral_having.txt`). The engine kept those rows with `NULL`s. `lateral_having.rs` in `snowmock-exec` therefore leaves only the aggregate in the `LATERAL`, and moves the `HAVING` and the SELECT list above the join (#475). As on Snowflake, `002031` refuses `IN` or `EXISTS` in the `HAVING`, a subquery that reads the aggregate, and a `HAVING` that reads a query further out.

### `NOT` over `= ANY` and `IN` of a subquery

In a condition, a `NOT` over `x op ANY (SELECT …)` or `x IN (SELECT …)`, also with `AND` and `OR` between them, keeps every row for which the comparison isn't `TRUE` (recorded 2026-12-30, `negated_any.txt`, #1438). So `NOT (v = ANY (…))` is the `NOT EXISTS` of the matching rows, and keeps a `NULL` `v` and every row beside a `NULL` in the set, where `v NOT IN (…)` keeps neither. A condition is that of a `WHERE`, `HAVING`, `QUALIFY` or `JOIN … ON`, and of each `CASE WHEN` and `IFF` wherever it is, also in a SELECT list (#1450). `ALL`, `NOT IN`, a value (of a SELECT list or a `CASE` result) and a comparison inside `(x = ANY …) IS NULL`, `= TRUE` or `coalesce` have the three values of SQL, and so does a left side that is a constant `NULL`.

A subquery that can give only one row whatever the tables hold, and reads nothing of the outer row, is compared like a value and keeps the unknown answer: an aggregate without `GROUP BY`, a `SELECT` without `FROM`, a one-row `VALUES`. A table of one row, a `GROUP BY` with one group and a `LIMIT 1` don't count.

### A tuple `NOT IN` a subquery

In a condition (`WHERE`, `HAVING`, `QUALIFY`, the `ON` of an inner join, also of `UPDATE` and `DELETE`), `(a, b) NOT IN (query)` over a query that reads nothing of the outer row keeps a row only if the query gives no row, or if no part of the row and no part of any row of the query is `NULL` and none matches (recorded 2026-12-30, `not_in_nulls.txt`, #1448). Standard SQL compares part by part and keeps `(NULL, 2) NOT IN ((1, 1))`, and so does Snowflake where the query is correlated. `not_in.rs` adds a `NOT IN` for each side that can hold a `NULL`. In a SELECT list the answer is the standard's.

### `ALL` over a correlated aggregate

An aggregate without `GROUP BY` has one row whatever the outer row is, a `NULL` over no rows, so `x op ALL (SELECT MAX(…) … WHERE b.g = a.g)` is `x op (SELECT MAX(…) …)` and is run as that (`all_of_one.rs`; `MAX`, `MIN`, `SUM`, `AVG` and `COUNT_IF`, recorded 2026-12-30, `all_correlated.txt`, #1424). The engine's `EXISTS` for `ALL` groups the aggregate by the outer row and lost that row.

### Subqueries in `ON`

Recorded on 2026-12-26 (#332), replayed by `crates/service/tests/recorded/subquery_joins.txt`:

- An inner join takes `EXISTS`, `IN` and scalar subqueries in its `ON`, also correlated ones.
- In a left or right join, a subquery condition that reads one side works as a filter on that side, also on the side whose rows are kept, which loses rows: with `a` = 1, 2 and no match for 2, `a LEFT JOIN b ON a.id = b.id AND a.id IN (SELECT 2)` gives only `2, NULL`. `NOT IN` doesn't: it keeps them (recorded 2026-12-27).
- A later join's `IN` over a column that an earlier outer join can leave NULL is `002031`.
- A full join takes a correlated scalar subquery, and `002031` refuses a correlated `EXISTS` and an `IN` there, as it refuses a correlated `EXISTS` over both sides of a left or right join.

In a left or right join `on_subqueries.rs` moves the condition onto the input that it reads, which is what Snowflake does there.

The engine runs `EXISTS`, and a correlated `IN` or scalar subquery over both sides, only in a filter. For an inner join `snowmock-exec` (`on_subqueries.rs`) moves such a condition into one, which keeps the same rows: on the input whose columns it reads, so that it drops rows before the join and the joins can still be reordered, or above the join when it reads both sides.

## Differences

- In the `MATCH_CONDITION` of an `ASOF` join Snowflake sorts `-0` below `0`, so `-0 >= 0` finds nothing there (recorded 2026-12-30). snowmock can take another row there.
- **`NULL op ALL (…)` over constants** is `FALSE` on Snowflake, and here when the set is a column of a `VALUES` of two or more literals, none `NULL` (recorded 2026-12-30, #1449), so a `NOT` over it keeps the row. A set that is computed, filtered or joined by `UNION` stays unknown here, where Snowflake can fold it to `FALSE` too.
- **A `CASE` or `IFF` whose condition is always true** is dropped by Snowflake, also where only the statistics of a table show it, and its result is then read as the condition around it: `WHERE IFF(k > 0, NOT (v = ANY (…)), FALSE)` keeps the unknown rows when every `k` is above 0, and doesn't for `k > 1`. snowmock keeps the `CASE`, whose result is a value, so it drops them in both (recorded 2026-12-30, #1450).
- **The same over a left side that Snowflake knows to be `NULL` from the data,** such as `IFF(k > 0, NULL, v)` where every `k` is positive, matches no row on Snowflake and every row here.
- **`NOT` over `= ANY` or `IN` of a subquery** in a `WHERE`: versions up to v0.22.0 answered as `NOT IN`, without the rows where the comparison is unknown, and `DELETE` and `UPDATE` with such a condition left those rows (#1438).
- **`ALL` over a correlated `COUNT`, another aggregate than those above (`MEDIAN`, `STDDEV`, …), or more than a column or a cast of one** (`MAX(n) + 1`, `COALESCE(SUM(n), 0)`), still reads no matching rows as an empty set, so the condition is true. Snowflake does that for `g <= ALL (SELECT COUNT(*) …)` but compares with the value over no rows for `n = ALL (…)` and `MAX(n) + 1` (recorded 2026-12-30, #1424). Versions up to v0.22.0 read it so for `MAX`, `MIN`, `SUM` and `AVG` too.
- **A row count of `LIMIT`, `OFFSET`, `FETCH` or `TOP` above 2^62 - 1** (`4611686018427387903`) fails with `002010`, or `002011` for an offset, as on Snowflake (recorded 2026-12-30, #1310). A bound value or a variable is named in the error (`?`, `:1`, `$V`, `:n`), not shown. Snowflake reports an unknown name of the same statement first; snowmock reports the row count. Versions up to v0.21.0 ran these statements, and `CREATE VIEW` took them; a view, SQL function, procedure or task that such a version stored fails when it is read, called or run. Snowflake has a `+`, a quoted or a `$$` count of this size as a syntax error; snowmock runs a `+` count and reports the others as too large.
- **`EXISTS` and `IN` that read the outer row** fail with `002031`, as on Snowflake, when a `LIMIT`, `TOP` or `FETCH` is over those rows, and an `EXISTS` also with a filter on the result of a window function over those rows (`QUALIFY`, or a `WHERE` over a derived table) or an aggregate without `GROUP BY` and `HAVING` (recorded 2026-12-27, #846; up to v0.14.13 they ran or failed with `SNOWMOCK-0001`). An `ORDER BY` is dropped, and a `UNION` asks each of its queries (`set_subqueries.rs`, #1021; rows recorded 2026-12-27). As on Snowflake, `002031` refuses a `UNION` in which an `EXISTS` has a bare aggregate, or a query reads all rows of its table and nothing of the outer row. In a SELECT list, `x IN (… UNION …)` with a `NULL` in the set and no match is `NULL` here and `FALSE` on Snowflake, and Snowflake fails a `NOT IN` of this kind with an internal error. Not recorded, and run here: `QUALIFY` in an `IN`, and a filter on a window function's result after a join, another filter or a `DISTINCT` over it.
- **`NOT IN` over a query** is refused by Snowflake (`002031`) in a SELECT list, and in a `WHERE` beside an `OR`, when a column it compares holds a `NULL`, and runs when none does (recorded 2026-12-27 on one table, before and after a `NULL` was added). The refusal depends on the rows, so snowmock runs it, with the result of standard SQL, and a tuple in a condition by the rule above (up to v0.23.0 by the standard's too). A tuple whose value holds a subquery keeps the standard's answer for a `NULL` in that value, as Snowflake does for a correlated one. So does one in the `ON` of an outer join (not recorded). `IN` and `EXISTS` in a SELECT list run on Snowflake, unlike what #846 first said.
- **Still not supported in the `ON` of an outer join** (`SNOWMOCK-0001`): `NOT IN` over the side whose rows are kept, a subquery that is part of a larger condition such as an `OR`, a correlated `IN` or scalar subquery over both sides, and a correlated subquery in a full join that Snowflake takes.

- **Versions up to v0.14.11** let names outside a subquery without an alias read the tables inside it (#362). A correlated condition could compare the inner table with itself and return wrong rows, `SELECT b.y FROM (SELECT * FROM b)` worked, and the same table beside such a subquery failed with `000013`.
- **`UNION … BY NAME`**: versions up to v0.14.13 listed only the columns of its left side. `SELECT *` over a join with `USING` or `NATURAL`, and with `REPLACE` or `ILIKE`, lost the others without an error (#548). In a recursive `WITH` it fails with `001100`, as on Snowflake (recorded 2026-12-26).
- **An alias of a function like `RANDOM()`, or of a sequence's next value,** can't be read in `WHERE`, `ON` or a later item (`SNOWMOCK-0001`). Snowflake computes it once for a row (recorded 2026-12-26), which an expression written twice doesn't. Aliases that read each other in a chain of more than about 80 are refused too, as planning them would take very long.
- **In the SELECT of a `COPY INTO <table>`** an alias can't be read (`000904`). What Snowflake does isn't recorded.
- **Over a source whose columns aren't known,** such as a table function other than `FLATTEN`, an alias isn't replaced and fails with `000904`. `HAVING` over an alias with `GROUP BY ALL` fails with `000979`. A window function over the alias of another, and an aggregate over that of another, fail with `SNOWMOCK-0001` instead of `002062` and `002082` (recorded 2026-12-26).
- **Two joined subqueries without an alias** work; Snowflake fails with `002027` (see above).
- **A correlated condition below an alias** can still fail with `000904` when the alias hides its column and the subquery under it isn't all of the `FROM` of a `LATERAL`'s query, or a column is named with the alias (`SELECT q.k FROM (…) q`).
- **A `LATERAL` over an aggregate with a `HAVING`** fails with `SNOWMOCK-0001` with `SELECT DISTINCT` and with a comparison other than `=`, and so does `LEFT JOIN LATERAL` without an `ON`; Snowflake runs these. `LEFT JOIN LATERAL … ON TRUE` fails on Snowflake with an internal error (recorded 2026-12-25); here it runs, except with a `HAVING` that is true over no rows, which is `SNOWMOCK-0001`.
- **Some repeated names that a `LATERAL` reads** are still found without an error, where Snowflake fails with `002028` (recorded 2026-12-25): the key of a `USING` or `NATURAL` join before it, as in `a JOIN b USING (id), LATERAL (SELECT MAX(z) v FROM c WHERE z = id)`, and a name read one subquery further in, as in `LATERAL (SELECT v FROM (SELECT MAX(z) v FROM c WHERE z = id))`. A qualified key (`a.id`) works in both.
- **A wildcard with `ILIKE` or `REPLACE` over columns that aren't known**, but not those of `FLATTEN`, `SPLIT_TO_TABLE`, `RESULT_SCAN` or a SQL table function, fails with `SNOWMOCK-0001`, and so do `COUNT(* ILIKE …)` and `COUNT(* EXCLUDE …)`, which Snowflake counts (recorded 2026-12-25). `SELECT * REPLACE (-id AS id) FROM a ORDER BY a.id` fails with `SNOWMOCK-0001`, as `SELECT -id AS id FROM a ORDER BY a.id` does; it runs on Snowflake (recorded 2026-12-25). Versions up to v0.14.13 ignored an `ILIKE`, and a `REPLACE` of an unquoted lower-case name (#351), and read the first `id` in `SELECT id FROM (SELECT * REPLACE (0 AS "X") FROM a, b) q` (#386).
- **A correlated scalar subquery inside an aggregate or a `GROUP BY` key** is computed for each row in a `SELECT` list below the aggregate (#1076, recorded 2026-12-28; up to v0.20.0 it was `SNOWMOCK-0001`). Snowflake refuses one in an aggregate of a `HAVING` (`[Y.ID] is not a valid group by expression`), which runs here. One in `WITHIN GROUP (ORDER BY …)` fails on both. Two different ones whose first columns have one name, as `max((SELECT MAX(a.id) … = y.id))` and `max((SELECT MAX(a.id) … = y.q))`, still fail.
- **A reference to the outer row from two subqueries further in** fails with `002031`, as on Snowflake (recorded 2026-12-26). So does a subquery that the engine makes no join of, such as one with a correlated condition below an outer join. Versions up to v0.14.11 ran some of these when a table inside a subquery without an alias had the same name.

- **A conversion in an `ON` can read rows that another join excludes.** With text in `b.s` that isn't a number, in a row that `d` excludes, these fail here with `100038`. Snowflake returns the rows for the `WITH`, the `IN` subquery and the empty `e`, with small tables (recorded 2026-12-24, #361):
  - in a tree that isn't small, or where the key's other side may be empty or is more than one table, when the excluding table is written after the conversion (Snowflake fails there too with 100,000 rows in `d`), or when an input is a subquery that is more than one table;
  - when a `LEFT JOIN` stands between them, or the excluding join has no `=`, or has a key that can fail itself, as in `b JOIN d ON d.bid = b.id AND d.k = b.s::INT + 4 JOIN a ON a.id = b.s::INT` (not recorded);
  - when `d` is joined outside a `WITH` or derived table that has the conversion: `WITH v AS (SELECT b.id FROM b JOIN c … JOIN a ON a.id = COALESCE(b.s::INT, c.x)) SELECT d.id FROM d JOIN v ON v.id = d.id`;
  - when `d` is in a subquery: `… WHERE b.id IN (SELECT id FROM d)`;
  - `b JOIN e ON e.id = b.s::INT` with an empty `e`, when the engine reads `b` first, which it does when it expects `e` to be the larger side;
  - for a condition with `<` or `>` over several tables, since the engine copies it to other joins through equal keys (not recorded).
- **Versions up to v0.14.8** returned too many rows for an inner join whose `ON` compares with a value over several joined tables, and wrong rows for some statements with both `=` and `IS NOT DISTINCT FROM` in their joins (#361).
- **Two sources of one name** in one `FROM` fail with `002027`, as on Snowflake, before the join is looked at (`source_names.rs`, recorded 2026-12-26). The name is the alias, or the last part of a table's name. Not checked: table functions and `FLATTEN` without an alias (Snowflake's answer for two of them isn't recorded), and the name of a `PIVOT` or `UNPIVOT` without one.
- **Rejected statements.** An `EXCLUDE` of a qualified name (`a.x`), lambdas in such a statement or beside a wildcard with options, and such a join inside the `ORDER BY` of a set operation or in `LIMIT` fail with `SNOWMOCK-0001`.
- **`ORDER BY` with an expression over a name that is both an output column and the key.** `SELECT a.id … ORDER BY ABS(id)` reads the output column, as in Snowflake. These fail here with `SNOWMOCK-0001`:
  - with `DISTINCT` or `GROUP BY`. Snowflake reads the output column there too: for `a.id` = 5 and other keys -9 and 1, `SELECT DISTINCT a.id … ORDER BY ABS(id)` gives 5, NULL, and so does `GROUP BY a.id` (recorded 2026-12-24);
  - with a later `ON` join that has a column of the key's name (`a JOIN b USING (id) JOIN c ON a.id = c.id`; not recorded);
  - in some window functions, such as `RANK() OVER (ORDER BY ABS(id))`, or `RANK() OVER (ORDER BY id)` over `x + 1 AS id` (not recorded).

  In the first two, giving the output another name (`a.id AS k … ORDER BY ABS(k)`) works.
- **An alias on a join in parentheses** fails with `000989` only in a FROM with a `USING` or `NATURAL` join. Elsewhere it is accepted, but its columns aren't found.
- **`HAVING` over an alias named like the key.** `SELECT MAX(x) AS id FROM a JOIN b USING (id) HAVING id > 1` fails with `000979` as on Snowflake, but names the key `A.ID`, where Snowflake has `SYS_VW.ID` (recorded 2026-12-26). In `WHERE`, `GROUP BY`, `HAVING` and `QUALIFY` snowmock takes the key before such an alias, and in `ORDER BY` the alias; other statements of this kind aren't recorded.

- **A right key in a subquery** that has a table which could take the left one's name gives that table an alias of its own. Which table a column is of is worked out as Snowflake scopes names (`one_key.rs`). `f(b.*)` over a `b` whose columns aren't known fails with `SNOWMOCK-0001`.
- **Some `LATERAL`s that read the outer row in a subquery of their `FROM` or in a CTE** still fail with an error, never with other rows: a comparison other than `=` (`c.z > a.x`), `OR`, `UNION ALL` or `ORDER BY … LIMIT` there, `GROUP BY`, `DISTINCT` or a window above an aggregate of it, and `LEFT JOIN LATERAL` without `ON` over one (`SNOWMOCK-0001`); such a subquery joined to another source on no key of its own, or such a CTE read by a subquery of an expression (`000904`); and such a CTE read twice without its key column (`002031`). So do an outer column in the SELECT list of such a subquery, one on the nullable side of an outer join inside the `LATERAL` (`SNOWMOCK-0001`), and a correlated subquery further in that reads the outer row (`000904`). Snowflake runs the comparison by `>` and the `LEFT JOIN LATERAL` (recorded 2026-12-27); the others aren't recorded.

## Try it

```sql
CREATE TABLE a (id INT, x INT);
CREATE TABLE b (id INT, y INT);
INSERT INTO a VALUES (1, 10), (2, 20);
INSERT INTO b VALUES (2, 200), (3, 300);
SELECT id, a.id, b.id FROM a FULL JOIN b USING (id) ORDER BY id;  -- 1 1 NULL, 2 2 2, 3 NULL 3
SELECT * FROM a RIGHT JOIN b USING (id) ORDER BY id;              -- ID X Y: 2 20 200, 3 NULL 300
```
