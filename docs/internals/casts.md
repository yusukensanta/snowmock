# Casts (fidelity L2)

## How Snowflake does it

`CAST(x AS t)`, `x::t` and `TRY_CAST` convert a value to another type ([CAST](https://docs.snowflake.com/en/sql-reference/functions/cast), [TRY_CAST](https://docs.snowflake.com/en/sql-reference/functions/try_cast)). The result column has the target type exactly as written: `x::NUMBER(10,2)` is `NUMBER(10,2)`, and `x::INT` is `NUMBER(38,0)`, because every integer name is a synonym of `NUMBER(38,0)` ([numeric types](https://docs.snowflake.com/en/sql-reference/data-types-numeric)). `FLOAT`, `REAL` and `DOUBLE` are all 64-bit.

Recorded on a trial account (#109, 2026-12-14 and 2026-12-15):

- A cast to a fixed-point type rounds half away from zero: `1.5::INT` is 2, `-2.5::INT` is -3 and `'12.345'::NUMBER(5,2)` is 12.35. `2.5::FLOAT::INT` is 3 too.
- `::` binds tighter than unary minus, so `-2.50::NUMBER(10,2)` is `-(2.50::NUMBER(10,2))`.
- A string that doesn't parse fails with a code per target type, SQLSTATE `22018` for numbers and booleans and `22007` for dates and times:

  | Target | Code | Message |
  |---|---|---|
  | `NUMBER`, `INT`, `FLOAT` | `100038` | `Numeric value 'abc' is not recognized` |
  | `BOOLEAN` | `100037` | `Boolean value 'x' is not recognized` |
  | `DATE` | `100040` | `Date 'nope' is not recognized` |
  | `TIME` | `100108` | `Time 'nope' is not recognized` |
  | `TIMESTAMP` | `100035` | `Timestamp 'nope' is not recognized` |

- A string that parses but has too many digits for `NUMBER(p,s)` fails with `100039` / `22003`: `Numeric value '123456' is out of range`.
- A number with too many digits fails with `100046` / `22003`: `Number out of representable range: type FIXED[SB4](3,0){not null}, value 123456`. `SB<n>` is the 1, 2, 4, 8 or 16 bytes that the value scaled to the target needs. For a FLOAT source it is the target precision's width. `{not null}` or `{nullable}` describes the source. The value is the source value as written.

## How snowmock does it

- `snowmock-sql` (`query.rs`, `engine_cast`) rewrites each cast's target while it normalises a query. A fixed-point name becomes the engine's `DECIMAL(p,s)`. Those names are `NUMBER`, `DECIMAL`, `NUMERIC` and `DEC`, with or without precision, plus `INT` and the other integer names. Tables store numbers as `DECIMAL` too. The engine knows no `NUMBER`, reads bare `DECIMAL` as `(38,10)`, and truncates when it casts to an integer; `DECIMAL(p,s)` rounds and checks precision as Snowflake does. `FLOAT` and its synonyms become `DOUBLE`, since the engine reads `FLOAT` and `REAL` as 32-bit.
- An integer name casts on from `DECIMAL(38,0)` to the engine's 64-bit integer (`CAST(CAST(x AS DECIMAL(38,0)) AS BIGINT)`). The engine's string functions (`SUBSTR`, `REPEAT`, `LEFT`, `LPAD`) take a 64-bit integer where they don't take a `DECIMAL`. The result is still reported as `NUMBER(38,0)`.
- The result column's name comes from the cast as written, before the rewrite (`'AB'::VARCHAR(10)`, `1.5::INT`).
- `snowmock-exec` (`cast.rs`) reads a failed cast's Arrow error text back into Snowflake's code, SQLSTATE and message.

## Differences

- A cast to an integer name holds 64 bits in the engine: a value of more than 18 digits fails with `SNOWMOCK-0001`. On Snowflake it fits up to 38 digits.
- `NUMBER` casts without an integer name stay `DECIMAL` in the engine, as `INT` columns do. String functions that need an integer argument reject them: `SUBSTR(s, a)` over an `INT` column, or `SUBSTR(s, 2::NUMBER)` (#156).
- In the `100046` message:
  - the value is shown at the target scale (`999.5::NUMBER(3,0)` shows `1000`, where Snowflake shows `999.5`);
  - a FLOAT source is shown as an integer where Snowflake writes `1e+10`;
  - the source counts as `{not null}` only for a constant the engine folded, and `{nullable}` otherwise.
- Decimal literals with a fraction are FLOAT in the engine (#109). `12345678901234567890123::NUMBER(20,0)` loses digits before the cast.
- `VARCHAR(n)`, `CHAR(n)` and `BINARY(n)` casts don't carry their length (#109):
  - the result reports the default length, `16777216`. A cast to `VARCHAR` without a length is `VARCHAR(134217728)` on Snowflake, while a table column declared `VARCHAR` is `VARCHAR(16777216)`;
  - a longer string isn't rejected with `100078`;
  - `x::BINARY(n)` fails in the engine.
- Column names of casts with two type arguments read `NUMBER(10, 2)`; Snowflake writes `NUMBER(10,2)` (#149).
- `TO_NUMBER` and the other conversion functions are not implemented.

## Try it

```sql
SELECT 1.5::INT, -2.50::NUMBER(10,2), '12.345'::NUMBER(5,2), TRY_CAST('abc' AS NUMBER);
SELECT 'abc'::INT;           -- 100038
SELECT 123456::NUMBER(3,0);  -- 100046
```
