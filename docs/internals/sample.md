# SAMPLE

Recorded on Snowflake 2026-12-26 (#655) and 2026-12-27 (#767).

## How Snowflake does it

[`SAMPLE` or `TABLESAMPLE`](https://docs.snowflake.com/en/sql-reference/constructs/sample) follows a table, view, subquery or `WITH` query in a `FROM`:

- `(p)` keeps each row with a chance of `p` percent, 0 to 100 (`001817`). `BERNOULLI` or `ROW` say the same, `SYSTEM` or `BLOCK` choose blocks of rows.
- `(n ROWS)` gives `n` rows, or all when there are fewer. `n` is 0 to 1,000,000 (`001817`); a fraction is cut off.
- `SEED (s)` or `REPEATABLE (s)` gives the same rows each time; `s` is a whole number from 0 to 2,147,483,647 (`001007`, `001817`).
- A fixed number of rows takes neither `SYSTEM` or `BLOCK` nor a seed (`002325`). A view, subquery or `WITH` query takes neither either (`002089`).
- The number stands in parentheses. A negative number, `NULL`, a string, an expression or `PERCENT` are syntax errors.
- An alias stands before the clause, not after it.
- A table without an alias is still known by its full name, `schema.table.column`.
- It also follows `TABLE(...)`, as in `TABLE(FLATTEN(...)) f SAMPLE (2 ROWS)`, also with `SYSTEM`. Where the function reads a column of another table, every row comes back, also with `SAMPLE (0)`.

## How snowmock does it

`crates/sql/src/sample.rs` writes the clause as a subquery before the engine's SQL is made: `WHERE uniform(0, 999999999, random()) < p * 10^7`, or `ORDER BY random() LIMIT n`. A seed is the argument of `random`. A sample of a view becomes one of the view's query. A sampled `TABLE(...)` is read as `(SELECT * FROM TABLE(...))`: the two are added to the parser's tokens, so a view keeps the text as typed. Where the sampled table is the only one of the query, `schema.table.column` is written as `table.column` (with `schema.table.*`). The `SAMPLE` of the table that a `DELETE`, `UPDATE` or `MERGE` changes is refused.

## Differences

- The rows, and the number of them for a percentage, aren't Snowflake's, also with a seed.
- `SYSTEM` and `BLOCK` choose rows, not blocks: on a small table Snowflake often gives all rows or none.
- `schema.table.column` of a sampled table is known only where it is the one table of the query: not with a join, a subquery or a set operation that reads another, or the same one again. Nor is a longer name than the table is written with.
- A sample of `TABLE(...)` is read after `FROM`, `JOIN`, `USING` or a comma, not inside further parentheses or after `LATERAL`, and with a size that is a number or a variable.
- A sampled `TABLE(...)` is a subquery here: `SYSTEM`, `BLOCK` or a seed fail with `002089`, `TABLE(GENERATOR(...))`, which has no columns, with `001080`, and a function that reads a column of another table is refused as it is in a subquery.
- A `PIVOT` over `ANY` or a subquery of sampled rows is not supported.
- A `MERGE` that inserts, with a subquery in `ON`, takes no sample in its source.
- A size from `GETVARIABLE` fails on both, on snowmock as `SNOWMOCK-0001` (Snowflake: `001003`). A Snowflake Scripting variable as the size or seed (`:n`) fails on Snowflake with `001817`; snowmock refuses it as a size.
- A `WITH` query with a sample without a seed that is read more than once is `SNOWMOCK-0001`; Snowflake samples it once (recorded 2026-12-26).

## Try it

```sql
create table n (i int);
insert into n select seq4() from table(generator(rowcount => 100));
select count(*) from n sample (10);
select * from n sample (3 rows);
```
