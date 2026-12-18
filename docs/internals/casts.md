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

- A function that needs an integer (a position, count or scale) takes any `NUMBER` and rounds it half away from zero, as a cast to `INT` does (recorded 2026-12-15, #156): `SUBSTR('abcd', 2.5)` is `'cd'`, `LPAD('abc', 5.5, 'x')` is `'xxxabc'`, and an `INT` column works anywhere an integer literal does. A value out of range does what the function makes of it:
  - `SUBSTR`, `LEFT` and `RIGHT` accept any value: `SUBSTR('abcd', 1e20::NUMBER(38,0))` is `''` and `LEFT('abc', 1e20::NUMBER(38,0))` is `'abc'`.
  - `LPAD`, `RPAD`, `ROUND` and `TRUNC` need 32 bits: a value past 64 bits fails with `100038` / `22018` (`Numeric value '100000000000000000000' is not recognized`), one past 32 bits with `100039` / `22003` (`Numeric value '2147483648' is out of range`).
  - `REGEXP_COUNT` and `REGEXP_INSTR` take 64 bits: a position or occurrence past them fails with `100038`, and a larger one than the string has gives 0.
  - `REPEAT` fails with `100046` when the count times the string's length is past 32 bits. The message's type is `FIXED[SB4](p,0)` with `p` the count's precision plus 18, at most 38.
  - `SPLIT_PART` rejects at compile time (`001016`) a constant part number that isn't an integer or is past 32 bits: `SPLIT_PART(s, ',', 2.5)` fails, but `2.0` works.
  - `CHR` fails with `100062` for a code point it can't encode.
- `SUBSTR` reads a position of 0 as 1 and counts a negative position back from the end, characters for a string and bytes for a binary value (recorded 2026-12-16, #182): `SUBSTR('abcd', -2)` is `'cd'` and `SUBSTR('abcd', -3, 2)` is `'bc'`. A negative position that reaches before the first character gives `''` (`SUBSTR('abcd', -5)`, `SUBSTR('abcd', -5, 2)`); it is not moved to the start. A length of 0 or less gives `''`, and so does a `LEFT` or `RIGHT` count of 0 or less.
- `TRUNCATE` is another name for `TRUNC` (recorded 2026-12-16, #185): `TRUNCATE(1.567, 1)` is `1.5`, as `TRUNC(1.567, 1)` is, and the column is named as written. An integer argument is handled as for `TRUNC`.
- `ROUND`, `TRUNC` and `TRUNCATE` over a number type their result from the input's `NUMBER(p,s)` and the scale `k` (recorded 2026-12-16 and 2026-12-19, #197). `snowmock-exec` (`round_types.rs`) plans them as the engine's function cast to that type:
  - A constant scale (a plain literal, `-2` and `1.0` included) of `s` or more changes nothing: `TRUNC(1.5, 40)` is `NUMBER(2,1)`.
  - A smaller one has scale `max(k, 0)` and precision `min(38, max(p + 1, s + 1 - k))`: `TRUNC(1.567, 1)` is `1.5`, `NUMBER(5,1)`, `TRUNC(1567, -2)` is `1500`, `NUMBER(5,0)`, and `TRUNC(123.4, -5)` is `0`, `NUMBER(7,0)`. Without a scale, `k` is 0. An integer literal is `NUMBER(d,0)` for its `d` digits, so `TRUNC(5)` is `NUMBER(1,0)`.
  - Any other scale keeps the input's scale `s`, with precision 18 for an input of up to 11 digits, else 38: a column, `1 + 1`, a cast (`1::NUMBER(10,0)`) and a fraction (`2.5`, rounded half away from zero to 3) all count, so `TRUNC(1.567, 2.5)` is `1.567`, `NUMBER(18,3)`, and `TRUNC(1.567, 1.9)` is `1.560`.
  - A `FLOAT` input gives a `FLOAT`. A `NULL` input or scale gives a `NULL` the client sees as `VARCHAR`.
  - A string literal is a number (`TRUNC('1.567', 1)` is `1.5`, `NUMBER(19,1)`: the string is `NUMBER(18,3)` at least, as in arithmetic); without a scale it is a `FLOAT`. One that isn't a number fails with `100038`.
  - `ROUND` follows the same rule, an integer input included (`ROUND(1567, -2)` is `1600`, `NUMBER(5,0)`).
- `TRUNC` and `TRUNCATE` also cut a date, time or timestamp to a part: `TRUNC(<value>, '<part>')` (recorded 2026-12-19, #198). `snowmock-exec` (`date_trunc.rs`) plans a call whose first argument is one of those types as an engine function; numbers keep the path above.
  - The part is a string literal, in any case, with no spaces around it (`' month'` is not a part). A column, an expression such as `UPPER('month')`, a number and a bare identifier are not accepted: a non-literal fails at compile time with `002150` / `42601` (`Date/time component [...] for function TRUNC needs to be an identifier or a string literal.`; Snowflake names the written function, `TRUNCATE` included, and shows the expression as it rewrote it). An unknown name fails with `002151` / `22023` (`['woy'] is not a valid date/time component for function TRUNC.`). All three are compile errors, so they fail even where no row is read. A `NULL` part gives a `NULL` `VARCHAR`; a `NULL` date gives a `NULL` of its type.
  - Parts and their aliases: `YEAR` (`Y`, `YY`, `YYY`, `YYYY`, `YR`, `YRS`, `YEARS`), `QUARTER` (`Q`, `QTR`, `QTRS`, `QUARTERS`), `MONTH` (`MM`, `MON`, `MONS`, `MONTHS`), `WEEK` (`W`, `WK`, `WEEKS`), `DAY` (`D`, `DD`, `DAYOFMONTH`, `DAYS`), `HOUR` (`H`, `HH`, `HR`, `HRS`, `HOURS`), `MINUTE` (`M`, `MI`, `MIN`, `MINS`, `MINUTES`), `SECOND` (`S`, `SEC`, `SECS`, `SECONDS`), `MILLISECOND` (`MS`, `MSEC`, `MSECS`, `MSECONDS`, `MILLISECON`, `MILLISECONDS`), `MICROSECOND` (`US`, `USEC`, `USECS`, `USECONDS`, `MICROSECONDS`) and `NANOSECOND` (`NS`, `NSEC`, `NSECS`, `NSECOND`, `NSECONDS`, `NANOSEC`, `NANOSECS`, `NANOSECONDS`). `WEEKOFYEAR`, `WOY`, `DAYOFWEEK`, `DOW`, `DOY`, `DAYOFYEAR`, `YEAROFWEEK`, `EPOCH_SECOND`, `TIMEZONE_HOUR` and the like are not parts of `TRUNC`, though `EXTRACT` takes them.
  - A `DATE` stays a `DATE`: a part below a day (`HOUR` to `NANOSECOND`) returns it unchanged. `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ`, `TIMESTAMP_TZ` and `TIME` keep their kind (snowmock: not `TIMESTAMP_TZ`), with scale 9 whatever the input's (`TRUNC(x::TIMESTAMP_NTZ(3), 'SECOND')` is `TIMESTAMP_NTZ(9)`). A result is not nullable unless its input is.
  - `WEEK` starts on Monday by default; `ALTER SESSION SET WEEK_START = 7` makes it Sunday (and `3` Wednesday), and `WEEK_OF_YEAR_POLICY` has no effect. `MILLISECOND` and `MICROSECOND` keep 3 and 6 fraction digits, `NANOSECOND` all of them. A timestamp before 1970 is cut toward the past (`1969-12-31 23:59:59.999` to `SECOND` is `23:59:59`).
  - `TIME` takes only `HOUR` and the parts below it; another real part fails with `002152` / `22023` (`[MONTH] is not a valid date/time component for function TRUNC and type TIME.`, the part in upper case), and an unknown name with `002151`.
  - `TIMESTAMP_LTZ` is cut by its wall-clock time in the session zone, and the result is the same instant of that zone: `2024-05-17 13:14:15.123 +0900` is `2024-05-16 21:14` in Los Angeles, so `DAY` gives `2024-05-16 00:00` there and `2024-05-17 00:00` in UTC; `HOUR` in Kolkata gives `09:00 +0530`. The cut is made on the wall clock for every part, so on the night Los Angeles repeats 01:00-02:00 the second `01:30` cut to `HOUR` (or `MINUTE`) is `01:00` (`01:30`) of the first pass, an hour earlier. A `TIMESTAMP_TZ` is cut by its own wall clock and keeps its offset (`2024-05-17 13:14:15 +0530` to `YEAR` is `2024-01-01 00:00:00 +0530`).
  - A string where a date is expected fails with `002016` (`Function TRUNC does not support VARCHAR(10) argument type`), a boolean the same; a number with a part name fails with `100038` (`Numeric value 'month' is not recognized`). One argument fails with `001044`, three with `000939`.
  - `snowmock-exec` reads a timestamp's wall clock in `StatementTime.time_zone`, the session's `TIMEZONE`.
- `REPEAT`, `LPAD` and `RPAD` fail with `100078` / `22000` (`String '(padded string)' is too long and would be truncated`) when their result would be longer than 134217728 characters, Snowflake's longest string (recorded 2026-12-16, #184). Characters count, not bytes: `REPEAT('é', 134217728)` works. `REPEAT` counts the string's length times the count, so `REPEAT('', 200000000)` is `''`. `LPAD` and `RPAD` count the length asked for, even with an empty pad. A row whose result is NULL doesn't fail, and neither does a query whose rows are all filtered out.
- String and binary casts keep their length (recorded 2026-12-15):
  - `x::VARCHAR(n)` is `VARCHAR(n)`, and so are `CHAR(n)`, `STRING(n)` and `NVARCHAR(n)`. `CHAR` without a length is `CHAR(1)`.
  - A cast to `VARCHAR`, `STRING` or `TEXT` without a length is `VARCHAR(134217728)`, though a table column declared that way is `VARCHAR(16777216)`. Likewise `BINARY` is `BINARY(67108864)` in a cast and `BINARY(8388608)` in a table.
  - A string with more characters than the length fails with `100078` / `22000`: `String 'abcdef' is too long and would be truncated`. Characters count, not bytes, and trailing spaces count too. A number, boolean or date is checked as its text (`123456::VARCHAR(3)` fails). `TRY_CAST` gives NULL instead.
  - A binary value with more bytes than the length fails with `100145` / `22000`: `Binary value '41424344' is too long and would be truncated`.
  - A string cast to `BINARY` is read as hex (the default `BINARY_INPUT_FORMAT`), and its length isn't checked (`'4142'::BINARY(1)` gives two bytes). A string that isn't hex fails with `100115` / `22000`: `The following string is not a legal hex-encoded value: 'abc'`. Binary cast to `VARCHAR` is written as upper-case hex.
  - A `UNION` of two casts takes the longer length.
- Literals have the length of what they hold, in any query (recorded 2026-12-15): `'abc'` is `VARCHAR(3)` and `x'4142'` is `BINARY(2)`. An empty one has length 1, and a bare `NULL` is `VARCHAR(0)`. A `UNION` of literals takes the longest. Date, time and timestamp literals are `DATE`, `TIME(9)` and `TIMESTAMP_NTZ(9)`, not nullable.
- A cast to `TIME(n)` has scale `n`, and `TIME` alone is `TIME(9)`, whatever the input's scale (recorded 2026-12-16, #187). The value is truncated to `n` digits, not rounded: `'23:59:59.9999'::TIME(4)::TIME(0)` is `23:59:59`, and `CURRENT_TIME(3)::TIME` is `TIME(9)`. A plain cast is nullable when its input is; `TRY_CAST` is always nullable.
- A cast to `TIMESTAMP_NTZ(n)`, `TIMESTAMP_LTZ(n)` or `TIMESTAMP_TZ(n)` has scale `n` (`TIMESTAMP` alone is `TIMESTAMP_NTZ(9)`, the others `(9)`), not nullable (`TRY_CAST` is nullable), as recorded 2026-12-15 (#162). The value is truncated to `n` digits, not rounded (recorded 2026-12-19, #214): `'2024-01-02 03:04:05.9996'::TIMESTAMP_NTZ(3)` is `.999`, and `'…05.5'::TIMESTAMP_NTZ(0)` is `…05`. The same holds for LTZ and TZ.
- `TIMESTAMP_TZ` keeps the offset it is written with (recorded 2026-12-19, #214). `'2024-01-02 03:04:05 +01:00'::TIMESTAMP_TZ` is that wall time at `+01:00`, and drivers see it with that offset. The offset follows a space (`+01:00`, `Z`); `'2024-01-02T03:04:05-0800'` fails with `100035` / `22007`. A string without an offset, a date, and a `TIMESTAMP_NTZ` or `TIMESTAMP_LTZ` value take the session's offset (UTC to snowmock, `-08:00` in a `America/Los_Angeles` session on Snowflake). A `TIMESTAMP_TZ` cast on to `TIMESTAMP_TZ(n)` keeps its offset; to `TIMESTAMP_NTZ` it keeps the wall time, to `TIMESTAMP_LTZ` the instant. `TRY_CAST('x' AS TIMESTAMP_TZ)` is NULL.
- Drivers see precision 0 for `TIME` and timestamp columns, and none for other non-numeric types.

## How snowmock does it

- `snowmock-sql` (`query.rs`, `engine_cast`) rewrites each cast's target while it normalises a query. A fixed-point name becomes the engine's `DECIMAL(p,s)`. Those names are `NUMBER`, `DECIMAL`, `NUMERIC` and `DEC`, with or without precision, plus `INT` and the other integer names. Tables store numbers as `DECIMAL` too. The engine knows no `NUMBER`, reads bare `DECIMAL` as `(38,10)`, and truncates when it casts to an integer; `DECIMAL(p,s)` rounds and checks precision as Snowflake does. `FLOAT` and its synonyms become `DOUBLE`, since the engine reads `FLOAT` and `REAL` as 32-bit.
- An integer name casts on from `DECIMAL(38,0)` to the engine's 64-bit integer (`CAST(CAST(x AS DECIMAL(38,0)) AS BIGINT)`). The result is still reported as `NUMBER(38,0)`.
- The engine's functions take a 64-bit integer for a position, count or scale and reject a `DECIMAL`. `snowmock-exec` (`int_args.rs`) wraps those arguments of `SUBSTR`, `LEFT`, `RIGHT`, `LPAD`, `RPAD`, `REPEAT`, `ROUND`, `TRUNC`, `SPLIT_PART`, `CHR`, `REGEXP_COUNT` and `REGEXP_INSTR` in a function that rounds a number half away from zero and checks its range for that function. A constant argument is converted while the query is planned, so the function still sees a literal (the engine's `ROUND` takes its result scale from a literal scale). Other types pass through unchanged.
- The engine's `substr`, `left` and `right` read a zero or negative position or count as PostgreSQL does. `int_args.rs` turns a negative length or count into 0. It turns a `SUBSTR` position into the engine's, which needs each row's length for a negative one; a constant positive position stays a literal.
- `snowmock-exec` registers `truncate` as an alias of the engine's `trunc`. The alias keeps the name `trunc`, so `TRUNCATE`'s scale is wrapped as `TRUNC`'s is.
- The engine builds strings of up to 2 GB. `int_args.rs` checks the count of `REPEAT`, `LPAD` and `RPAD` and fails a row whose result would be too long before the function runs. A constant count that can't be too long isn't checked: one of 1 or less for `REPEAT`, up to 134217728 for `LPAD` and `RPAD`.
- `||` and `CONCAT` fail with `100078` / `22000` when their result would be longer than 134217728 characters (recorded 2026-12-17, #202). The message quotes the first 200 characters of the result and names `CONCAT` for `||` too: `String 'aaaa...' is too long and would be truncated in 'CONCAT'`. A row with a NULL argument is NULL and doesn't fail. `concat.rs` adds up each row's lengths before building the result: `CONCAT` runs the engine's function after the check, and `||` between two strings (or NULL) is planned as its own function, which joins them as the engine's operator does. Other operand types (`1 || 'a'`) keep the engine's operator and its missing limit.
- Both steps need each row's string. `int_args.rs` plans such a call as one engine function around the engine's own (`ReadOnce`): it gets the arguments evaluated, adjusts the position or checks the count, then runs the engine's function on the same values. A helper beside the function would take the string as a second copy, and the engine would evaluate it twice: a volatile string could differ between the two, since the engine's common-subexpression elimination skips volatile expressions (#204).
- The result column's name comes from the cast as written, before the rewrite (`'AB'::VARCHAR(10)`, `1.5::INT`).
- A cast to a string or binary type becomes an engine function (`query.rs`, `sized_cast`): `snowmock_cast_varchar(x, n, try)` or `snowmock_cast_binary(x, n, try)`, with the length the cast gives or implies. The engine's casts to text and bytes have no length. `snowmock-exec` (`sized.rs`) runs them. They check the length, read text as hex for `BINARY` and write bytes as hex for `VARCHAR`. They also put the length in the result field's metadata, which the result's column types read.
- A literal has no length in the engine either. Before a query runs, `snowmock-exec` (`literal.rs`) puts the length in the field metadata of each string, binary or `NULL` literal that a projection returns as it is or that the query groups by, using the same key as the sized casts. Metadata is part of a literal's name in the engine's plan, so an unaliased literal is aliased to its old name. The metadata follows the column through subqueries and CTEs. A query with a recursive CTE is left untagged, since its rows may grow past the anchor's literal.
- A cast to `TIME(n)` or `TIME` keeps the engine's cast to `TIME`, inside `snowmock_time_scale(…, n)` (`query.rs`, `time_cast`; `snowmock-exec`, `time_scale.rs`). The engine's `TIME` has no scale. The function cuts the value to `n` digits and puts `n` in the result field's metadata, under the key the current-time functions use. The rewrite runs after a cast's operand is rewritten, so the cast it adds isn't rewritten again.
- A string function's length comes from its arguments (recorded 2026-12-16 and 2026-12-19, #192, on `u VARCHAR(5)`, `s VARCHAR(20) NOT NULL`). `n` is the first argument's length, and a NULL or non-string argument counts as `VARCHAR(134217728)`:
  - `UPPER` is `3n` (`UPPER(s)` is `VARCHAR(60)`, `UPPER('abc')` is 9, `UPPER('')` is 3); `LOWER` is `n`. No result is longer than 134217728.
  - `SUBSTR`, `LEFT`, `RIGHT`, `TRIM`, `LTRIM` and `RTRIM` (also with a second argument) are `n`, whatever the position, count or characters: `SUBSTR(s, 2, 3)` is `VARCHAR(20)`, `LEFT('abc', 1)` is 3.
  - `||` and `CONCAT` add the arguments' lengths: `u || s` is 25, `CONCAT(u, s, 'abc')` is 28, `CONCAT(u)` is 5. A NULL (`u || NULL`) or a number (`CONCAT(u, 1)`) makes it 134217728.
  - `LPAD`, `RPAD`, `REPLACE` and `REPEAT` are always `VARCHAR(134217728)`.
  - `GREATEST` and `LEAST` take the longest argument's length (`GREATEST(u, s)` is 20), and `NULLIF(a, b)` the longer of the two, as `COALESCE` does: a NULL literal beside a string gives 134217728 and all NULLs give `VARCHAR(0)`. `NULLIF(NULL, u)` is `VARCHAR(0)`, whatever `u`'s length.
  - `snowmock-exec` (`text_lengths.rs`) tags each such call, after planning, with the engine function `snowmock_width` that the conditionals use (`widths.rs`), so the length rides in the field metadata under `snowmock.length`. It runs on projections and `GROUP BY` keys at any depth and keeps each call's name in the plan (as `literal.rs` does); a recursive query is left alone. Binary arguments (`b || b`, `SUBSTR` of a binary value) are not sized.
- A table column carries its declared length (or a `TIME` or `TIMESTAMP_LTZ` column its scale) in its field metadata, under the same keys (`snowmock-exec`, `widths.rs`, `declared`). A `UNION` column gets the widest of its branches' lengths or scales, counting a branch without one as its type's default (`plan_widths.rs`, `widest`): the engine keeps only one branch's metadata. Snowflake does the same, in either order (recorded in #191). `INTERSECT` and `EXCEPT`, which the engine plans as semi and anti joins keeping the left side's metadata, widen the same way. A recursive CTE is the exception: a recursive step may grow past the anchor's length (`v || 'b'`), and the engine requires both terms' fields to have the same metadata, so the same pass clears the length and scale from both terms' columns (`plan_widths.rs`, `cleared`). The pass also enters subqueries in expressions (`IN`, `EXISTS`, scalar subqueries).
- A cast to `TIMESTAMP_TZ(n)` becomes `snowmock_timestamp_tz(x, n, try)` (`snowmock-sql`, `timestamp_tz_cast`; `snowmock-exec`, `timestamp_tz.rs`), because the engine's cast to a timestamp drops an offset. The function reads the string, date or timestamp itself and returns a struct of the UTC instant and the offset in minutes, which the result conversion reads as `Value::TimestampTz` and `TIMESTAMP_TZ(n)`. The wire form is the instant, a space, and the offset plus 1440 (`snowmock-protocol`, `encode.rs`).
- `snowmock-exec` (`cast.rs`) reads a failed cast's Arrow error text back into Snowflake's code, SQLSTATE and message.

## Differences

- A cast to an integer name holds 64 bits in the engine: a value of more than 18 digits fails with `SNOWMOCK-0001`. On Snowflake it fits up to 38 digits.
- A `TIMESTAMP_TZ` value exists only as a cast's result: functions, comparisons, casts from it to other types and table columns of the type fail (follow-up issue).
- The session zone is always UTC, so a string without an offset, a date and a `TIMESTAMP_LTZ` or `TIMESTAMP_NTZ` value cast to `TIMESTAMP_TZ` get offset `+00:00`; Snowflake uses the session zone's offset at that wall time (`-08:00` in `America/Los_Angeles`, where an offset-less `TIMESTAMP_LTZ` string is also read in that zone).
- The offset forms snowmock reads after a space are `±hh:mm`, `±hhmm`, `±hh` and `Z`; only `±hh:mm` and `Z` are recorded. An ISO string with `T` and an offset glued on (`…T03:04:05-0800`) fails on Snowflake but the engine's reader may accept some forms.
- Integer arguments (#156):
  - A `FLOAT` or a string where a function needs an integer fails with `SNOWMOCK-0001` (`SUBSTR(s, f)`, `SUBSTR('abcd', '2')`). Snowflake rounds it.
  - `SUBSTR` of a binary value or a number fails with `SNOWMOCK-0001`, as the engine's `substr` takes only strings. Snowflake takes both.
  - `SPLIT_PART` takes any number, where Snowflake rejects a constant that isn't an integer with `001016`. A part number past 32 bits fails with `100038` or `100039` as for `LPAD`; Snowflake's behaviour for a column value isn't recorded.
  - `ROUND` and `TRUNC` don't check the scale's range at compile time: Snowflake fails a constant scale below -38 or past 32 bits with `001040`.
  - `REPEAT`'s `100046` message shows the count, where Snowflake shows the count times the string's length.
  - `CHR` of a value it can't encode fails with `SNOWMOCK-0001`, not `100062`.
- `ROUND`, `TRUNC` and `TRUNCATE` (#197):
  - The date, time and timestamp forms (`TRUNC(<date>, 'MONTH')`, #198) work for `DATE`, `TIME`, `TIMESTAMP_NTZ` and `TIMESTAMP_LTZ`, with these differences:
    - `WEEK` always starts on Monday; the session's `WEEK_START` is not read (#223).
    - A `TIMESTAMP_TZ` input is not cut: the value #214 added is not accepted by other functions yet, so the call fails in the engine.
    - The messages of `002151` and `002152` name `TRUNC` for a call written `TRUNCATE`, and the `002150` message shows the expression as the engine prints it.
    - A string, a boolean, one argument or three fail with the engine's errors, not `002016`, `001044` and `000939`.
  - A string column or expression (not a literal) and a `FLOAT` scale (`TRUNC(1.567, 1::FLOAT)`) fail with `SNOWMOCK-0001`. Snowflake reads a string column as about `NUMBER(18,5)`.
  - The result of a call with a constant `NOT NULL` input is nullable for `TRUNC`, as the engine's function is; Snowflake's is not.
  - A number literal with a fraction is typed by its digits (`0.5` is `NUMBER(1,1)`), where Snowflake keeps a leading `0` (`NUMBER(2,1)`), so `TRUNC(0.5)` is `NUMBER(2,0)` here and `NUMBER(3,0)` there.
  - A constant scale of -38 fails at run time with `100050` on Snowflake, and one below -38 at compile time with `001040`; snowmock gives 0 (see also above).
- In the `100046` message:
  - the value is shown at the target scale (`999.5::NUMBER(3,0)` shows `1000`, where Snowflake shows `999.5`);
  - a FLOAT source is shown as an integer where Snowflake writes `1e+10`;
  - the source counts as `{not null}` only for a constant the engine folded, and `{nullable}` otherwise.
  - a cast whose scaling overflows 38 digits (`99999999999999999999999999999999999999::NUMBER(38,1)`) shows the source value and `SB16`; the text there is recorded from the engine, not from Snowflake (#176).
- A recursive CTE's columns have no length or scale: a string column reports `VARCHAR(16777216)`, a binary one `BINARY(8388608)`, a `TIME` one `TIME(9)`, whatever the anchor's. A string literal returned as it is (`select 'abc' from r`) by a query with a recursive CTE also reports `VARCHAR(16777216)`.
- A string function not listed above (`INITCAP`, `REVERSE`, `REGEXP_REPLACE`, `SPLIT_PART`, …) reports the engine's `VARCHAR(16777216)`; Snowflake derives a length from its arguments (`INITCAP(s)` over a `VARCHAR(20)` is `VARCHAR(60)`, recorded #192). `LOWER('İ')` and other case mappings that grow a string can exceed the length reported for `LOWER`; Snowflake's result there is not recorded.
- A string function's length (`text_lengths.rs`) is computed only where a projection returns the call or a query groups by it. Inside an aggregate's arguments (`MAX(UPPER(u))`), a `ROLLUP`, `CUBE` or `GROUPING SETS` key, a filter or a sort key the engine's type stands. A cast to `VARCHAR(n)` with `n` over 16777216 isn't sized by the query rewrite, so `UPPER(x::VARCHAR(100000000))` takes the argument's own length.
- A cast in `INSERT … VALUES` that fails its length check fails with `100078`; Snowflake rejects it at compile time with `002014` (`Invalid expression … in VALUES clause`).
- Timestamps cast to `VARCHAR` are formatted by the engine (`2024-01-02T03:04:05`), not by Snowflake's output format parameters (`2024-01-02 03:04:05.000`). Dates and times match.
- `TO_NUMBER` and the other conversion functions are not implemented.

## Try it

```sql
SELECT 1.5::INT, -2.50::NUMBER(10,2), '12.345'::NUMBER(5,2), TRY_CAST('abc' AS NUMBER);
SELECT 'abc'::INT;           -- 100038
SELECT 123456::NUMBER(3,0);  -- 100046
SELECT 'ab'::VARCHAR(10), '4142'::BINARY, TRY_CAST('abcdef' AS VARCHAR(3));
SELECT 'abcdef'::VARCHAR(3); -- 100078
SELECT SUBSTR('abcd', 2.5), LPAD('abc', 5.5, 'x');  -- 'cd', 'xxxabc'
SELECT REPEAT('a', 2147483648);                      -- 100046
SELECT 'abc', x'4142', NULL, TIME '03:04:05' FROM t;  -- VARCHAR(3), BINARY(2), VARCHAR(0), TIME(9)
```
