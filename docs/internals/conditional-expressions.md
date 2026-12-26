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
- **`COALESCE`, `NVL`, `IFNULL` and `NVL2` over numbers** (recorded 2026-12-21, #258, on a table with `n NUMBER(5,2)`, `i NUMBER(3,0) NOT NULL`, `nn NUMBER(5,2) NOT NULL`): the type is the `NUMBER` that fits every returned branch, as for `IFF` (`coalesce(n, 1)` and `coalesce(n, 1.5)` are `NUMBER(5,2)`, `coalesce(i, nn)` `NUMBER(5,2)`, `coalesce(i, 1000)` `NUMBER(4,0)`, `nvl2(n, 1, 1.5)` `NUMBER(2,1)`, the tested value of `NVL2` not counting). `COALESCE`, `NVL` and `IFNULL` are nullable when their **last** argument is: `coalesce(n, nn)` is NOT NULL, `coalesce(nn, n)` and `coalesce(n, 1, NULL)` are nullable. `NVL2(a, b, c)` is nullable when `b` or `c` is. Strings and dates follow the same rule (`coalesce(vn, v)` is nullable, `coalesce(v, vn)` is not). Not matched: `coalesce(NULL, NULL)` and `nvl(NULL, 'a')` give odd string lengths, and a boolean result is nullable on Snowflake whatever the arguments.
- Mixed branches convert: a string and a number give a `NUMBER` (`IFF(c, 1, 'x')` is `NUMBER(18,5)`, and fails with `100038` when `'x'` is taken), a number and a boolean give `BOOLEAN`.
- A string beside another type, recorded in #863 for `IFF`, `CASE`, `DECODE`, `COALESCE`, `NVL`, `IFNULL`, `NVL2`, `GREATEST`, `LEAST` and `NULLIF`:
  - beside a `FLOAT` it is a `FLOAT`;
  - beside fixed-point numbers a column or expression counts as `NUMBER(18,5)`, and the result is the numbers' common type with that (`INT` gives `NUMBER(38,5)`). A literal counts with its own digits (`'7.125'` beside `NUMBER(10,2)` gives `NUMBER(11,3)`). The string is converted to the result type, not to `NUMBER(18,5)` first, so it keeps 7 decimals beside `NUMBER(10,7)`;
  - beside a date or timestamp it is read as one, in either order. `TIMESTAMP_LTZ` wins over `TIMESTAMP_NTZ`, which wins over `DATE`;
  - beside a boolean, the first branch that isn't `NULL` picks the type;
  - `ZEROIFNULL` of a string is a `FLOAT`, `NULLIFZERO` a `VARCHAR`;
  - `NULLIF(<string>, x)` keeps the string, and is `NULL` when it reads as `x`.
  A string that doesn't convert fails only when its branch is taken (`100038`, `100040`, `100037`).

## How snowmock does it

- `snowmock-exec` (`iff.rs`) registers an engine function `iff` so that the engine's planner finds the name, and a planner hook (`Planner`, a DataFusion `ExprPlanner` like the one for arithmetic) that replaces every call with a `CASE` while the query is planned. The engine's `CASE` evaluates a branch only for the rows that take it.
- The hook checks the argument count and that the condition is `BOOLEAN` or `NULL`, failing with Snowflake's codes.
- It types the branches as above. A number literal counts by its digits and any other integer as `NUMBER(38,0)` ([arithmetic](arithmetic.md)). Number branches are cast to the result's `DECIMAL(p,s)`. A string or binary result is wrapped in the sized cast (`snowmock_cast_varchar` / `snowmock_cast_binary`, see [casts](casts.md)), which carries its length to the result column. The length of a branch is known for a literal, a sized cast, a table column and any expression that carries one. Other combinations are left to the engine's `CASE`, wrapped as below.
- Lengths and scales ride in field metadata (`snowmock.length`, `snowmock.scale`), and a table column carries its declared one. The width rule above is in `widths.rs`: a branch counts as the type snowmock would report for it alone. `snowmock_width(x, n)` returns `x` unchanged and gives its field that length or scale, or none when `n` is `NULL`.
- `branches.rs` registers a second planner hook. It wraps `COALESCE`, `NVL` (and `IFNULL`) and `NVL2` calls in `snowmock_width` once their arguments are planned, always: the engine's own versions copy the first argument's metadata, which would report `COALESCE(u, s)` as `VARCHAR(5)`. The engine plans `CASE` without a hook, so the query rewrite (`snowmock-sql`, `query.rs`, `case_marker`) wraps each `CASE` in `snowmock_case(…)`, which the hook replaces with the `CASE`, tagged, with its number branches cast to their common `NUMBER(p,s)` (the `IFF` rule, `iff::common`). Planning goes from the inside out, so nested calls see their arguments' widths.
- Since #258 the same hook casts the branches of a number-only `COALESCE`, `NVL`, `IFNULL` or `NVL2` to the common `DECIMAL` (`iff::common`) and wraps the call in `snowmock_nullable(x, flag)`, which reports the nullability Snowflake does (the last argument's, or either branch's for `NVL2`).
- `shift.rs` plans a `LAG` or `LEAD` whose default is not a literal (the engine takes only a literal) as `CASE WHEN <shift of TRUE> IS NULL THEN default ELSE <shift> END` over the same window, so the default applies only where the offset is outside the partition and a NULL value at the offset stays NULL (#194). With `IGNORE NULLS` the marker is NULL where the value is.
- `plan_widths.rs` widens `LAG` and `LEAD` with a default after planning: the engine types them as their first argument, and their window has no planner hook that sees the schema.
- The engine works out a `CASE`'s nullability from its conditions (`CASE WHEN n IS NOT NULL THEN n ELSE 0 END` is not nullable there). To report Snowflake's simpler rule, the hook passes the condition through `snowmock_iff_condition`, which returns it unchanged and which the engine's analysis can't see into.
- **Nested calls** (`lazy.rs`, #367). The engine plans `COALESCE(a, b)` and `NVL` as `CASE WHEN a IS NOT NULL THEN a ELSE b END` and `a BETWEEN b AND c` as `a >= b AND a <= c`, with `a` twice, and reads each condition of a `CASE` two or three times to tell whether the result can be NULL. An `a` that held such calls doubled at each level, or took up to four times as long. An argument now keeps the engine's form only until conditionals are nested two deep in it, so ordinary statements have the same plans as before. From then on:
  - `COALESCE` and `NVL` stay calls with each argument once, and so does a `BETWEEN`, except one that is itself a side of a `WHERE` or `ON` condition: its two halves are separate conditions there, evaluated in the order that [casts](casts.md) describes.
  - A nested condition `c` of a `CASE` or `NVL2` becomes `c IS NOT DISTINCT FROM true`, which is never NULL, so the engine doesn't look into it, unless that would change the reported nullability. It isn't a function, because the engine's filter pushdown moves a condition that calls one behind the others, which may rely on it. For the same reason the pushdown gets a `BETWEEN` as a range.
  - The engine evaluates all arguments of a call for every row. So after the plan is optimized, and before it becomes a physical one, `lazy::bind` replaces each of these calls with one that takes the columns they read, holds the planned arguments, and evaluates each argument only for the rows that need it. `COALESCE(a, 1 / b)` still divides only where `a` is NULL.
  - The copy of such a condition that runs below a join (`guard.rs`, [casts](casts.md)) must keep each row on which the condition fails, and only those rows. So it follows the same rule: an argument that would fail counts only where it is needed.

## DECODE

`DECODE(expr, search1, result1, …[, default])` is a conditional (#193). The query rewrite turns it into `CASE WHEN expr IS NOT DISTINCT FROM search1 THEN result1 … ELSE default END` (a NULL matches a NULL, the first match wins, no default gives NULL), which is typed and evaluated as any `CASE` above. Recorded on Snowflake (2026-12-19): `DECODE(1, 1, 'a')` is `VARCHAR(134217728)` (no `ELSE`, like `CASE`), `DECODE(TRUE, TRUE, 'abc'::VARCHAR(20), 'u'::VARCHAR(5))` is `VARCHAR(20)`, `DECODE(1, 1, 1, 2, 1.5)` is `NUMBER(2,1)`, `DECODE(1, 1, NULL, 2, NULL)` is `VARCHAR(0)`, and it is nullable under the `CASE` rule. `DECODE()`, `DECODE(x)` and `DECODE(x, y)` fail with `000938` (SQLSTATE `22023`, "not enough arguments … expected 3"). The engine's own `decode(binary, format)` is replaced by a planner (`decode.rs`) that raises that error.

That `CASE` writes `expr` once for each search value, so a `DECODE` nested in its first argument doubled or more at each level (#377). With more than one search value, the rewrite writes `snowmock_decode(expr, …)` instead in two cases: `expr` holds a `CASE` or a `DECODE` and more than 40 expressions, or it has a new value each time (`RANDOM()`, a sequence) and not every search value is a literal. `decode.rs` then plans the `CASE` over a stand-in for `expr`, and `lazy::bind` evaluates `expr` once for each row and hands the value to the `CASE`. A shorter `expr` is planned as before. A volatile one whose search values are all literals becomes `CASE expr WHEN search1 …`, which evaluates it once too.

## Differences

- A number with a boolean fails with `SNOWMOCK-0001` (Snowflake gives `BOOLEAN`).
- Strings beside `TIME`, `BINARY` or semi-structured values, beside two of numbers, booleans and dates at once, or as a `LAG`/`LEAD` default, follow the engine.
- A string with too many digits for the result fails with `100039` (Snowflake: `400109`).
- A literal written with an exponent counts as `NUMBER(18,5)`: `IFF(c, i, '1e2')` is `NUMBER(38,5)` (Snowflake: `NUMBER(38,0)`).
- A branch cast that overflows the result type at planning time, such as `IFF(c, 99999999999999999999999999999999999999, 0.5)` (`NUMBER(38,1)`), fails with `100046` as Snowflake does, but whichever branch is taken: Snowflake fails only when that branch is taken (#176). A plain overflowing cast (`99999999999999999999999999999999999999::NUMBER(38,1)`) fails the same way.
- Error messages show `[IFF]` where Snowflake echoes the call as written.
- `DECODE` is planned as a `CASE`, so a search value compares with the engine's rules: `DECODE(1, '1', …)` matches, but a boolean beside a number (`DECODE(TRUE, 1, …)`, a match on Snowflake) fails with `SNOWMOCK-0001`. A call with fewer than three arguments fails with `000938` but names `[DECODE]` where Snowflake echoes the call as written (#193).
- Where `DECODE` evaluates a long first argument once, an argument that a later step retypes, such as a `TIMESTAMP_LTZ` in some conditionals, is refused with `SNOWMOCK-0001`.
- A subquery in a branch that is never taken isn't run when the engine can tell so. In a `CASE … IS NULL` that is always false, it can't if a condition of that `CASE` has two nested conditionals and constants reduce it to fewer, as in `IFF(CASE WHEN CASE WHEN IFNULL(-3, r) > 1 THEN 2.5 ELSE r END > 1 THEN r ELSE -3 END IS NULL, (SELECT …), q)`. The same goes for an `NVL2` whose first argument is such a `CASE`. A subquery that fails then fails the statement (#380).
- `UPPER`, `||`, `GREATEST`, `LEAST` and `NULLIF` over a conditional have Snowflake's lengths ([casts](casts.md), #192). A string function without a recorded rule reports the engine's `VARCHAR(16777216)`, never narrower than the values.

## Try it

```sql
SELECT IFF(TRUE, 1, 1.5), IFF(NULL, 'yes', 'no'), IFF(1 > 0, 1, 1/0);  -- 1.0 NUMBER(2,1), 'no', 1.000000
SELECT IFF(1, 'yes', 'no');                                             -- 001044
SELECT IFF(TRUE, 1);                                                    -- 000938
SELECT DECODE(NULL, 1, 'a', NULL, 'b', 'c'), DECODE(1, 2, 'a');         -- 'b', NULL (VARCHAR(134217728))
SELECT DECODE(1, 2);                                                    -- 000938
```
