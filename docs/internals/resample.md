# `RESAMPLE` (fidelity L2)

## How Snowflake does it

Everything here was recorded on 2026-12-30 and 2026-12-31. Documentation: [`RESAMPLE`](https://docs.snowflake.com/en/sql-reference/constructs/resample).

`<source> RESAMPLE (USING <column> INCREMENT BY <literal> [PARTITION BY …] [METADATA_COLUMNS …])` gives the rows of the source and adds rows where a step of the increment is missing.

- **Steps** run, in each partition, from the step of the smallest value of the column to the step of the largest. A step that no row has exactly gets a row, also when other rows belong to it: `1, 4, 5` by 3 adds `0` and `3`.
- **An added row** has the step in the `USING` column and the values of the columns that `PARTITION BY` names; every other column is NULL. A partition by an expression divides the rows, and adds no value.
- **A NULL** in the `USING` column keeps its row and adds nothing. NULL is a partition like any value.
- **The step of a number** is the multiple of the increment, cut toward zero. The increment is cast to the column's type first, so `1.5` acts as `2` on a whole number.
- **The steps of a `FLOAT`** are `s + i * increment` in FLOAT arithmetic, where `s` is the step of the smallest value and `i` runs to the number of increments up to the step of the largest, rounded. With `PARTITION BY`, `s` is the step of the smallest value of the whole source, and a partition has the points from the step of its own smallest value to that of its largest. Without it: over `0.7` and `0.9` by `0.1` it adds `0.6000000000000001`, `0.7000000000000001`, `0.8` and `0.9000000000000001`. `BUCKET_START` is the multiple of the increment, cut toward zero, also in an added row.
- **A `TIMESTAMP_LTZ` or `TIMESTAMP_TZ`** steps on the wall clock of the session's time zone, from the floor of the smallest value to that of the largest; a wall time that the clock skips moves past the gap, and one that it repeats is the earlier. An interval with an hour, minute or second adds elapsed time, its count rounded (halves up), so it can skip or repeat a wall time and end past the largest value; with `PARTITION BY` the steps start at the floor of the smallest value of all, as for a `FLOAT`. Days, weeks and months follow the wall clock. `BUCKET_START` is the floor of each value's own wall time. An added `TIMESTAMP_TZ` has the offset of the session's zone.
- **The step of a date or a `TIMESTAMP_NTZ`** is cut toward the past, from 1970-01-01; weeks from Monday 1969-12-29; months, quarters and years count months from January 1970.
- **Metadata columns** come last, in the order written: `BUCKET_START()`, the step that the row belongs to (NULL where the value is), and `IS_GENERATED()`, true in an added row. Without an alias they have the function's name. A name can be taken already: the columns are both there, and reading one by name is `002028`.
- **An interval** is a text: `'5 minute'`, `'1 day, 2 hour'`, `'2'` (seconds). A fraction of a part is cut off. Weeks, months with quarters and years, and days with smaller parts don't mix.
- **Names.** The column of `USING` has no qualifier. The result has no name of the source: after the clause `t.a` is `000904`, and only an alias behind it qualifies a column.
- **Errors** are `009952` to `009959` for the type of the column and the increment, `000904` for an unknown column and `002028` for a source with two columns of one name.

## How snowmock does it

The parser doesn't know the clause, so `snowmock_sql` (`resample.rs`) writes it in the tokens as an `UNPIVOT` of a name of its own, and then replaces that with a subquery over the columns of the source, as for [`PIVOT`](pivot.md). The subquery reads each row's neighbours with `LAG` and `LEAD` in the order of the column, and unnests a list from `snowmock_resample` (`snowmock_exec`): the row itself, and each step to add behind it. The source is read once, and the column types stay.

## Differences

- **An argument** of a metadata function, which Snowflake takes, is `SNOWMOCK-0001`.
- **Time zones.** The rules for `TIMESTAMP_LTZ` and `TIMESTAMP_TZ` were recorded in America/Los_Angeles, Europe/London and America/Santiago, over years with whole-hour offsets and one change of the clock in spring and one in autumn. Not recorded: a change of another size, and times before a zone had a standard offset.
- **A million rows.** Adding more than a million rows for one batch of source rows is `SNOWMOCK-0002`. Snowflake adds them.
- **Wide rows.** Each added row is made from a copy of the row before it, so a long value in that row counts for each one. A gap after such a row can be `SNOWMOCK-0001` (more than 2 GB in a batch) below a million rows; a subquery that leaves the column out avoids it.
- **In a correlated subquery** the clause fails with `SNOWMOCK-0001`.
- **An interval part of a billion or more** is `SNOWMOCK-0001`. Snowflake refuses it with another message.
- **A source in brackets** that is no subquery (`(t)`, `TABLE(…)`) is `SNOWMOCK-0001`, as is a source whose columns aren't known.
- **A `FLOAT`** that is NaN, infinite or 2^53 or more increments from zero is `SNOWMOCK-0001`.
- **An alias named like the `USING` column** on an expression over it, as `SELECT TO_VARCHAR(at) AS at … FROM r RESAMPLE (USING at …)`, gave NULL in the added rows on Snowflake (seen with `PARTITION BY` and a NULL in `at`, not with every such query). snowmock gives the step.
- **`$n`** in `PARTITION BY` is `SNOWMOCK-0001`.
- **An interval** that cuts to zero, such as `'0.5 second'`, is `009958`; Snowflake fails with a message about a slice length.

## Try it

```sql
create or replace table readings (at timestamp_ntz, sensor varchar, value int);
insert into readings values ('2024-01-01 00:00', 'a', 1), ('2024-01-01 00:03', 'a', 4);
select * from readings resample (using at increment by interval '1 minute' partition by sensor)
order by sensor, at;
```
