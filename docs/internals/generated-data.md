# `GENERATOR`, `SEQ4`, `UNIFORM`, `RANDSTR`, `NORMAL` and `ZIPF` (fidelity L2)

## How Snowflake does it

Everything here was recorded on 2026-12-26. Documentation: [`GENERATOR`](https://docs.snowflake.com/en/sql-reference/functions/generator), [data generation functions](https://docs.snowflake.com/en/sql-reference/functions-data-generation).

- **`TABLE(GENERATOR(ROWCOUNT => n))`** gives `n` rows that have no column, so `SELECT *` over it fails (`001080`). `n` is made of constants and operators, not functions (`001015`), and a fraction is cut off. NULL, no `ROWCOUNT`, or an argument without its name give no row. A negative one is `001046`, a string `001007`.
- **`SEQ1`, `SEQ2`, `SEQ4` and `SEQ8`** count, from 0, the rows that their place in the statement sees: `SELECT SEQ4() … WHERE SEQ4() > 2` counts in the `WHERE` over all rows and in the `SELECT` list over those that are left. They are `NUMBER(3,0)`, `(5,0)`, `(10,0)` and `(19,0)`. After the largest number of 1, 2, 4 or 8 bytes they start again, at 0, or at the smallest negative number for `SEQ1(1)`. They work in any query. Snowflake promises no order and no numbers without a gap for large results.
- **`x BETWEEN a AND b`** in the `SELECT` list has one value of `x`. In a `WHERE` it is two conditions: each has a `RANDOM()` or a count of its own, and the second counts the rows that the first leaves. A `VALUES` list takes no `SEQn`, `RANDOM`, `UNIFORM`, `NORMAL`, `ZIPF`, `RANDSTR`, `UUID_STRING` or `UUIDV7`, also with a seed: `002014`, as for the keyword `DEFAULT` in an `INSERT` that stands for one (recorded 2026-12-31). A column that the `INSERT` leaves out gets its value, and `MERGE`, `UPDATE` and `INSERT ALL` take the calls. Up to v0.24.0 only `SEQn` was refused (#1566).
- **`ZIPF(alpha, n, seed)`** draws a rank from 1 to `n` with the weight `rank^-alpha`; with the same seed it is Snowflake's. `alpha` below 0, `n` below 1 or above 16777215 and a NULL of either fail with `100050`, and a NULL seed gives NULL. `alpha` and `n` can come from columns. An `n` that isn't a whole number is `SNOWMOCK-0001`; Snowflake answers it, with a result that isn't a rank (recorded 2026-12-28, #1204).
- **`UNIFORM(a, b, seed)`** gives a number from `a` to `b`. Two exact numbers give an exact one with the places of the finer; it has at least two digits before the point. A `FLOAT`, a string or a `VARIANT` among them gives a `FLOAT`. **`RANDSTR(length, seed)`** gives letters and digits, and **`NORMAL(mean, stddev, seed)`** a `FLOAT`.
- **One seed gives one value**, in every session and on every day. For different values the seed is `RANDOM()` or a `SEQ4()`. A NULL seed gives NULL, and one of more than 64 bits is `100038`.
- **The numbers.** The recorded values are those of a known generator, the linear congruential one of Knuth's MMIX with 64 bits: `x · 6364136223846793005 + 1442695040888963407`. It starts at the seed times `0x9E3779B97F4A7C15`, which is 2^64 divided by the golden ratio. `UNIFORM(0::FLOAT, 1::FLOAT, 1)` is `0.618…`, the first number divided by 2^64. Every recorded value of the three functions follows from it.

## How snowmock does it

- `snowmock-exec` (`generator.rs`) plans `TABLE(GENERATOR(…))` as a scan of a table without columns, whose batches have only a number of rows. `snowmock-sql` (`aggregates.rs`) checks the number of arguments and the `SELECT *`.
- `seeded.rs` has the generator and the functions. `UNIFORM` over whole numbers and `NORMAL` do what the C++ library's distributions do: a range that is a power of two takes the first bits of a number, any other cuts the 2^64 numbers into equal parts and draws again beyond the last one, and `NORMAL` is the polar method.
- Each call of a `SEQn` in a plan gets a counter of its own (`prepare`), so that a CTE that is read twice counts twice. A statement with one runs in one thread, or its numbers would come in another order.

## Differences

- **`GENERATOR(TIMELIMIT => s)`** without a `ROWCOUNT` is `SNOWMOCK-0001`. Snowflake generates rows for that many seconds; up to v0.14.13 snowmock gave none.
- **A `SEQn` in a branch** of a `CASE`, `IFF` or `COALESCE`, or in a side of an `AND` or `OR` after the first, is refused (`SNOWMOCK-0001`). Snowflake counts every row there, also those that another branch or side decides. So are a `SEQn BETWEEN …` as a condition of a `WHERE`, and a `SEQn` in the `INSERT` of a `MERGE`. In a subquery below the conditional it works.
- **`QUALIFY`** with a window function over the alias of a `SEQn` or a `RANDOM()` is refused. The window function in the `SELECT` list or a subquery works.
- **A `RANDSTR`** with more than 2 GiB for one batch of rows is refused.
- **`ZIPF`** doesn't exist in snowmock.
- **Errors.** `001044` has no place in the statement. `NORMAL` with a column for its mean is `001015`, where Snowflake fails with an internal error.
- **The alias of a `SEQn` in a `WHERE`**, as in `SELECT SEQ4() a … WHERE a > 1`, is refused; Snowflake gives the rows whose `a` is above 1. So is one in a window or an aggregate function, as `ROW_NUMBER() OVER (ORDER BY a)`. Any other later item of the `SELECT` list can read it, and so can a query around it.

## Try it

```sql
select seq4() as id, uniform(1, 100, seq4()) as score, randstr(5, seq4()) as name
from table(generator(rowcount => 3));
```
