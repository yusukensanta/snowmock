# Common table expressions

Notes on the names of `WITH` queries. The types of a recursive CTE's columns are in [arithmetic](arithmetic.md).

## How Snowflake does it

A recursive CTE ([WITH](https://docs.snowflake.com/en/sql-reference/constructs/with)) reads itself in the part after `UNION ALL`. There its name is a table name like any other (recorded 2026-12-24 and 2026-12-26, #352):

- `r.id` is a column of the reference `FROM r`, also in `JOIN r ON …` and `WHERE`.
- With an alias, `FROM r q`, the column is `q.id`, and `r.id` fails with `000904`.
- A quoted name that isn't upper-case, `WITH RECURSIVE "r" …`, fails with `001100`, `'r' is an invalid Recursive CTE`.

## How snowmock does it

`snowmock-sql` (`query.rs`) finds a recursive CTE by its reading its own name under `WITH RECURSIVE`. The engine registers the rows of the previous step under that name in lower case, so it didn't find `r.id` under `R`. `alias_itself` therefore gives each reference to itself the CTE's name as an alias, unless one is written. The replayed statements are in `crates/service/tests/recorded/ctes.txt`.

## Differences

- A recursive CTE with a quoted name that isn't upper-case runs here; Snowflake fails with `001100`.
- A recursive part that reads a table of the CTE's name by its full name, such as `db.s.r` beside `r`, fails on Snowflake as a second self-reference (recorded 2026-12-26). snowmock refuses it without an alias (`SNOWMOCK-0001`), where the engine would return other rows, and runs it with one.
- A wildcard beside a column of the same name over a recursive CTE, `SELECT r.id, r.* FROM r`, fails with `SNOWMOCK-0001`.

## Try it

```sql
WITH RECURSIVE r(id) AS (
  SELECT 1 UNION ALL SELECT r.id + 1 FROM r WHERE r.id < 3
)
SELECT * FROM r;  -- 1, 2, 3
```
