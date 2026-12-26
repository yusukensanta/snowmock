# `LISTAGG`, `MAX_BY`, `MODE` and other aggregates (fidelity L2)

`SUM`, `AVG` and `MEDIAN` are in [arithmetic](arithmetic.md), `ARRAY_AGG` and `OBJECT_AGG` in [semi-structured](semi-structured.md).

## How Snowflake does it

Everything here was recorded on 2026-12-26. Documentation: [aggregate functions](https://docs.snowflake.com/en/sql-reference/functions-aggregation), [window functions](https://docs.snowflake.com/en/sql-reference/functions-window).

- **`LISTAGG(x, d)`** joins the texts of the values that aren't NULL. No values give an empty string, not NULL, and a NULL delimiter counts as an empty one. The delimiter can be an expression of constants, not a column (`001015`). An `ARRAY`, an `OBJECT` or a `BINARY` is refused (`001044`), and a `VARIANT` read as text. The result is `VARCHAR(134217728)`; one that is longer fails with `100078`. With `DISTINCT`, the rows can only be ordered by what is listed or something made of it (`002024`).
- **`COUNT_IF(c)`** is `SUM(IFF(c, 1, 0))`. So it is NULL over no rows, a `NUMBER(13,0)`, and a condition that isn't a boolean fails with an error about `IFF`.
- **`BOOLAND_AGG`, `BOOLOR_AGG` and `BOOLXOR_AGG`** read their argument as `TO_BOOLEAN` does, leave NULLs out, and give NULL for no values. `BOOLXOR_AGG` is true if exactly one value is true, not if an odd number is.
- **`MAX_BY(v, k)` and `MIN_BY`** give the `v` of the row with the best `k`. Rows with a NULL `k` don't count, but `v` can be NULL. Of equal keys the first row counts. With a third argument from 1 to 1000 (else `001046`) the result is an `ARRAY` of the values of the best rows, or NULL for no rows.
- **`MODE(x)`** gives the most frequent value that isn't NULL. Of values that are there as often, it gave the one that came first.
- **`PERCENTILE_DISC(p) WITHIN GROUP (ORDER BY x)`** gives a value that is there: the first, in order, up to which there are at least the share `p` of the values. `x` is a number, or a string that is read as one. `p` is a number literal (`001015`) from 0 to 1 (`100050`).
- **`ARRAY_UNION_AGG(a)`** gives an array with each value as often as the array has it that has it most often. NULLs are left out, JSON `null` too. No arrays give an empty one.
- **In a correlated subquery**, an outer row without a match has NULL for all of them, for `LISTAGG` too.
- **In a window** they work over whole partitions only. An `ORDER BY` in the `OVER`, or a frame that ends at a row, fails with `002303`; `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` is allowed. `COUNT_IF`, a sum, can also be cumulative.

## How snowmock does it

- `snowmock-sql` (`aggregates.rs`) checks what can be seen in the statement: the number of arguments, `DISTINCT`, the frame, and the `WITHIN GROUP` clause. Then it writes the calls for the engine. `COUNT_IF` becomes the `SUM`. The keys of a `WITHIN GROUP` become arguments, after a text that says how they order: `LISTAGG(x, ',') WITHIN GROUP (ORDER BY a DESC, b)` is `snowmock_listagg(x, ',', ' dfal', a, b)`. The engine has no order for the arguments of a window function, so as arguments they work there too.
- `snowmock-exec` (`collecting.rs`) checks and converts the arguments once their types are known (`prepare`), before the pass for semi-structured values.
- One accumulator keeps the rows of a group with their keys as bytes that order like them. `MAX_BY` keeps only the best rows, `MODE` one row and a count for each value. Its state is three lists (values, keys, counts), which the engine merges when it has collected parts of a group apart.
- `ARRAY_UNION_AGG` is in `variant/array_union.rs`.

## Differences

- **Which row is first.** For equal keys in `MAX_BY`, for equal counts in `MODE`, and for a `LISTAGG` without `WITHIN GROUP`, the result depends on the order of the rows. Snowflake promises none, and neither does snowmock: a table with several partitions is read by several threads.
- **Places in messages.** `002303` names the place of the function, not that of the `OVER`. `001044` and the errors of `COUNT_IF` have no place. A column is named as the statement writes it (`N`), where Snowflake adds the table (`AG.N`).
- **`PERCENTILE_DISC`** with more than one argument is `SNOWMOCK-0001` (Snowflake: `001044`), and over a boolean `001010` (Snowflake: an internal error).

## Try it

```sql
select g, listagg(distinct s, ',') within group (order by s) as names, max_by(s, n) as last_name, count_if(n > 1) as many
from values (1, 'a', 1), (1, 'b', 2), (2, 'c', 3) as t(g, s, n)
group by g order by g;
```
