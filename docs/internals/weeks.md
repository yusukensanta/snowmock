# Weeks

`DATE_TRUNC`, `DAYOFWEEK`, `WEEK`, `WEEKOFYEAR`, `YEAROFWEEK` and their ISO forms. Recorded on Snowflake 2026-12-23 (#255).

## How Snowflake does it

Two session parameters shape the week functions: [`WEEK_START` and `WEEK_OF_YEAR_POLICY`](https://docs.snowflake.com/en/sql-reference/functions-date-time#calendar-weeks-and-weekdays).

- A week starts on the day `WEEK_START` names: 1 Monday to 7 Sunday. The default, 0, starts weeks on Monday too.
- `DAYOFWEEK` is 1 on the first day of the week, up to 7. With `WEEK_START = 0` it is 0 for Sunday to 6 for Saturday instead, whatever the policy.
- With `WEEK_OF_YEAR_POLICY = 0` (the default) a week belongs to the year that holds its fourth day, as in ISO 8601: `YEAROFWEEK` is that year and `WEEK` counts its weeks from 1.
- With `WEEK_OF_YEAR_POLICY = 1` weeks are cut at New Year: `YEAROFWEEK` is the date's own year and week 1 is the week holding January 1. A year can then reach week 54 (2024-12-31 with `WEEK_START = 2`).
- `DAYOFWEEKISO`, `WEEKISO` and `YEAROFWEEKISO` ignore both parameters: Monday is 1 and weeks are ISO weeks. There is no `DAYOFWEEK_ISO` or `WEEK_ISO` function (`002139`); those spellings are part names of `DATE_PART` and `EXTRACT`.
- The functions take a `DATE`, `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ` (read in the session zone) or `TIMESTAMP_TZ`. The result is `NUMBER(2,0)`, or `NUMBER(4,0)` for the year, and nullable only when the argument is. An untyped `NULL` gives a `NULL` `VARCHAR`. A string, number or boolean fails with `002016` (the message names `EXTRACT`), a `TIME` with `001008`.
- `DATE_TRUNC(part, value)` takes the parts, aliases and values of [`TRUNC`](casts.md) and gives the same results and types. The part is a string literal or a word, quoted or not (`DATE_TRUNC(week, d)`), which wins over a column of that name; a qualified column, of any qualifier, gives its last name (`DATE_TRUNC(t.week, d)`). The arguments can't be swapped. Errors are `002150` for another expression as the part, `002151` for an unknown part, `002152` for a part a `TIME` has no use for and `002016` for a value of another type. `DATETRUNC` is not a function.

## How snowmock does it

The service fills `StatementTime` with the session's `WEEK_START` and `WEEK_OF_YEAR_POLICY` for each statement. In `snowmock-exec`, `week.rs` registers the week functions and checks their arguments when a call is planned, and `date_trunc.rs` replaces the engine's `date_trunc` with the function `TRUNC` uses.

## Differences

- `TIMESTAMP_TZ` arguments fail with `SNOWMOCK-0001` (#221).
- `YEAR`, `MONTH`, `DAY`, `QUARTER` and the other functions of that family are not implemented.
- `DATE_PART` and `EXTRACT` are the engine's own and don't read these parameters.
- With the arguments swapped, a value that is an expression (`DATE_TRUNC(TO_DATE('2024-05-17'), week)`) fails with `002150`, where Snowflake reports `week` as an invalid identifier (`000904`). With a column as the value the errors match: `000904`, or `002016` for a column `d` (an alias of `DAY`) beside a column `week`.
- A `TRUNC` or `DATE_TRUNC` result outside the range of nanoseconds (about 1677-09-21 to 2262-04-11) fails with `SNOWMOCK-0001`; Snowflake holds it (#228).

## Try it

```sql
ALTER SESSION SET WEEK_START = 7, WEEK_OF_YEAR_POLICY = 1;
SELECT DAYOFWEEK(d), WEEK(d), YEAROFWEEK(d), DATE_TRUNC('week', d)
FROM (SELECT TO_DATE('2024-12-31') AS d);  -- 3, 53, 2024, 2024-12-29
```
