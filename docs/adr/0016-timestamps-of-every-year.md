# ADR 0016: Timestamps are 16 bytes of nanoseconds, so that every year fits

Status: accepted (2026-12-27); all steps are done (#973)

## Context

The engine holds a `TIMESTAMP_NTZ` and a `TIMESTAMP_LTZ` as an Arrow timestamp: nanoseconds in 64 bits, which reach from 1677-09-21 to 2262-04-11. A `TIMESTAMP_TZ` is a struct of such an instant and an offset, and a `VARIANT` writes the same 64-bit number. Snowflake takes the years 0 to 9999, so `9999-12-31`, a common "no end" value, is refused in casts, `INSERT`, conditionals and `COPY` (#973, #968, #228). Refused is the good part: no statement gives a wrong value today. One thing did go wrong quietly: a `COPY` with `ON_ERROR = CONTINUE` or `SKIP_FILE` left such rows or files out, as if they were bad; step 1 (#988) makes it fail.

The years 1 to 9999 in nanoseconds need 69 bits. Something has to give: the size, the digits or the range.

Recorded on Snowflake on 2026-12-27:

- `SYSTEM$TYPEOF` shows how Snowflake itself does it: a timestamp of scale 9, the default, is `SB16` (16 bytes) whatever its value, and one of scale 6 or 7 is `SB8`.
- `9999-12-31 23:59:59.999999999` and `…998` in a table are two groups, and both keep all nine digits. `0001-01-01` works too.
- A string column with `10000-01-01` is NULL under `TRY_CAST`, though the same as a constant gives the value. Results go further than strings do. `DATEADD` gives the years 10000, 99999 and 209999, and a table stores them.
- A timestamp doesn't mix with a `BINARY`: `n = x'00'` and a `UNION ALL` of the two are errors.

## What was measured

The branch `claude/timestamp-range-prototype` has the code; it isn't meant for merging. The machine has 4 cores at 2.1 GHz.

**The engine alone** (DataFusion 56, Arrow 60): 2,000,000 rows with 200,000 different values, 4 partitions, best of 3, in milliseconds. Three runs differed by less than about 15% in most rows; the join varied more.

| | 64-bit ns (today) | 64-bit µs | `Decimal128` | 16 bytes | struct of seconds and rest | struct of one `Decimal128` | the same, by its field |
|---|---|---|---|---|---|---|---|
| Filter `<` | 3 | 3 | 3 | 5 | 5 | 6 | 3 |
| Join | 19 | 22 | 25 | 15–27 | 26 | 25 | 24 |
| `GROUP BY` | 34 | 36 | 45 | 46 | 78 | 86 | 46 |
| `ORDER BY` | 83 | 78 | 96 | 167 | 185 | 207 | 107 |
| `MIN`, `MAX` | 6 | 3 | 3 | 7 | **2,120** | **2,045** | 3 |
| `MIN`, `MAX` by group | 8 | 7 | 8 | 41 | **1,849** | **1,611** | 9 |
| `ROW_NUMBER` | 161 | 151 | 179 | 188 | **fails** | **fails** | 184 |
| Parquet: write / read | 34 / 5 | 36 / 5 | 161 / 8 | 173 / 5 | 115 / 17 | 174 / 12 | 160 / 10 |
| Parquet: MB | 15 | 15 | 30 | 30 | 21 | 30 | 30 |

"By its field" means that each comparison, key and aggregate reads the struct's field, which needs a rewrite of the plan as `TIMESTAMP_TZ` has (`tz_compare.rs`).

**What the engine does without a rule of ours**, where a statement mixes types:

| | `ts = 0`, `ts + 1`, `SUM(ts)` | `ts = '1970-01-01'` | NTZ beside LTZ | beside `BINARY` |
|---|---|---|---|---|
| `Decimal128` | **answers, as for a number** | error | **the same type** | error |
| 16 bytes, LTZ 17 | error | error | error | **answers, as bytes** |
| Struct | error | error | error (at run time, from the cast) | error |

For `Decimal128` and the struct only a cast to `BINARY` was tried, not the other ways to mix the two.

**One path through snowmock**: `TIMESTAMP_NTZ` as 16 bytes, from a cast to the file, a comparison, a group and the Python driver. 1,000,000 rows, best of 3, two runs, in milliseconds:

| | main | prototype |
|---|---|---|
| Cast from text | 408–524 | 210–214 |
| Cast and `CREATE TABLE AS` | 706–745 | 300–302 |
| Read and compare | 28–30 | 46–47 |
| `GROUP BY`, all values different | 81–88 | 104–106 |
| Join | 47–50 | 84–87 |
| `ORDER BY` | 675–689 | 668–686 |
| `MIN`, `MAX` by 1,000 groups | 39–42 | 201–202 |
| 100,000 rows to Python | 265–279 | 277–298 |
| Size of a file of 100,000 rows | 3.4 MB | 3.4 MB |

The casts are faster because the prototype reads the text once, where main writes it again for the engine's cast. It also leaves out input formats, so the real change gains less.

The prototype gave the right rows for `9999-12-31`, `0001-01-01`, values from today's range and NULL in `=`, `>`, `BETWEEN`, `IN`, joins, `GROUP BY`, `DISTINCT`, `COUNT(DISTINCT)`, `UNION`, `MIN`, `MAX`, `LAG`, `ROW_NUMBER`, `COALESCE`, `GREATEST` and `CASE`, without a rule for any of them.

## Options

**A. `Decimal128`.** As fast as today, and the smallest change to comparisons. But it is the type of `NUMBER`: `sf_type_of` and 343 lines in 80 files that ask for a decimal or a number can't tell the two apart, and neither can the engine. `ts + 1` and `SUM(ts)` would answer, and an NTZ would equal an LTZ without the session's zone. A mark in the field's metadata doesn't help, since expressions lose it ([ADR 0012](0012-semi-structured-values-as-json-text.md)). **Highest risk of a wrong value without an error.**

**B. A fixed-size type of 16 bytes** (`FixedSizeBinary(16)`): the 128-bit number, most significant byte first, with the sign bit flipped, so that the order of the bytes is the order of time. The engine's comparisons, joins, groups, sorts, `MIN` and `MAX` and windows are right as they are, so a place that nobody thought of still orders correctly. An LTZ has a 17th byte that is always the same, which makes it another type. The engine has no functions or casts for it, so each use that isn't adapted is an error, with one exception: it counts as a `BINARY` (see [the risk](#the-main-risk)).

**C. A struct**, of seconds or microseconds and the rest, as `TIMESTAMP_TZ` has, or of one wide number. No risk with `BINARY`. But the engine takes 2 seconds for a `MIN` of 2 million rows and doesn't order a window by one. So every comparison, key, aggregate and window has to be rewritten to read the field. `TIMESTAMP_TZ` has that rewrite (`tz_compare.rs`), and it still needs fixes (#970, #977). Two parts have no advantage over one: they compress better (a regular series took 2.4 MB, not 31), but files keep today's format anyway (below).

**D. A unit for each column.** Microseconds for scales up to 6, which is what Snowflake's `SB8` amounts to. The default scale is 9, so `ts TIMESTAMP` and `'9999-12-31'::TIMESTAMP`, the cases of #973, would still fail. The engine brings two units together by casting to the finer one, so `COALESCE` of the two fails again for far values. A unit for each *value* isn't possible: a column has one type.

**E. Microseconds everywhere.** The cheapest wide range: ±292,000 years and the engine's own functions. It loses the last three digits without an error: `…999999998` and `…999999999` became one value in the measurement, so `GROUP BY`, `DISTINCT`, joins and `MERGE` give other rows than Snowflake. Python's `datetime` has only microseconds and wouldn't notice the digits; `FF9`, `DATE_PART(NANOSECOND)`, `DATEADD(NANOSECOND)` and drivers whose time has nanoseconds, such as Go's, would. 411 lines in 30 files of our code, tests and recordings have a time with seven to nine digits. It would also change values that are right today, which the issue rules out.

**F. Leave it, with a better error.** An `INSERT` of `9999-12-31` says `100035`, "not recognized", which sends the user to look for a wrong format; it should be `SNOWMOCK-0001` and name the range. A small PR, and no risk. But unmodified SQL that uses the common "no end" value keeps failing, which is what snowmock is for. It is a good first step whatever is decided.

An Arrow interval of months, days and nanoseconds is 16 bytes too and compares fast, but there is only one such type, `INTERVAL` needs it, and Parquet can't hold it. DataFusion's extension types change how a type is shown, not how it compares or casts.

### What each touches

Counted on `main` at 42521bd, lines that match and files that have them:

| | Lines | Files |
|---|---|---|
| `Nanosecond` in any form (93 of the lines are about `TIME`, date parts or comments) | 251 | 30 |
| The Arrow type of nanosecond timestamps, or its arrays | 157 | 24 |
| Any `DataType::Timestamp` | 130 | 41 |
| `is_temporal()` | 15 | 10 |
| `is_timestamp_tz` | 84 | 30 |
| `is_binary()` | 45 | 19 |
| The errors for a value out of range | 48 | in `exec` |

- A, B and C touch all but the last two rows, nearly all of it in `snowmock-exec`. B adds the 45 lines of `is_binary()`. C adds a rewrite in the size of `tz_compare.rs` for two more types, but no work for `BINARY`.
- D touches the 157 lines, and each has to handle two units.
- E touches the 157 lines, mostly to change the unit.
- F touches one or two places.

Less has to change than the counts suggest. The arithmetic on dates, zones and formats uses 128 bits already (`date_trunc::local`, `ltz::from_wall`, `detect::timestamp`), and so do `Value`, `civil::timestamp_text` and `snowmock-protocol`. What is narrow is the way in and out of the columns, and the casts that are left to the engine.

## Decision

**Option B**, with files that keep today's format wherever they can.

- **In the engine** a `TIMESTAMP_NTZ` is `FixedSizeBinary(16)` and a `TIMESTAMP_LTZ` `FixedSizeBinary(17)`. The instant of a `TIMESTAMP_TZ` becomes the latter; it stays a struct and keeps its rewrite. Seventeen bytes measured within about 15% of sixteen.
- **In a file** a column whose values all fit 64 bits is written as it is today, and a scan widens it. Only a partition with a far value has the wide column. Widening takes about 13 ms for a million rows, and checking and narrowing 14 to 22.
- **In a `VARIANT`** the words stay as they are (`@n<nanoseconds>`), and the number may be longer.
- **To the drivers** nothing changes: the protocol already writes seconds and nine digits from 128 bits.
- **The range** is Snowflake's: strings of the years 0 to 9999, and results beyond that. The type itself has no limit that matters; the calendar of the zones ends in the year 262142, so results end about 246,000 years from 1970.

Speed is not a goal of snowmock, and the losses are small in absolute terms: the worst is `MIN` and `MAX` by group, five times slower at 0.2 seconds for a million rows.

### Data directories

Tried with the prototype and a binary of main (its version is still 0.14.13; 0.15.0 isn't released, and has the same format unless something changes before):

| | Result |
|---|---|
| The prototype reads files that main wrote, also with NULL and 1969 | right |
| Main reads a file that the prototype wrote, values in today's range | right, the format is the same |
| Main reads the wide column of a file with a far value | an error for that query (`000013`, "Casting from FixedSizeBinary(16) to Timestamp(ns) not supported"), no wrong value |
| Main reads other columns of that table, counts it, inserts into it or drops it | works |

So no conversion is needed, and going back to an older version loses only the columns that have far values, and `UPDATE`, `DELETE` and `MERGE` of their tables, until the values are gone. The older version itself can only truncate the table or drop it or the column. The bounds in the catalog are text and stay the same. A bound that an older version can't read counts as unknown, which keeps the partition. A `VARIANT` is text in a file, so there only what reads the column fails (`stored VARIANT is not canonical`); `UPDATE`, `DELETE` and `MERGE` work (tried with v0.17.0, v0.18.0 and v0.19.0, step 7).

**With releases** (step 6, 2026-12-28): `scripts/stored-format/try_old_versions.py` makes tables with the new version, runs up to 20 queries and 12 statements that write on a copy with an older one, and has the new version check what is left. It should run again for every change of the stored format:

```sh
cargo build -p snowmock-server
cd clients/python && uv sync --locked
uv run python ../../scripts/stored-format/try_old_versions.py ../../target/debug/snowmock <old snowmock> …
```

v0.17.0, v0.18.0 and v0.19.0 gave no wrong value and damaged no table. Where a partition has a far value, a query of that column, `UPDATE`, `DELETE` and `MERGE` fail; `INSERT`, `TRUNCATE`, `DROP`, `CLONE`, adding and dropping a column, `COUNT(*)` and the other columns work. After the new version deleted the far values, everything works.

### The main risk

**A place that takes the timestamp for a `BINARY` answers with bytes instead of failing.** Arrow's `is_binary()` is true for the fixed-size type, and the engine casts it to `BINARY` by itself. In the prototype 11 of the 16 statements tried with bytes, or with a function for bytes or text, gave such an answer: `ts = x'00'`, `ts::BINARY`, `HEX_ENCODE(ts)`, `ts || x'00'`, `UNION ALL`, `MD5(ts)`, `OCTET_LENGTH(ts)`, `CASE … ELSE x'00'`, `BASE64_ENCODE(ts)`, `LEFT(ts, 2)` and `IFF(…, x'00')`. Snowflake refuses some and takes the text of the timestamp in others.

Three guards, of which the first two were tried and left `ts::BINARY` and `OCTET_LENGTH(ts)`:

1. `is_binary()` is forbidden by clippy (`disallowed-methods`), and a test of our own that knows the timestamps takes its place. New code can't forget it.
2. An analyzer rule refuses each cast of a timestamp to bytes, which is what the engine adds.
3. A list of the functions that take a timestamp; any other is `SNOWMOCK-0001`. `VARIANT` has such a list (ADR 0012). It covers the two that were left, and functions that the engine adds in an upgrade.

The engine holds a `UUID` as the same type, so `x::UUID` would have been a timestamp. Step 2 refuses the type where the engine reads its name (`typing::Refused`).

A second risk is a cast that the engine does today and nobody replaces. That is an error, not a wrong value, and the existing tests find the common ones.

## Steps

Each PR leaves main working. The first four change no behaviour, or only an error, because they hide how a timestamp is held before that changes. The sizes are estimates in changed lines, with tests, from the counts above and not from a trial.

| # | PR | Lines |
|---|---|---|
| 1 | The error for a far value names the range, also in an `INSERT` and a `COPY` (option F; #988) | 200, with tests |
| 2 | Guard 1: our own test for bytes in place of `is_binary()`, and the clippy rule | 100–200 |
| 3 | One module reads and builds timestamp columns as 128-bit numbers, still held in 64 bits; the date functions use it. Two or three PRs | 800–1,200 |
| 4 | The casts and comparisons that are left to the engine (text, dates, literals, `VALUES`) become snowmock's own. One or two PRs | 500–900 |
| 5 | A scan reads a wide column, and fails with a clear error for a value that doesn't fit. It comes before anything writes one, so that a release in between can read later files | 150–250 |
| 6 | The switch: the three types in the engine, files in the narrow format where they fit, guards 2 and 3, a test for each function that takes a timestamp and each that doesn't | 800–1,500 |
| 7 | `VARIANT` holds 128 bits | 200–300 |
| 8 | Parquet files in and out without nanoseconds in 64 bits (#968) | 200–400 |
| 9 | What is left of the old range: `date_compare.rs`, #228, the notes, `docs/compatibility.md`, conformance cases for the ends of the range | 300–500 |

About 3,250 to 5,450 lines in 10 to 12 PRs. Step 6 is the one that is hard to split: a comparison of an NTZ with an LTZ, or a `TIMESTAMP_TZ` and its instant, needs both sides in one form. If it gets too large, NTZ can go first, at the price of code between the two forms that is thrown away afterwards.

Step 9 kept `date_compare.rs`: it leaves a `DATE` column bare, for skipping partitions and for the keys of a join, whatever the range is. #228 needed no more code. The ends of the range are in `crates/service/tests/recorded_dates/far_years.txt`, as there are no conformance cases yet. What still needs 64 bits is the time between two timestamps and `RANGE BETWEEN INTERVAL`, and the test which partitions a filter can skip, which reads the partition where they don't do ([casts](../internals/casts.md)).

Work can stop after step 5 with nothing lost. Until step 6 far values fail as they do today.

## Consequences

- `9999-12-31` works as a timestamp wherever another value does, with nine digits.
- The engine's own date functions, casts and interval arithmetic no longer apply to timestamps. snowmock has its own for nearly all of them already, because Snowflake's rules differ; new ones always need code here.
- An upgrade of DataFusion can add a use of fixed-size bytes. Guard 3 makes that an error.
- Rows of timestamps take twice the memory in the engine.
- Tools that read the partition files find a column of bytes where a partition has a far value.

## Not tried

- `TIMESTAMP_LTZ` and `TIMESTAMP_TZ` in the prototype: only the engine's speed with 17 bytes was measured.
- The Go, Java, JavaScript and .NET drivers with far values. The format is the one that Snowflake sends, and Python reads it.
- The existing test suite against the prototype, which would fail wherever a function isn't adapted.
