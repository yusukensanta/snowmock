# `LISTAGG`, `MAX_BY`, `MODE` and other aggregates and window functions (fidelity L2)

`SUM`, `AVG` and `MEDIAN` are in [arithmetic](arithmetic.md), `ARRAY_AGG` and `OBJECT_AGG` in [semi-structured](semi-structured.md).

## How Snowflake does it

Everything here was recorded on 2026-12-26. Documentation: [aggregate functions](https://docs.snowflake.com/en/sql-reference/functions-aggregation), [window functions](https://docs.snowflake.com/en/sql-reference/functions-window).

- **`LISTAGG(x, d)`** joins the texts of the values that aren't NULL. No values give an empty string, not NULL, and a NULL delimiter counts as an empty one. The delimiter can be an expression of constants, not a column (`001015`). An `ARRAY`, an `OBJECT` or a `BINARY` is refused (`001044`), and a `VARIANT` read as text. The result is `VARCHAR(134217728)`; one that is longer fails with `100078`. With `DISTINCT`, the rows can only be ordered by what is listed or something made of it (`002024`).
- **`COUNT_IF(c)`** is `SUM(IFF(c, 1, 0))`. So it is NULL over no rows, a `NUMBER(13,0)`, and a condition that isn't a boolean fails with an error about `IFF`.
- **`BOOLAND_AGG`, `BOOLOR_AGG` and `BOOLXOR_AGG`** read their argument as `TO_BOOLEAN` does, leave NULLs out, and give NULL for no values. `BOOLXOR_AGG` is true if exactly one value is true, not if an odd number is.
- **`MAX_BY(v, k)` and `MIN_BY`** give the `v` of the row with the best `k`. Rows with a NULL `k` don't count, but `v` can be NULL. Of equal keys the first row counts. With a third argument from 1 to 1000 (else `001046`; anything but a literal is `001015`) the result is an `ARRAY` of the values of the best rows, or NULL for no rows.
- **`MODE(x)`** gives the most frequent value that isn't NULL. Of values that are there as often, it gave the one that came first.
- **`PERCENTILE_DISC(p) WITHIN GROUP (ORDER BY x)`** gives a value that is there: the first, in order, up to which there are at least the share `p` of the values. `x` is a number, or a string that is read as one. `p` is a number literal (`001015`, for `PERCENTILE_CONT` too: a cast, a string, `+0.5`, arithmetic, a call and `NULL` are refused, recorded 2026-12-27) from 0 to 1 (`100050`). A variable of a block, or `$p` of the session, is taken; `GETVARIABLE` is refused.
- **`ARRAY_UNION_AGG(a)`** gives an array with each value as often as the array has it that has it most often. NULLs are left out, JSON `null` too. No arrays give an empty one.
- **In a correlated subquery**, an outer row without a match has NULL for all of them, for `LISTAGG` too. Beside a `LATERAL` it has the value over no rows: an empty string for `LISTAGG`, `[]` for `ARRAY_AGG` and `{}` for `OBJECT_AGG`. Snowflake also has those in the correlated subquery if the inner table has a single row (recorded 2026-12-26); snowmock has NULL there too.
- **In a window** they work over whole partitions only. An `ORDER BY` in the `OVER`, or a frame that ends at a row, fails with `002303`; `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` is allowed. `COUNT_IF`, a sum, can also be cumulative.
- **`RATIO_TO_REPORT(x) OVER (…)`** is `x / SUM(x) OVER (…)`, with the type of that division. It is NULL where the sum is 0. An `ORDER BY` in the window changes nothing.
- **`CONDITIONAL_TRUE_EVENT(c)`** counts the rows up to this one, in the window's order, where `c` is true. **`CONDITIONAL_CHANGE_EVENT(v)`** counts those where `v` differs from the row before; where either is NULL, nothing has changed. Both are `NUMBER(18,0)`, and need an `ORDER BY` (`002061`) without a frame (`002303`).

- **`APPROX_COUNT_DISTINCT`**, also `HLL`, counts the distinct rows of its arguments that hold no NULL, as a `NUMBER(18,0)` that is 0 over no rows.
- **`APPROX_PERCENTILE(x, p)`** is a `FLOAT`, between two values as `PERCENTILE_CONT`. `p` is a constant from 0 to 1, or the call fails with `001046`.
- **`APPROX_PERCENTILE_ACCUMULATE(x)`** is the state of those values, an `OBJECT` `{"state": [value, 1, …], "type": "tdigest", "version": 1}` with the values as doubles in order; over no values the array is empty. **`APPROX_PERCENTILE_COMBINE(s)`** is the state of the values of several. **`APPROX_PERCENTILE_ESTIMATE(s, p)`** is the percentile of a state, a `FLOAT`, and NULL for a NULL or empty one. A NULL or JSON `null` is a state of no values; any other value without a `state` array is `100050`, a `p` that isn't a constant `001015` (recorded 2026-12-28, #1199).
- **`APPROX_TOP_K(x[, k[, counters]])`** is an array of `[value, count]` pairs, the most frequent first, 1 unless `k` says more. `k` below 1 or above 100000 fails with `001046`.
- **`BITAND_AGG`, `BITOR_AGG` and `BITXOR_AGG`**, also `BIT_AND_AGG` and so on, read numbers and strings as whole numbers, rounded; a boolean or a binary value fails with `001044`. The result has the digits of the argument before its point, 2 at least.
- **`SKEW` and `KURTOSIS`** are of a sample, NULL for fewer than 3 and 4 values, and fail with `100051` if all values are equal. `SKEW` is a `FLOAT`; `KURTOSIS` of numbers is a `NUMBER(38,12)`, of anything else a `FLOAT`. For numbers Snowflake uses the variance as `VAR_SAMP` rounds it, and for whole numbers the mean as `AVG` rounds it, which shows from the fifth digit on for a few values (recorded 2026-12-30; versions up to v0.21.0 took the exact mean). In a window that mean is cut at three places, as that of a window `AVG` is.
- **`GROUPING_ID`** is another name for `GROUPING`.
- **Other names** (recorded 2026-12-27, `aggregate_names.txt`): `ARRAYAGG`, `OBJECTAGG`, `APPROXIMATE_COUNT_DISTINCT`, and for the bit aggregates `BITANDAGG`, `BIT_ANDAGG` and `BIT_AND_AGG` beside `BITAND_AGG` (`OR` and `XOR` alike). They work in a window and a `PIVOT` too, and a result column and a message for a window have the name as written. There is no `BOOL_AND_AGG`, `STDEV`, `COUNTIF`, `MINBY` or `ANYVALUE` (`002139`).

All of these, but for the percentile states, were recorded on 2026-12-26 (#652).
- **`BITMAP_CONSTRUCT_AGG(p)`** sets the bit of each position 0 to 32767 in a `BINARY`; a number is rounded half away from zero and NULLs are left out, so no rows give an empty bitmap. A position of 32768 or more fails with `100039`, a negative one with `100356`. **`BITMAP_OR_AGG`** joins bitmaps and is NULL for none, and **`BITMAP_COUNT`** counts the positions, 0 for NULL. A `BINARY` that isn't a bitmap fails with `100355`. The bytes follow Snowflake's layout, which changes at 5 and at 481 positions (recorded 2026-12-28, #1204).
- **`BITMAP_AND_AGG`** keeps the positions that every bitmap has, leaves out NULLs and is NULL for none; it takes a window over a whole partition only (recorded 2026-12-30, #1204).
- **`HASH(x, …)`** and **`HASH_AGG`** give a `NUMBER(19,0)` that is never NULL, also of `*` (with `EXCLUDE` or `ILIKE`) and `t.*`; the key of a `USING` or `NATURAL` join is hashed once. Numbers, booleans, dates, times and timestamps hash as one number (a date its days, a time or a timestamp its seconds), strings and binary values as their bytes; a `VARIANT`'s number or string as outside, its boolean, `null` or date as values of their own; NULL is a value, and the order of the arguments counts. `HASH_AGG` doesn't depend on the order of the rows but counts equal rows each time (once with `DISTINCT`), is 0 over no rows, and takes a window only over a whole partition (`002303`). No argument is `000938` (recorded 2026-12-28, #1204). In a `PIVOT`, `HASH_AGG` is `SNOWMOCK-0001` (Snowflake takes it): the engine reads a column's rows as the value or NULL, and `HASH_AGG` counts NULLs.

## How snowmock does it

- `snowmock-sql` (`aggregates.rs`) checks what can be seen in the statement: the number of arguments, `DISTINCT`, the frame, and the `WITHIN GROUP` clause. Then it writes the calls for the engine. `COUNT_IF` becomes the `SUM`. The keys of a `WITHIN GROUP` become arguments, after a text that says how they order: `LISTAGG(x, ',') WITHIN GROUP (ORDER BY a DESC, b)` is `snowmock_listagg(x, ',', ' dfal', a, b)`. The engine has no order for the arguments of a window function, so as arguments they work there too.
- `snowmock-exec` (`collecting.rs`) checks and converts the arguments once their types are known (`prepare`), before the pass for semi-structured values.
- One accumulator keeps the rows of a group with their keys as bytes that order like them. `MAX_BY` keeps only the best rows, `MODE` one row and a count for each value. Its state is three lists (values, keys, counts), which the engine merges when it has collected parts of a group apart.
- `ARRAY_UNION_AGG` is in `variant/array_union.rs`, and the two events are window functions of their own in `events.rs`. `snowmock-sql` writes `RATIO_TO_REPORT` as the division.
- **`GROUP BY` keys that differ only by their casts** (`v::INT, v::FLOAT`) get names of their own: `snowmock-sql` wraps them in `snowmock_named_key`, which the engine names with the casts (`group_keys.rs`, #671).
- **`ROLLUP` and `CUBE` with a key twice or keys in brackets** are written out as the `GROUPING SETS` they stand for, because the engine names a key once: `ROLLUP(k, k)` has each group twice and the total once, `CUBE(k, k)` each group three times (recorded 2026-12-30). Those with more than 128 sets (Snowflake's limit) are left to the engine (#1300).
- **A number in `ROLLUP`, `CUBE` or `GROUPING SETS`** is a position in the SELECT list, as in `GROUP BY` (recorded 2026-12-30): `snowmock-sql` puts the item in its place (#1502). A number that names no item, or an aggregate, is `000979`, and one that names a window function `002063`, as on Snowflake (recorded 2026-12-31). With a wildcard in the list, or a number that names a subquery, the `SELECT`'s numbers all stay the engine's constants, where Snowflake expands the wildcard.
- **No grand total over no rows.** `ROLLUP`, `CUBE` and `GROUPING SETS` with `()` give no row over an empty input on Snowflake (recorded 2026-12-30), where the engine, as the SQL standard, gives one. `grand_totals.rs` counts the input rows of such an aggregate and keeps the rows that read one, below `HAVING` (#1503). An aggregate without `GROUP BY` keeps its row.
- **`ORDER BY` an alias that is also a column** which another item reads (`SELECT x::INT AS k, k::FLOAT … GROUP BY 1, 2 ORDER BY k`) sorts by the alias: in the statement's own query with a `GROUP BY`, the alias gets an internal name that no column has, for sort keys of names, constants, operators and casts (#784).

A bare `NULL` is summed and averaged as a `NUMBER(18,0)`: `SUM(NULL)` is `NUMBER(30,0)`, `AVG(NULL)` `NUMBER(36,6)`, and over a whole partition `NUMBER(33,3)` (recorded 2026-12-26).

## Differences

- A message of the engine or of a `PIVOT` about a call by another name, such as for a wrong number of arguments, can name the function by its first name.
- A function of the user's own with one of these names is called only by its full name, as one called `array_agg` is. What Snowflake does with one isn't recorded. `APPROXIMATE_JACCARD_INDEX` and `APPROXIMATE_SIMILARITY` don't exist here.
- Such an `ORDER BY` in a subquery or view that keeps only some rows, in other parentheses, or in a sort key that calls a function, is `SNOWMOCK-0001` when another item casts the column (#838): the engine would sort by that item. Snowflake reads the name as the alias in a call too (`ABS(k)`, recorded 2026-12-26).
- Two keys that are one value written two ways (`i::INT, i::NUMBER(38,0)`) fail (`000904`); Snowflake groups by it once.
- The `APPROX_…` functions and `HLL` are exact. Snowflake estimates for many values, and gives values that occur equally often in an order of its own.
- `APPROX_PERCENTILE_ESTIMATE` checks `p` when it computes, so over no rows a wrong one gives no error.
- A percentile state keeps every value with the weight 1, so it grows with the rows, and its estimate is the exact percentile (as `PERCENTILE_CONT`). Snowflake merges values when there are many, so its estimate is then approximate and can differ; a state with another weight, such as one made on Snowflake, is `SNOWMOCK-0001`, as is `APPROX_PERCENTILE_COMBINE(DISTINCT …)`.
- `SKEW` and `KURTOSIS` can differ from Snowflake from the 12th digit on. Numbers with places, and whole numbers with `DISTINCT` (for which Snowflake fails with an internal error), are read against their exact mean: where values are close together they differ from the sixth digit on (`SKEW` of `1.00`, `1.00`, `1.01` is `1.7320672620755806` there and `1.7320534` here), and with many places Snowflake can fail with `100051` where snowmock gives a value. Whole numbers can differ too, in Snowflake's fixed-point arithmetic: `KURTOSIS` of `1000000` three times, `1000001` twice and `1000002` is `-0.300010266655` there and `-0.300009216655` here, and of nine times `100` and one `101` it is `9.999999714300` there and `10` here.
- `BITMAP_CONSTRUCT_AGG` of a `VARIANT` that isn't a number fails with `100038`, on Snowflake `100071`.
- A `VARIANT` in `BITAND_AGG` and its like counts as a string from a column for the digits, so the result is a `NUMBER(13,0)`, on Snowflake `NUMBER(2,0)`.
- `SKEW` and `KURTOSIS` of equal floats fail (`100051`). Snowflake fails for some and returns rounding noise for others (six times `0.7`: `0` and `8.8e16`).
- `APPROX_PERCENTILE` of a NaN is `SNOWMOCK-0001`. Among infinities alone, snowmock gives the infinity where Snowflake can give NaN.
- `SKEW` over a cumulative frame runs here; Snowflake refuses it. `HLL_ACCUMULATE` and the other functions of sketches aren't supported.

- **Which row is first.** For equal keys in `MAX_BY`, for equal counts in `MODE`, and for a `LISTAGG` without `WITHIN GROUP`, the result depends on the order of the rows. Snowflake promises none, and neither does snowmock: a table with several partitions is read by several threads.
- **Places in messages.** `002303` names the place of the function, not that of the `OVER`. `001044` and the errors of `COUNT_IF` have no place. A column is named as the statement writes it (`N`), where Snowflake adds the table (`AG.N`).
- **A `LISTAGG` in a window** repeats its text for each row. A partition whose texts have more than 2 GB together fails (`000013`).
- **Other errors.** `CONDITIONAL_CHANGE_EVENT(v, 1)` is `000939` (Snowflake: `001015` about `LAG`), and `RATIO_TO_REPORT` of a date or a boolean `000013` (`001044` about `SUM`), as `SUM` itself. `001015` for the third argument of `MAX_BY` shows an expression with the engine's names.
- **`PERCENTILE_DISC(CAST(0.5 AS NUMBER(2,1)))`**, and the same in `PERCENTILE_CONT`, is accepted, which Snowflake refuses (`001015`); with `::` it is refused here too. A block writes the value of a number variable as such a `CAST` into a statement that takes no binds. The text of `001015` can differ for an expression.
- **`PERCENTILE_DISC`** with more than one argument is `SNOWMOCK-0001` (Snowflake: `001044`), and over a boolean `001010` (Snowflake: an internal error).

- **`RATIO_TO_REPORT` of a string** fails, as `SUM` of a string does in snowmock. Snowflake reads both as a `FLOAT`.
- **`HASH` and `HASH_AGG`** give other values than Snowflake, which doesn't publish its algorithm (ADR 0018): `HASH(1)` is `-5806783875256254102` here and `-4730168494964875235` there. Which values are equal hashes matches what was recorded, apart from a `FLOAT` beside a decimal number of 16 or more digits (`HASH(1e0/3) = HASH(0.3333333333333333)` is true here, false on Snowflake) and values with a collation, which snowmock doesn't have.
- **An interval offset below zero** in a `RANGE` frame is `010055` when the statement is compiled, also over no rows, as on Snowflake (recorded 2026-12-28, #1283). A view with one is created and fails when it is read, where Snowflake refuses `CREATE VIEW`. A negative offset of less than a microsecond is `010055` too (Snowflake: `010056`), and a frame whose start is behind its end is `SNOWMOCK-0001` (Snowflake: `010055`). A frame of months beside days is `SNOWMOCK-0001` too when its start is behind its end, or its offset below zero, in some months only (not recorded).

## Try it

```sql
select g, listagg(distinct s, ',') within group (order by s) as names, max_by(s, n) as last_name, count_if(n > 1) as many
from values (1, 'a', 1), (1, 'b', 2), (2, 'c', 3) as t(g, s, n)
group by g order by g;
```
