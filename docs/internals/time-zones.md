# Time zones

`CONVERT_TIMEZONE`, and the conversions from a `TIMESTAMP_TZ`, which it gives. Recorded on Snowflake 2026-12-26 with 110 calls (`crates/service/tests/convert_timezone.txt`). How casts use the session's zone is in [casts](casts.md).

## How Snowflake does it

Reference: [CONVERT_TIMEZONE](https://docs.snowflake.com/en/sql-reference/functions/convert_timezone).

**`CONVERT_TIMEZONE(from, to, value)`** takes a wall clock in the first zone and gives the wall clock in the second, a `TIMESTAMP_NTZ(9)`.

- A `TIMESTAMP_LTZ` counts by its wall clock in the session's zone, whatever `from` says. A string loses its offset, and a `DATE` is its midnight. A `TIMESTAMP_TZ` is `001044`.
- A time that the clock skips takes the offset before the change, and one that it repeats is the earlier.

**`CONVERT_TIMEZONE(to, value)`** gives the instant with the offset of the zone, a `TIMESTAMP_TZ(9)`. A value without an offset is in the session's zone.

**Both**

- A zone is a name of the tz database in its own case: `UTC`, `Etc/GMT+1`, `PST8PDT`, `EST`. `utc`, `Z`, `PST` and `+09:00` are `100094`. The zone can come from a column.
- A `NULL` argument gives `NULL`, also beside an unknown zone.
- A `TIME` is `001010`, a number or a boolean `001044`. A `VARIANT` is read as a timestamp.

**From a `TIMESTAMP_TZ`**, `DATE`, `TIME`, `TIMESTAMP_NTZ` and `VARCHAR` take the wall clock with its own offset, and `TIMESTAMP_LTZ` takes the instant. Other types are `001007`, and the `TRY_TO_…` functions `001065`.

## How snowmock does it

`convert_timezone.rs` in `snowmock-exec`. The planner checks the call and casts the value to a `TIMESTAMP_NTZ` or a `TIMESTAMP_LTZ`; `ltz.rs` makes these casts in the session's zone. The function reads each row's zones and looks one up again only when its name changes.

`ltz.rs` also replaces the casts from a `TIMESTAMP_TZ`, which the engine doesn't have, as it does those from a `TIMESTAMP_LTZ`.

A call with constants is computed while the statement is planned, so a filter with it skips partitions.

## Differences

- The zones are those of the tz database 2025b, and later changes are missing (#527): `America/Vancouver` in January 2027 is an hour off, and so is `Africa/Casablanca` in July 2030 and later (recorded 2026-12-28).
- After 2099, where the tz database's changes end, summer time goes on by the rule of 2099, as on Snowflake (recorded 2026-12-28). `offset` in `date_trunc.rs` looks an instant up in a year from 2088 to 2099 that has the same days on the same weekdays. Up to v0.18.0 there was none after 2099.
- A `TIMESTAMP_TZ` holds its offset in whole minutes. For the offsets with seconds of before about 1970, its text is off by these seconds. So is its wall clock where it was made of another timestamp in a `VARIANT`, as on Snowflake: `'0001-01-01'::TIMESTAMP_NTZ::VARIANT::TIMESTAMP_TZ` is 58 seconds past midnight in Los Angeles, and midnight without the `VARIANT` (recorded 2026-12-28).
- Arguments with names (`source_timezone => …`) are another syntax error than Snowflake's `000945`. A cast of a `TIMESTAMP_TZ` to a number, a boolean or a `BINARY` is `SNOWMOCK-0001`, not `001007`.
- `SUBSTR` and most other functions of text don't take a `TIMESTAMP_TZ`; a cast to `VARCHAR` around it helps. What else fails with this type is in [casts](casts.md) (#221).

## Try it

```sql
ALTER SESSION SET TIMEZONE = 'America/Los_Angeles';
SELECT CONVERT_TIMEZONE('UTC', 'Asia/Tokyo', '2024-01-01 14:00:00'::TIMESTAMP_NTZ),   -- 2024-01-01 23:00:00.000
       CONVERT_TIMEZONE('Asia/Tokyo', '2024-01-01 14:00:00'::TIMESTAMP_LTZ),          -- 2024-01-02 07:00:00.000 +0900
       CONVERT_TIMEZONE('UTC', CURRENT_TIMESTAMP())::TIMESTAMP_NTZ;                   -- the time in UTC
```
