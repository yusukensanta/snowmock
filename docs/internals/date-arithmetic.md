# Date arithmetic

`DATEADD` and `DATEDIFF`, and their other names `TIMEADD`, `TIMESTAMPADD`, `TIMEDIFF` and `TIMESTAMPDIFF`, and `+` and `-` with an `INTERVAL`, and the calendar functions. Recorded on Snowflake 2026-12-26 with about 480 calls (`crates/service/tests/recorded_dates/date_add.txt`), and 131 for intervals (`interval.txt`).

## How Snowflake does it

References: [DATEADD](https://docs.snowflake.com/en/sql-reference/functions/dateadd), [DATEDIFF](https://docs.snowflake.com/en/sql-reference/functions/datediff), [interval constants](https://docs.snowflake.com/en/sql-reference/data-types-datetime#interval-constants).

**The part** is a string literal or a word, quoted or not, with the spellings that `DATE_TRUNC` takes (`yy`, `qtr`, `mm`, `wk`, `dd`, `hh`, `mi`, `ns`, …). The parts of `DATE_PART` that are no length of time, such as `dayofweek`, `weekiso` and `epoch`, are `002151`. Another expression is `002150`, a day or more with a `TIME` `002152`, and a `NULL` gives an untyped `NULL`.

**`DATEADD(part, amount, value)`**

- A `DATE` stays one for a day and more. With an hour and less, and for a string, the result is a `TIMESTAMP_NTZ`. The other types stay, with scale 9.
- The amount is rounded half away from zero (`1.5` months are 2), also from a string or a `FLOAT`. It has 32 bits for an hour and more (`100039`) and 64 below. A `VARIANT` is cast to a `NUMBER` of 9 or 18 digits (`100046`, or `100071` for a string in it), and is exact up to that.
- After months, quarters and years the day is cut to the month's last: January 31 plus a month is February 29.
- A `TIME` starts again at midnight.
- Days and weeks added to a `TIMESTAMP_LTZ` move the instant by 24 hours each, and then by the change of the zone's offset, so the wall clock stays. Months and more are added to the wall clock. Both are the same except for a time that the clock skips: in Los Angeles, `2024-03-09 02:30` plus a day is `01:30`, and `2024-11-10 02:30` minus eight months is `03:30`, both on March 10. Hours and less move the instant.
- A `TIMESTAMP_TZ` keeps its offset.

**`DATEDIFF(part, from, to)`**

- It counts how often the part starts between the two: `2023-12-31` to `2024-01-01` is a year. It is negative when `to` is earlier.
- A week starts on the day that `WEEK_START` names, and `WEEK_OF_YEAR_POLICY` doesn't matter: weeks aren't cut at New Year.
- For a day and more, each value counts by its own wall clock. Below that, both count by the offset of the first: `04:50 +0000` to `10:40 +0530` crosses an hour, `10:20 +0530` to `05:10 +0000`, the same two instants, doesn't.
- Beside a `TIMESTAMP_LTZ` or `TIMESTAMP_TZ`, a `DATE` or `TIMESTAMP_NTZ` is a time in the session's zone. A string is read as the type of the other value, and two strings as `TIMESTAMP_NTZ`. Beside a `TIMESTAMP_TZ` it has its own offset, or else the session's zone. A `VARIANT` counts as a string here, and as a number for `DATEADD`'s amount. A `TIME` with anything else is `001044`.
- The result is `NUMBER(9,0)`, `(18,0)` or `(38,0)`, by the part and the types: see `precision` in `date_add.rs`.

**`x + INTERVAL '1 day, 2 hours'`**, and `-`

- Each part of the text is a `DATEADD`, in the order written: `2024-01-31` plus `1 month, 1 month` is March 29, plus `2 months` March 31. So a `DATE` stays one unless a part is below a day, `0 hours` too.
- A part is a number, which can have a sign, a fraction and an exponent, and a unit with the names of `DATEADD`. Without a unit it is seconds. A comma goes between two parts, else `001003`. Another unit is `002130`.
- The interval comes second, and the value has to be a date, time or timestamp; a string isn't read as one (`001044`).

**`x + INTERVAL '1' DAY`**, with the unit outside the text, is a value of a type of its own.

- With `DAY` or less a `DATE` becomes a `TIMESTAMP_NTZ`; with `MONTH` and `YEAR` it stays a `DATE`. A day is 24 hours, so a `TIMESTAMP_LTZ` moves by the instant and not by the wall clock.
- The number is whole, but for `SECOND` (`260018`). `WEEK` and `QUARTER` are no such units.
- It can come first in a sum, and doesn't go with a `TIME` (`001044`).
- It is a value like others: `-INTERVAL '1' HOUR`, comparisons, `CASE` and `* 2` work, and one timestamp minus another gives one. The form with the unit in its text goes only after `+` and `-` (`001044`).

**Without an `INTERVAL`** (#540), a `DATE` plus or minus a number is that many days away, the number rounded half away from zero, and a number plus a `DATE` is the same. Two dates differ by a `NUMBER(9,0)`. A typed `NULL` counts as its type (`d + NULL::INT` is a `DATE`, `d - NULL::DATE` a number). Every other `+`, `-`, `*`, `/` or `%` with a date or time is `001044`: an untyped `NULL`, a `FLOAT`, a string, a `BOOLEAN`, a `VARIANT`, two dates added, a number minus a date, a number beside a timestamp or time, the difference of two times or of a date and a timestamp.

**Calendar functions** (#576, `recorded_dates/calendar.txt`). A value counts by its wall clock: a `TIMESTAMP_LTZ`'s in the session's zone, a `TIMESTAMP_TZ`'s by its own offset.

- **`LAST_DAY(x [, part])`** is a `DATE`, for a year, quarter, month (the default) or week, which ends the day before `WEEK_START`. It takes a date or timestamp alone (`002016`), and any other part is `002151`. A column is read as the name of a part (`002151`), and any other expression is `002150`.
- **`ADD_MONTHS(x, n)`** keeps the type of a date or timestamp, and reads a string or `VARIANT` as a `TIMESTAMP_NTZ`. `n` is rounded. From the last day of a month it goes to a last day (`2024-02-29` and one month are `2024-03-31`), where `DATEADD` keeps the day (`2024-03-29`).
- **`MONTHS_BETWEEN(a, b)`** is a `NUMBER(27,6)`: whole for the same day of two months or two last days, else with 31sts of a month for the days and the time of day between.
- **`NEXT_DAY` and `PREVIOUS_DAY(x, day)`** are the `DATE` strictly after or before. The day is read by its first two letters, after blanks (`100059`).
- **`DAYNAME` and `MONTHNAME`** are three letters, `VARCHAR(3)`.
- **`TIME_SLICE(x, n, part [, 'START' | 'END'])`** is the start of the slice of `x`, or of the next one: `n` years, quarters, months, weeks, days, hours, minutes or seconds, counted from 1970-01-01, weeks from the first day of its week. It takes a `DATE` (without the parts of a time, `002152`) or a `TIMESTAMP_NTZ` alone, and `n` is a whole number above 0.
  `n` can be any whole-number expression, checked in each row (`001008` below 1, NULL gives NULL); the part and `'START'` / `'END'` have to be written out (`002150`). Recorded 2026-12-28, #735.
- **`DATE_FROM_PARTS`, `TIME_FROM_PARTS`, `TIMESTAMP_…_FROM_PARTS`** round each part, which may be past its range: month 13 is the next January, a day 0 the last of the month before. A time wraps at midnight. `TIMESTAMP_FROM_PARTS` is `_NTZ_`, which also takes a date and a time. `_TZ_` takes a time zone as its eighth argument (`100094` for an unknown one).

## How snowmock does it

`date_add.rs` in `snowmock-exec`. The planner checks a call, gives its values the types above with casts, rounds the amount as other integer arguments are (`int_args.rs`), and plans a call of `snowmock_date_add` or `snowmock_date_diff`. These know the session's `TIMEZONE` and `WEEK_START` from the statement's `StatementTime`.

`DATEDIFF` keeps a `DATE` as it is and computes in 128 bits, because a `DATE` can be further away than a timestamp.

`snowmock-sql` writes an `INTERVAL` as `snowmock_interval(text, unit)`, except in a window's frame. A planner in `interval.rs` reads the text and plans the additions as `DATEADD` does.

A call with constants is computed while the statement is planned, `CURRENT_DATE()` included. So `d >= DATEADD(day, -7, CURRENT_DATE())` is a comparison with a constant, which skips partitions and rows as any other does.

## Differences

- `TIMESTAMP_FROM_PARTS` is `TIMESTAMP_NTZ`: a session can't set another `TIMESTAMP_TYPE_MAPPING` (#814).
- A timestamp more than about 246,000 years from 1970 fails with `SNOWMOCK-0001`, where Snowflake goes on to at least the year 2009999, and so does a `DATE` more than 5.8 million years away. The time between two timestamps fails so if one is outside 1677 to 2262 (#973); `DATEDIFF` takes them.
- **A date before year 1 that is computed from constants alone.** `DATEADD(DAY, -1, '0001-01-01'::DATE)::VARCHAR` is `0001-12-31` on Snowflake, which counts the years before Christ there, and `0000-12-31` here. Of a column both write `0000-12-31`, and `YEAR` is 0 in either case (recorded 2026-12-28).
- In `002150` the expression is shown as the engine names it. Messages about the number of arguments name the function alone, and the place in `001044` is line 0.
- An `INTERVAL` that isn't added to or subtracted from a date, time or timestamp fails with `SNOWMOCK-0001`, except in a comparison with the difference of two timestamps (#577): in another comparison, `CASE`, `COALESCE` or product, beside another one, in a cast (`'1 hour'::INTERVAL`), and on its own. So does one with two units (`'1-2' YEAR TO MONTH`), and adding more than 100 parts to one value, in one text or in several intervals. A table column can't have the type. The messages of `001003` and `260018` are shorter.
- A recursive CTE that adds `INTERVAL '1' DAY` to a `DATE` fails too, as the types of its two parts differ; what Snowflake does there isn't recorded.
- One timestamp minus another is no value here (#577): it can be compared (`=`, `<>`, `<`, `<=`, `>`, `>=`, `BETWEEN`) with an `INTERVAL` whose unit is outside its text where the subtraction is written there (not through a column or an aggregate, and no sequence or random value in a `BETWEEN`), or added back to a timestamp, but not selected, and two `TIMESTAMP_TZ` can't be subtracted. As a text or a number (`(a - b)::VARCHAR`, `a - b || ''`) it is `SNOWMOCK-0001` (#1281), where Snowflake writes `+1 03:04:05.600000000`, casts it to a `NUMBER` of seconds, and refuses it as an argument that is text (recorded 2026-12-28 and 2026-12-29). No column takes it: `INSERT … SELECT`, `UPDATE` and `MERGE` have Snowflake's errors (`001010` for a text, `002023` for every other type), and a `CREATE TABLE … AS SELECT`, an `INSERT` of several `VALUES` rows and an `INSERT ALL` of its source's column `SNOWMOCK-0001` (Snowflake: `001010` for a `CREATE TABLE`). `DIV0` over a date or time keeps the engine's answer. More than 106,751 days (about 292 years) at once is `SNOWMOCK-0001`, where Snowflake adds any number of 32 bits.

## Try it

```sql
ALTER SESSION SET TIMEZONE = 'America/Los_Angeles', WEEK_START = 7;
SELECT DATEADD(month, 1, '2024-01-31'::DATE),                        -- 2024-02-29
       DATEADD(hour, 25, '2024-02-28'::DATE),                        -- 2024-02-29 01:00:00.000
       DATEADD(day, 1, '2024-03-09 02:30:00'::TIMESTAMP_LTZ),        -- 2024-03-10 01:30:00.000 -0800
       DATEDIFF(week, '2024-05-18'::DATE, '2024-05-19'::DATE),       -- 1
       DATEDIFF(year, '2023-12-31'::DATE, '2024-01-01'::DATE);       -- 1
```
