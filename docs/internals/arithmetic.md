# Number literals and arithmetic (fidelity L2)

## How Snowflake does it

A number literal and the result of `+`, `-`, `*`, `/` and `%` on fixed-point numbers are `NUMBER(p,s)`. Snowflake derives `p` and `s` from the operands ([numeric types](https://docs.snowflake.com/en/sql-reference/data-types-numeric), [arithmetic operators](https://docs.snowflake.com/en/sql-reference/operators-arithmetic)). A `FLOAT` operand makes the result `FLOAT`.

Recorded on a trial account (#109, 2026-12-15). Below, `L` is the number of digits before the point (`p - s`), `S` is the result scale, and the result precision is `L + S`, capped at 38 with the scale kept.

- **Literals** take the smallest type that holds their value. Trailing zeros after the point don't count: `1.50` and `0.5` are `NUMBER(2,1)`, `1.0` is `NUMBER(1,0)`, `100.250` is `NUMBER(5,2)` and `1e2` is `NUMBER(3,0)`. An integer literal is `NUMBER(d,0)` for its `d` digits. `NULL` counts as `NUMBER(18,0)` in arithmetic.
- **`+` and `-`**: `S = max(s1, s2)` and `L = max(L1, L2) + 1`. When the two scales differ, `L` is at least 3: `1.5 + 1` is `NUMBER(4,1)`, and so is `0::NUMBER(1,1) + 0::NUMBER(1,0)`. That floor isn't in the documentation.
- **`*`**: `S = min(s1 + s2, max(s1, s2, 12))` and `L = L1 + L2`. The product is rounded half away from zero to `S` (`1.123456789 * 1.123456789` is `1.262155156750`).
- **`/`**: `S = max(s1, min(s1 + 6, 12))` and `L = L1 + s2`. The quotient is rounded half away from zero (`10 / 4` is `2.500000`, `2 / 3` is `0.666667`). Integers divide exactly, never as integers.
- **`%`**: `S = max(s1, s2)` and `L = max(L1, L2, 2)`. A `NULL` operand doesn't count. The result takes the dividend's sign (`-7 % 3` is `-1`).
- **Strings**: a string operand is converted to a number. A plain decimal counts as `NUMBER(18,s)` for the `s` places it writes (`'1.5' + 1` is `NUMBER(19,1)`, `10 / '4'` is `NUMBER(8,6)`); `%` doesn't count it (`'7' % 2` is `NUMBER(2,0)`). Two strings, or a string that isn't a plain decimal, make a `FLOAT` (`'1' * '2'` is `2.0`). A string that isn't a number fails with `100038` / `22018`: `Numeric value 'a' is not recognized`. A boolean beside a number fails with `001044` / `42P13`: `Invalid argument types for function '+': (BOOLEAN, NUMBER(1,0))`. Recorded 2026-12-15 (#159).
- Division or modulo by zero fails with `100051` / `22012`: `Division by zero`.
- A product or quotient too large fails with `100046` / `22003`: `Number out of representable range: type FIXED[SB16](38,0){not null}, value 1e+39`. A sum may reach `10^38` (`99999999999999999999999999999999999999 + 1` works).
- The result is nullable when an operand is.
- `SUM` of a `NUMBER(p,s)` is `NUMBER(min(38, p+12), s)`: `NUMBER(10,2)` gives `NUMBER(22,2)` and `n * 2` over `NUMBER(10,2)` gives `NUMBER(23,2)`. `AVG` has the division's scale, `max(s, min(s+6, 12))`, and precision `min(38, p+18)`: `NUMBER(10,2)` gives `NUMBER(28,8)` (`2.50000000`) and `NUMBER(38,0)` (an `INT` column) gives `NUMBER(38,6)` (`7.000000`). Recorded in #160 (2026-12-15); the precision rule for `AVG` is fitted to those two recordings only.
- A recursive CTE's number column is `NUMBER(38,s)`, with the anchor's scale: `select 1 n union all select n + 1 …` is `NUMBER(38,0)`, and `select 1.5 n union all select n * 2 …` is `NUMBER(38,1)` (recorded 2026-12-15, #163).

## How snowmock does it

- `snowmock-sql` (`query.rs`, `number_literal`) writes each number literal in its shortest form while it normalises a query: `1.50` becomes `1.5` and `1e2` becomes `100`. A fraction under one also gets a cast (`CAST(0.5 AS DECIMAL(2,1))`), because the engine leaves out the zero before the point. A number of more than 38 digits becomes a `DOUBLE`.
- The engine session reads a number with a point as a `DECIMAL` of the digits written (`parse_float_as_decimal`), not as a `DOUBLE`.
- `snowmock-exec` (`arith.rs`) registers a planner hook (`Planner`, a DataFusion `ExprPlanner`) that sees each binary operator as the engine plans it, with its operands' types known. For `+ - * / %` over two fixed-point operands it works out Snowflake's result type. Fixed-point means `DECIMAL`, an integer or `NULL`. It then plans an engine function (`snowmock_add`, `snowmock_subtract`, `snowmock_multiply`, `snowmock_divide`, `snowmock_modulo`) with that precision and scale as literal arguments. The type therefore stays fixed when the optimizer folds a constant operand.
- An integer literal operand counts as its digits (`7` is `NUMBER(1,0)`). Any other integer counts as `NUMBER(38,0)`, the type snowmock reports for it.
- The functions compute on 256-bit integers, round half away from zero, and fail as Snowflake does. A string literal operand is converted first (`convert_strings`): a plain decimal becomes a `DECIMAL` literal typed as above, and the operation then goes through the functions. Two strings, or a string and a `FLOAT`, become a `FLOAT` operation in the engine. A string that isn't a number, or a boolean beside a number, fails when the query is planned. Other operands (a `FLOAT`, a date) are left to the engine's own operators.

- The engine gives a recursive CTE's columns its anchor's types and casts each step to them, so an anchor `1` (a 64-bit integer) would not take `n + 1` (a `DECIMAL`). `snowmock-sql` (`query.rs`, `widen_anchor`) wraps each column of a recursive CTE's anchor in `snowmock_widen`, which `snowmock-exec` (`widen.rs`) runs: an integer or `DECIMAL(p,s)` becomes `DECIMAL(38,s)`, and other types pass through. A CTE's column list is normalised like other names.
- The engine names a `VALUES` table's columns `column1`, `column2`, …, in lower case, so a quoted upper-case reference would miss them. `snowmock-sql` (`query.rs`, `name_values_columns`) gives each `VALUES` in a `FROM` a column list `COLUMN1`, `COLUMN2`, … unless the query wrote one. A list with no alias gets a made-up one (`$VALUES1`, `$VALUES2`, …).

## Differences

- `snowmock-exec` (`aggregates.rs`) rewrites each `SUM` and `AVG` over a `DECIMAL` or integer after planning. `SUM` takes its argument cast two digits wider, so the engine's own rule (`p+10`) gives `p+12`. `AVG` becomes a sum (cast to 38 digits at the argument's scale) and a count, and a projection above the aggregate divides them exactly, rounding half away from zero to the result scale, gives NULL for no rows and restores the column's name, so the average has all its result places.
- An integer from a function counts as `NUMBER(38,0)` in arithmetic: `COUNT(*) + 1` is `NUMBER(38,0)`, where Snowflake has `NUMBER(19,0)` (`COUNT(*)` is `NUMBER(18,0)` there).
- Only a string literal operand is converted (`'1' + 1`). A string column or expression (`name + 1`) still fails with `000013`, where Snowflake converts each value and types the result by the value. A boolean beside a string is left to the engine. The type of `'1' + '2'` (and the other operators over two strings) is a guess from `'1' * '2'` (#159). A string with an exponent (`'1e2'`), or a decimal needing more than 38 digits (significant digits or places), is a `FLOAT` (Snowflake's behaviour for those wasn't recorded); the planner fails `/` or `%` by a literal zero over such floats with `100051` (a zero from a column still gives `inf`/`NaN`). `date + 'a'` fails with `100038` while `date + '1'` passes to the engine; `TRUE + NULL` fails `001044` (Snowflake's result unchecked); unary minus on a string (`-'1'`) isn't converted. Snowflake's result type for it wasn't recorded.
- When a product overflows at scale 37 (`9.5::NUMBER(38,37) * 9.5::NUMBER(38,37)`), snowmock reports `100046`. Snowflake reports `100038` there.
- A date minus a date is `NUMBER(38,0)`; Snowflake has `NUMBER(9,0)`.
- Other functions and aggregates keep the engine's result types: `ROUND(1.25, 1)` is `NUMBER(3,1)` (Snowflake `NUMBER(4,1)`) (#152). `MIN`, `MAX` and `MEDIAN` weren't checked against Snowflake (#160). `AVG` fails when the sum of a `NUMBER(38,s)` column passes 38 digits (the engine's sum is `DECIMAL(38,s)`); it doesn't lose fractional digits.
- `UNION` columns, and recursive CTE columns' nullability and string lengths, keep the engine's types: `select 1 union all select 1.5` is `NUMBER(21,1)` where Snowflake has `NUMBER(2,1)` (#165).

## Try it

```sql
SELECT 1.50 + 1, 2 * 3.5, 10 / 4, -7 % 3;  -- 2.5 NUMBER(4,1), 7.0 NUMBER(3,1), 2.500000 NUMBER(8,6), -1
SELECT 1 / 0;                              -- 100051
SELECT 99999999999999999999999999999999999999 * 10;  -- 100046
```
