# Conditional expressions: IFF, CASE, COALESCE, NVL, NVL2 (fidelity L2)

## How Snowflake does it

[`IFF(condition, a, b)`](https://docs.snowflake.com/en/sql-reference/functions/iff) returns `a` when the condition is true and `b` otherwise. It behaves like `CASE WHEN condition THEN a ELSE b END`: a NULL condition takes `b`, and only the branch taken is evaluated, so `IFF(1 > 0, 1, 1/0)` returns `1.000000` without failing.

Recorded on a trial account (#150, 2026-12-15), with `cursor.describe` for table queries:

- **Numbers**: the result is `NUMBER(p,s)` with the larger scale of the two branches and the larger number of digits before the point. When that passes 38 digits, the scale is kept: `IFF(c, 1, 2)` is `NUMBER(1,0)`, `IFF(c, 1, 1.5)` is `NUMBER(2,1)`, `IFF(c, 1, 123.45)` is `NUMBER(5,2)`, and an `INT` with a `NUMBER(10,2)` gives `NUMBER(38,2)`. A `FLOAT` branch makes it `FLOAT`. `CASE` follows the same rules over all its branches (`CASE WHEN c THEN 1 ELSE 2 END` is `NUMBER(1,0)`, recorded in #175; the other combinations apply the `IFF` rules, unrecorded for `CASE`), when every branch is a number or `NULL`.
- **Strings**: `VARCHAR` of the longer length (`IFF(c, 'a', 'bcd')` is `VARCHAR(3)`). A string and a `NULL` give `VARCHAR(134217728)`, and two `NULL`s give `VARCHAR(0)`.
- **Binary**: `BINARY` of the longer length; a `NULL` branch doesn't count.
- Otherwise a `NULL` branch takes the other's type (`IFF(c, current_date, NULL)` is `DATE`).
- **Nullability**: the result may be NULL when either branch may. A NULL condition doesn't count (`IFF(NULL, 1, 2)` is not nullable), and neither does a condition that rules the NULL out: `IFF(n IS NOT NULL, n, 0)` is nullable.
- The condition must be `BOOLEAN` or an untyped `NULL`. A number, string, date or binary condition, and a typed `NULL` such as `NULL::INT`, fail with `001044` / `42P13`: `Invalid argument types for function 'IFF': (NUMBER(38,0), NUMBER(1,0), NUMBER(1,0))`, listing each argument's type.
- Too few arguments fail with `000938` / `22023` (`not enough arguments for function [IFF(TRUE, 1)], expected 3, got 2`), too many with `000939` / `22023` (`too many arguments for function [...] expected 3, got 4`).
- **Lengths and scales across branches** (recorded 2026-12-16, #177, with a table of `c BOOLEAN, s VARCHAR(20) NOT NULL, u VARCHAR(5), b BINARY(4), b8 BINARY(8), t2 TIME(2), t5 TIME(5) NOT NULL, l3 TIMESTAMP_LTZ(3), l6 TIMESTAMP_LTZ(6)`). [`CASE`](https://docs.snowflake.com/en/sql-reference/functions/case), `IFF`, [`COALESCE`](https://docs.snowflake.com/en/sql-reference/functions/coalesce), [`NVL`](https://docs.snowflake.com/en/sql-reference/functions/nvl) (alias `IFNULL`) and [`NVL2`](https://docs.snowflake.com/en/sql-reference/functions/nvl2) all follow one rule over the branches they can return:
  - The longest length or the largest scale wins, whichever branch it is in and whether it comes from a column, a literal or a cast: `COALESCE(u, s)` and `IFF(c, u, s)` are `VARCHAR(20)`, `NVL(t2, t5)` is `TIME(5)`, `NVL(l3, l6)` is `TIMESTAMP_LTZ(6)`, `COALESCE(b, b8)` is `BINARY(8)`.
  - A `NULL` branch beside a string makes the result `VARCHAR(134217728)`: `COALESCE(u, NULL)`, `NVL2(c, u, NULL)`, and a `CASE` without `ELSE` (`CASE WHEN c THEN u END`). Only `NULL`s give `VARCHAR(0)`. Beside a `TIME`, `TIMESTAMP_LTZ` or `BINARY` a `NULL` branch doesn't count (`CASE WHEN c THEN l3 ELSE NULL END` is `TIMESTAMP_LTZ(3)`).
  - A branch without a declared length or scale counts as its type's default: `IFF(c, t2, '01:02:03'::TIME)` is `TIME(9)`, `COALESCE(u, 1::VARCHAR)` is `VARCHAR(134217728)`.
  - Nested calls compose: `IFF(c, COALESCE(u, s), 'x')` is `VARCHAR(20)`.
  - `LAG` and `LEAD` with a default take the wider of the value and the default (`LAG(u, 1, 'abcdefghij')` is `VARCHAR(10)`). `UNION`, `INTERSECT` and `EXCEPT` widen the same way, ignoring a `NULL` branch ([casts](casts.md), #191).
- Mixed branches convert: a string and a number give a `NUMBER` (`IFF(c, 1, 'x')` is `NUMBER(18,5)`, and fails with `100038` when `'x'` is taken), a number and a boolean give `BOOLEAN`.

## How snowmock does it

- `snowmock-exec` (`iff.rs`) registers an engine function `iff` so that the engine's planner finds the name, and a planner hook (`Planner`, a DataFusion `ExprPlanner` like the one for arithmetic) that replaces every call with a `CASE` while the query is planned. The engine's `CASE` evaluates a branch only for the rows that take it.
- The hook checks the argument count and that the condition is `BOOLEAN` or `NULL`, failing with Snowflake's codes.
- It types the branches as above. A number literal counts by its digits and any other integer as `NUMBER(38,0)` ([arithmetic](arithmetic.md)). Number branches are cast to the result's `DECIMAL(p,s)`. A string or binary result is wrapped in the sized cast (`snowmock_cast_varchar` / `snowmock_cast_binary`, see [casts](casts.md)), which carries its length to the result column. The length of a branch is known for a literal, a sized cast, a table column and any expression that carries one. Other combinations are left to the engine's `CASE`, wrapped as below.
- Lengths and scales ride in field metadata (`snowmock.length`, `snowmock.scale`), and a table column carries its declared one. The width rule above is in `widths.rs`: a branch counts as the type snowmock would report for it alone. `snowmock_width(x, n)` returns `x` unchanged and gives its field that length or scale, or none when `n` is `NULL`.
- `branches.rs` registers a second planner hook. It wraps `COALESCE`, `NVL` (and `IFNULL`) and `NVL2` calls in `snowmock_width` once their arguments are planned, always: the engine's own versions copy the first argument's metadata, which would report `COALESCE(u, s)` as `VARCHAR(5)`. The engine plans `CASE` without a hook, so the query rewrite (`snowmock-sql`, `query.rs`, `case_marker`) wraps each `CASE` in `snowmock_case(…)`, which the hook replaces with the `CASE`, tagged, with its number branches cast to their common `NUMBER(p,s)` (the `IFF` rule, `iff::common`). Planning goes from the inside out, so nested calls see their arguments' widths.
- `shift.rs` plans a `LAG` or `LEAD` whose default is not a literal (the engine takes only a literal) as `CASE WHEN <shift of TRUE> IS NULL THEN default ELSE <shift> END` over the same window, so the default applies only where the offset is outside the partition and a NULL value at the offset stays NULL (#194). With `IGNORE NULLS` the marker is NULL where the value is.
- `plan_widths.rs` widens `LAG` and `LEAD` with a default after planning: the engine types them as their first argument, and their window has no planner hook that sees the schema.
- The engine works out a `CASE`'s nullability from its conditions (`CASE WHEN n IS NOT NULL THEN n ELSE 0 END` is not nullable there). To report Snowflake's simpler rule, the hook passes the condition through `snowmock_iff_condition`, which returns it unchanged and which the engine's analysis can't see into.

## Differences

- Mixed branches follow the engine: a string and a number give a `VARCHAR` (Snowflake converts to `NUMBER`), and a number with a boolean fails with `SNOWMOCK-0001` (Snowflake gives `BOOLEAN`).
- A branch cast that overflows the result type at planning time, such as `IFF(c, 99999999999999999999999999999999999999, 0.5)` (`NUMBER(38,1)`), fails with `100046` as Snowflake does, but whichever branch is taken: Snowflake fails only when that branch is taken (#176). A plain overflowing cast (`99999999999999999999999999999999999999::NUMBER(38,1)`) fails the same way.
- Error messages show `[IFF]` where Snowflake echoes the call as written.
- `COALESCE`, `NVL` and `NVL2` keep the engine's number types and nullability, where Snowflake probably types them like `IFF` (unrecorded, #175), and their nullability is the engine's: `COALESCE(s, u)` over a `NOT NULL` `s` is not nullable, where Snowflake reports it nullable (#152). A `CASE` with a string or other non-number branch beside a number follows the engine.
- Snowflake's `DECODE(expr, search, result, …)` isn't supported: the name is the engine's two-argument decoding function, so it fails with `SNOWMOCK-0001` (#193).
- Functions that build a string report an unsized `VARCHAR`: Snowflake gives `UPPER(COALESCE(u, s))` `VARCHAR(60)` and `COALESCE(u, s) || 'x'` `VARCHAR(21)`, and `GREATEST(u, s)` and `NULLIF(u, s)` `VARCHAR(20)`. snowmock's types are never narrower than the values (#192).

## Try it

```sql
SELECT IFF(TRUE, 1, 1.5), IFF(NULL, 'yes', 'no'), IFF(1 > 0, 1, 1/0);  -- 1.0 NUMBER(2,1), 'no', 1.000000
SELECT IFF(1, 'yes', 'no');                                             -- 001044
SELECT IFF(TRUE, 1);                                                    -- 000938
```
