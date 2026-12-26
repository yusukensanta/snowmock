# Weeks

`DATE_TRUNC`, `DATE_PART`, `EXTRACT`, `DAYOFWEEK`, `WEEK`, `WEEKOFYEAR`, `YEAROFWEEK` and their ISO forms, and `YEAR`, `QUARTER`, `MONTH`, `DAY`, `DAYOFMONTH`, `DAYOFYEAR`, `HOUR`, `MINUTE` and `SECOND`. Recorded on Snowflake 2026-12-23 (#255, #293) and 2026-12-26 (#293).

## How Snowflake does it

Two session parameters shape the week functions and the week parts: [`WEEK_START` and `WEEK_OF_YEAR_POLICY`](https://docs.snowflake.com/en/sql-reference/functions-date-time#calendar-weeks-and-weekdays).

- A week starts on the day `WEEK_START` names: 1 Monday to 7 Sunday. The default, 0, starts weeks on Monday too.
- `DAYOFWEEK` is 1 on the first day of the week, up to 7. With `WEEK_START = 0` it is 0 for Sunday to 6 for Saturday instead, whatever the policy.
- With `WEEK_OF_YEAR_POLICY = 0` (the default) a week belongs to the year that holds its fourth day, as in ISO 8601: `YEAROFWEEK` is that year and `WEEK` counts its weeks from 1.
- With `WEEK_OF_YEAR_POLICY = 1` weeks are cut at New Year: `YEAROFWEEK` is the date's own year and week 1 is the week holding January 1. A year can then reach week 54 (2024-12-31 with `WEEK_START = 2`).
- `DAYOFWEEKISO`, `WEEKISO` and `YEAROFWEEKISO` ignore both parameters: Monday is 1 and weeks are ISO weeks. There is no `DAYOFWEEK_ISO` or `WEEK_ISO` function (`002139`); those spellings are part names of `DATE_PART` and `EXTRACT`.
- The functions take a `DATE`, `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ` (read in the session zone) or `TIMESTAMP_TZ`; `HOUR`, `MINUTE` and `SECOND` take a `TIME` and no `DATE`, the others no `TIME` (`001008`). The result is nullable only when the argument is. An untyped `NULL` gives a `NULL` `VARCHAR`. A string, number, boolean, binary or `VARIANT` fails with `002016` (the message names `EXTRACT`).
- `DATE_PART` and `EXTRACT` know the same parts under many spellings (`yy`, `dow`, `weekofyear`, `tzh`, …; the list is in `date_part.rs`), and also `nanosecond`, `epoch_second`, `epoch_millisecond`, `epoch_microsecond`, `epoch_nanosecond`, `timezone_hour` and `timezone_minute`. Names such as `millisecond`, `isodow`, `timezone` or `century` are rejected.
- The part is a string literal or a word, quoted or not, which wins over a column of that name; a qualified column gives its last name. Another expression fails with `001006`, a `NULL` part gives `NULL`, and a number fails with `001008`.
- Result types: `NUMBER(4,0)` for the year parts and `dayofyear`; `NUMBER(2,0)` for the other calendar and clock parts; `NUMBER(9,0)` for `nanosecond` and the offset parts; `NUMBER(18,0)` for `epoch_second` and `NUMBER(38,0)` for the other epochs.
- A `DATE` has the calendar parts and `epoch_second`; a `TIME` only `hour`, `minute`, `second` and `nanosecond`; timestamps have all. A part the type lacks, or an unknown one, is `001008`.
- A `TIMESTAMP_LTZ` is read as the wall clock of the session zone, while its epochs count from the instant. The offset parts give that zone's offset at the instant, both negative west of Greenwich, and 0 for a `TIMESTAMP_NTZ`. Epochs before 1970 are rounded toward the past, and `nanosecond` is the fraction of the second alone.
- A string, number, boolean or `VARIANT` given to `DATE_PART` or `EXTRACT` fails with `002016`, like the functions. `DATEPART` is not a function.
- A `TIMESTAMP_TZ` is read by the wall clock of its own offset, which `TRUNC` and `DATE_TRUNC` keep.
- `DATE_TRUNC(part, value)` takes the parts, aliases and values of [`TRUNC`](casts.md) and gives the same results and types. The part is a string literal or a word, quoted or not (`DATE_TRUNC(week, d)`), which wins over a column of that name; a qualified column, of any qualifier, gives its last name (`DATE_TRUNC(t.week, d)`). The arguments can't be swapped. Errors are `002150` for another expression as the part, `002151` for an unknown part, `002152` for a part a `TIME` has no use for and `002016` for a value of another type. `DATETRUNC` is not a function.

## How snowmock does it

The service fills `StatementTime` with the session's `TIMEZONE`, `WEEK_START` and `WEEK_OF_YEAR_POLICY` for each statement. In `snowmock-exec`, `week.rs` reads the fields, registers the named functions and checks their arguments when a call is planned, and `date_trunc.rs` replaces the engine's `date_trunc` with the function `TRUNC` uses.

`date_part.rs` registers a function under the engine's name `date_part`, to which the engine also plans `EXTRACT`, and which replaces the engine's own altogether. Nothing is rewritten before planning, so the planner treats it like any function call in `GROUP BY`, `GROUPING` and subqueries.

## Differences

- `EXTRACT` errors name `DATE_PART`, and a part written as a word is reported in capitals.
- `EXTRACT('year' FROM d)` and `EXTRACT("year" FROM d)` give the year, where Snowflake fails (`001003` and `001008`).
- A part that is an expression, and a wrong number of `DATE_PART` arguments, fail with `SNOWMOCK-0001`, where Snowflake reports `001006` and a syntax error.
- `DATE_PART` over an interval fails with `SNOWMOCK-0001`; Snowflake's answers aren't recorded.
- An unknown function is named once (`Unknown function DATEPART.`), where Snowflake's message names it twice.
- The arity errors of the named functions don't list the arguments inside the brackets as Snowflake's message does.
- A part is a `NUMBER`, where the engine's was an integer, so some statements that ran before fail now. Snowflake rejects each of them too, mostly with another code: a part compared or combined with a `DATE` (`=`, `IN`, `BETWEEN`, `CASE`, `IFF`, `GREATEST`, `NULLIF`, set operations), cast or inserted to `DATE` or `BINARY`, used as a condition (`CASE WHEN` a part), and `BIT_AND` or `BIT_OR` of one part.
- For the same reason a part no longer works where the engine wants one of its own integers in a function Snowflake doesn't have: `TO_UNIXTIME`, `FROM_UNIXTIME`, `SUBSTR_INDEX` and `OVERLAY … FROM`.
- The zone offsets of a `TIMESTAMP_LTZ` ignore summer time after 2099: in `America/Los_Angeles`, `HOUR` of a July 2100 value is one less than Snowflake's and `timezone_hour` is `-8`, not `-7`.
- A `TRUNC` or `DATE_TRUNC` result outside the range of nanoseconds (about 1677-09-21 to 2262-04-11) fails with `SNOWMOCK-0001`; Snowflake holds it (#228).

## Try it

```sql
ALTER SESSION SET WEEK_START = 7, WEEK_OF_YEAR_POLICY = 1;
SELECT DAYOFWEEK(d), WEEK(d), YEAROFWEEK(d), DATE_TRUNC('week', d)
FROM (SELECT TO_DATE('2024-12-31') AS d);  -- 3, 53, 2024, 2024-12-29

ALTER SESSION SET TIMEZONE = 'Asia/Kolkata';
SELECT DATE_PART(dow, l), EXTRACT(hour FROM l), YEAR(l), DATE_PART(tzm, l)
FROM (SELECT '2023-12-31 20:45:56 +0000'::TIMESTAMP_LTZ AS l);  -- 2, 2, 2024, 30
```
