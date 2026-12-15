# Conditional expressions: IFF (fidelity L2)

## How Snowflake does it

[`IFF(condition, a, b)`](https://docs.snowflake.com/en/sql-reference/functions/iff) returns `a` when the condition is true and `b` otherwise. It behaves like `CASE WHEN condition THEN a ELSE b END`: a NULL condition takes `b`, and only the branch taken is evaluated, so `IFF(1 > 0, 1, 1/0)` returns `1.000000` without failing.

Recorded on a trial account (#150, 2026-12-15), with `cursor.describe` for table queries:

- **Numbers**: the result is `NUMBER(p,s)` with the larger scale of the two branches and the larger number of digits before the point. When that passes 38 digits, the scale is kept: `IFF(c, 1, 2)` is `NUMBER(1,0)`, `IFF(c, 1, 1.5)` is `NUMBER(2,1)`, `IFF(c, 1, 123.45)` is `NUMBER(5,2)`, and an `INT` with a `NUMBER(10,2)` gives `NUMBER(38,2)`. A `FLOAT` branch makes it `FLOAT`. `CASE` gave the same types in the cases recorded.
- **Strings**: `VARCHAR` of the longer length (`IFF(c, 'a', 'bcd')` is `VARCHAR(3)`). A string and a `NULL` give `VARCHAR(134217728)`, and two `NULL`s give `VARCHAR(0)`.
- **Binary**: `BINARY` of the longer length; a `NULL` branch doesn't count.
- Otherwise a `NULL` branch takes the other's type (`IFF(c, current_date, NULL)` is `DATE`).
- **Nullability**: the result may be NULL when either branch may. A NULL condition doesn't count (`IFF(NULL, 1, 2)` is not nullable), and neither does a condition that rules the NULL out: `IFF(n IS NOT NULL, n, 0)` is nullable.
- The condition must be `BOOLEAN` or an untyped `NULL`. A number, string, date or binary condition, and a typed `NULL` such as `NULL::INT`, fail with `001044` / `42P13`: `Invalid argument types for function 'IFF': (NUMBER(38,0), NUMBER(1,0), NUMBER(1,0))`, listing each argument's type.
- Too few arguments fail with `000938` / `22023` (`not enough arguments for function [IFF(TRUE, 1)], expected 3, got 2`), too many with `000939` / `22023` (`too many arguments for function [...] expected 3, got 4`).
- Mixed branches convert: a string and a number give a `NUMBER` (`IFF(c, 1, 'x')` is `NUMBER(18,5)`, and fails with `100038` when `'x'` is taken), a number and a boolean give `BOOLEAN`.

## How snowmock does it

- `snowmock-exec` (`iff.rs`) registers an engine function `iff` so that the engine's planner finds the name, and a planner hook (`Planner`, a DataFusion `ExprPlanner` like the one for arithmetic) that replaces every call with a `CASE` while the query is planned. The engine's `CASE` evaluates a branch only for the rows that take it.
- The hook checks the argument count and that the condition is `BOOLEAN` or `NULL`, failing with Snowflake's codes.
- It types the branches as above. A number literal counts by its digits and any other integer as `NUMBER(38,0)` ([arithmetic](arithmetic.md)). Number branches are cast to the result's `DECIMAL(p,s)`. A string or binary result is wrapped in the sized cast (`snowmock_cast_varchar` / `snowmock_cast_binary`, see [casts](casts.md)), which carries its length to the result column. The length of a branch is known for a literal or a sized cast. Other combinations are left to the engine's `CASE`.
- The engine works out a `CASE`'s nullability from its conditions (`CASE WHEN n IS NOT NULL THEN n ELSE 0 END` is not nullable there). To report Snowflake's simpler rule, the hook passes the condition through `snowmock_iff_condition`, which returns it unchanged and which the engine's analysis can't see into.

## Differences

- A string column's declared length isn't known inside an expression, so `IFF(c, s, 'x')` over a `VARCHAR(20)` column is `VARCHAR(16777216)`; Snowflake has `VARCHAR(20)`. Binary columns are the same.
- Mixed branches follow the engine: a string and a number give a `VARCHAR` (Snowflake converts to `NUMBER`), and a number with a boolean fails with `SNOWMOCK-0001` (Snowflake gives `BOOLEAN`).
- A branch cast that overflows the result type at planning time, such as `IFF(c, 99999999999999999999999999999999999999, 0.5)` (`NUMBER(38,1)`), fails with `SNOWMOCK-0001`. Snowflake fails with `100046` only when that branch is taken. A plain cast that overflows the same way (`99999999999999999999999999999999999999::NUMBER(38,1)`) fails the same way.
- Error messages show `[IFF]` where Snowflake echoes the call as written, and list `VARCHAR(16777216)` for a string column whose declared length isn't known.
- `CASE` keeps the engine's types: `CASE WHEN c THEN 1 ELSE 2 END` is `NUMBER(38,0)` where `IFF(c, 1, 2)` is `NUMBER(1,0)`, as on Snowflake.

## Try it

```sql
SELECT IFF(TRUE, 1, 1.5), IFF(NULL, 'yes', 'no'), IFF(1 > 0, 1, 1/0);  -- 1.0 NUMBER(2,1), 'no', 1.000000
SELECT IFF(1, 'yes', 'no');                                             -- 001044
SELECT IFF(TRUE, 1);                                                    -- 000938
```
