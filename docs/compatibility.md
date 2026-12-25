# Compatibility with Snowflake

What to expect when you point a Snowflake client at snowmock: what is known to differ, and what recordings from a real account showed. The details and the code path for each area are in the internals notes (`docs/internals/`). Each note's **Differences** section is the authoritative list, and this page summarises those sections. Where a gap has an issue, the issue number is given.

A behaviour counts as *recorded* when it was run against a real Snowflake account, usually with the Python connector. The issue or note that cites a recording gives its date and the exact statements. Anything else is snowmock's best knowledge.

How far each Snowflake command and function is supported is tracked in `registry/features.yaml` (L0 rejected, L1 accepted, L2 emulated, L3 verified against Snowflake).

## At a glance

| Area | State | Notes |
|---|---|---|
| Driver protocol, login, query, binds | Works for the official drivers | [sessions](internals/sessions.md) |
| Databases, schemas, tables, `SHOW`/`DESCRIBE` | Works; some columns have fixed values | [catalog](internals/catalog.md) |
| Warehouses, roles, users | Stored; no compute and no RBAC | [warehouses-roles-users](internals/warehouses-roles-users.md) |
| Other object types (tasks, stages, …) | Stored only (L1) | [generic-objects](internals/generic-objects.md) |
| `SELECT`, `INSERT` over tables | Works; the engine is DataFusion | [micro-partitions](internals/micro-partitions.md) |
| Casts, string literals | Types, rounding, lengths and errors match recordings; `UPPER`, `LOWER`, `INITCAP`, `REVERSE`, `SPLIT_PART`, `REGEXP_REPLACE`, `TRANSLATE`, `SUBSTR`, `LEFT`, `RIGHT`, `TRIM`, `LPAD`, `RPAD`, `REPLACE`, `REPEAT`, `\|\|`, `CONCAT`, `CONCAT_WS`, `CHR`, `GREATEST`, `LEAST`, `NULLIF` and `TO_CHAR` (only of a date or time with a format) have Snowflake's result lengths; casts to `TIMESTAMP_TZ` give a value that no other function takes yet | [casts](internals/casts.md) |
| Number literals, arithmetic | Types, rounding and errors match recordings; strings as operands fail | [arithmetic](internals/arithmetic.md) |
| `IFF`, `CASE`, `DECODE`, `COALESCE`, `NVL`, `NVL2` | `IFF` types, nullability and errors match recordings; all take the widest branch's length or scale; `COALESCE`, `NVL`, `NVL2` are typed and nullable as Snowflake does for numbers (#258) | [conditional-expressions](internals/conditional-expressions.md) |
| `JOIN … USING`, `NATURAL JOIN` | Merged keys, their types and order, wildcards and most errors match recordings | [joins](internals/joins.md) |
| Pruning | min/max/NULL-count only | [pruning](internals/pruning.md) |
| Session parameters | Set at login or by `ALTER SESSION`; only `TIMEZONE`, `WEEK_START` and `WEEK_OF_YEAR_POLICY` have an effect | [parameters](internals/parameters.md) |
| `UPDATE`, `DELETE`, `MERGE`, views, transactions, Time Travel | Not yet | |

## Limitations

### Clients and protocol

- Any password is accepted. Only the default (password) authenticator works.
- Session and master tokens never expire, and token renewal (`/session/token-request`) isn't implemented.
- Binds are supported only for `FIXED`, `REAL`, `TEXT` and `BOOLEAN`; named binds are not. With the default threshold, large array binds are sent inline and never through a `SYSTEM$BIND` stage, which needs `PUT`. A client that sets its own `arrayBindingThreshold` (Node, for one) still tries the stage; the `PUT` fails and the driver falls back to inline binds (#91).
- `CURRENT_VERSION()` returns snowmock's version.
- Errors snowmock doesn't support yet come back as `SNOWMOCK-0001` with SQLSTATE `0A000`. The Python connector shows a code that isn't a number as `000013`.

### SQL and types

- Functions and operators are DataFusion's. Many share Snowflake's names and behaviour; many don't. Unknown functions fail with `002140`.
- Number literals and `+ - * / %` over numbers have Snowflake's result types, values and errors ([arithmetic](internals/arithmetic.md), #109). String literals in arithmetic are converted and booleans fail as in Snowflake, and a string column or expression is read as `NUMBER(18,5)` beside a number and a `FLOAT` beside a string (#257), and as a `FLOAT` under unary minus (#268), but unary minus on a string literal isn't converted; `SUM` and `AVG` over numbers have Snowflake's result types and `AVG` of an integer works, and `ABS`, unary plus, `SIGN`, `CEIL` and `FLOOR` (with or without a scale) over a number have Snowflake's result types (#239, #243, #264), `MEDIAN` and window `AVG` have Snowflake's types, a `DATE` plus or minus a whole number is a date (a number with a scale fails, where Snowflake rounds it), a number beside a `FLOAT` is a `FLOAT` (but a set operation of the two columns is still `NUMBER(30,15)`), a whole number cast to a timestamp counts seconds, and a number casts to `BOOLEAN`, though `INSERT … VALUES` takes only 0 and 1 (#293), but other functions and aggregates keep the engine's result types (#152, #160). Recursive CTEs widen a number column to `NUMBER(38,s)` as Snowflake does, but a `UNION` of a number and a string, and a number literal seen through a subquery in a `UNION` branch, keep the engine's types (#165). Casts to `NUMBER`, the integer names and `FLOAT` type, round and fail as Snowflake does; casts to `VARCHAR(n)`, `CHAR(n)` and `BINARY(n)` keep and check their length; an integer cast holds only 64 bits ([casts](internals/casts.md), #109). Nullability follows the engine, which tracks `NOT NULL` columns through expressions, joins and unions as Snowflake does, and a scalar function's result is nullable only when an argument is (`COALESCE`, `NVL`, `IFNULL`, `NULLIF`, `TRY_*` and a few more keep the engine's own rule), but snowmock reports every BOOLEAN result nullable where Snowflake does not ([sessions](internals/sessions.md), #109, #152). Constant `SELECT`s of numeric, string, boolean and `NULL` literals are the exception: their names and types match recordings (#93). String, binary and `NULL` literals have Snowflake's lengths in any query, and date and time literals its types ([casts](internals/casts.md), #109). `UNION`, `INTERSECT` and `EXCEPT` take the longest string or binary length and the largest `TIME` or `TIMESTAMP_LTZ` scale of their branches, as Snowflake does (#191). Casts to `TIME(n)` truncate to the scale as Snowflake does (#187); casts to `TIMESTAMP_NTZ(n)`, `TIMESTAMP_LTZ(n)` and `TIMESTAMP_TZ(n)` truncate to the scale as Snowflake does (#162, #214). A cast to `TIMESTAMP_TZ` keeps the offset it is written with, and an offset-less value gets UTC where Snowflake uses the session zone; the result is not yet accepted by other functions, comparisons or table columns (#221).
- A `NUMBER` (an `INT` column, `2.5`) works where `SUBSTR`, `LEFT`, `RIGHT`, `LPAD`, `RPAD`, `REPEAT`, `ROUND`, `TRUNC`, `SPLIT_PART`, `CHR`, `REGEXP_COUNT` or `REGEXP_INSTR` needs an integer, rounded and range-checked as Snowflake does. So does a `FLOAT` or a string (`SUBSTR('abcd', '2.5')`, #183); a constant `SPLIT_PART` index that isn't an integer fails with `001016`, a literal `ROUND`/`TRUNC` scale below -38 with `001040`, a `ROUND`/`TRUNC` scale of -38 or below with `100050`, a `REPEAT` count that isn't whole makes a result of the count times the string's length rounded half up (#237), a `REGEXP_COUNT`/`REGEXP_INSTR` position below 1 with `100050`, and `CHR` of a bad code with `100062` ([casts](internals/casts.md), #156). Zero and negative `SUBSTR` positions and lengths, and `LEFT`/`RIGHT` counts, follow Snowflake (#182); `SUBSTR` of a binary value fails. `TRUNCATE` is `TRUNC` (#185). `ROUND`, `TRUNC` and `TRUNCATE` over a number have Snowflake's result types (#197), a string column is read as `NUMBER(18,5)` and a `FLOAT` scale gives a `FLOAT` (#218); Snowflake's odd float for a `FLOAT` scale isn't reproduced and one of 1e9 or more or NaN fails with `100046` where Snowflake gives `nan` (#251). `TRUNC` and `TRUNCATE` also cut a date, time or timestamp to a part with Snowflake's part names, types and errors, `WEEK` starts on the session's `WEEK_START` day (#223), but `TIMESTAMP_TZ` is not accepted ([casts](internals/casts.md), #198). Still open: a `FLOAT` scale of `ROUND`/`TRUNC`, a `SPLIT_PART` index from a column and `ROUND(1.5, -37::INT)` differ (#251); `CEIL(x, scale)` and `FLOOR(x, scale)` over a number have `ROUND`'s result types for any whole-number scale (negative, or from a cast or column), and so do a `FLOAT` (a `FLOAT`) and a string (a `NUMBER`, read like `ROUND` does); a fractional or string scale is rounded to a whole place, a `NULL` scale gives `NULL`, and the cut of a `NUMBER` is exact, but a place far below the digits fails with `100046`, `100050` or `001040` as in Snowflake, but a place of 1000 or more is not range-checked ([arithmetic](internals/arithmetic.md), #264, #274, #278, #280); `ABS`, `CEIL` and `FLOOR` over a string give a `FLOAT` and fail `100038` for text that isn't a number, as Snowflake does (#243). A sign directly before another sign over a number (`-+5`, `+-5`, `- -5`) fails with `001005` as in Snowflake; `-(-5)` is fine, and a stack over a column is unrecorded (#247).
- `IFF` is planned as a `CASE` and typed as Snowflake types it, but mixed branches (a string and a number, a number and a boolean) follow the engine. `COALESCE`, `NVL`, `IFNULL` and `NVL2` over numbers are typed like `IFF` and nullable by their last argument (`NVL2`: either branch), as Snowflake reports ([conditional-expressions](internals/conditional-expressions.md), #150, #258). `DECODE` is planned as a `CASE` (NULL matches NULL) and typed like it; a boolean beside a number fails, and its arity error names `[DECODE]` (#193). `CASE`, `IFF`, `COALESCE`, `NVL`, `NVL2`, and `LAG`/`LEAD` with a default, take the longest length or largest scale of their branches, as Snowflake does; a `NULL` beside a string gives `VARCHAR(134217728)` (#177).
- A wildcard that repeats a name over a subquery or CTE, as in `SELECT *, 1 AS id FROM (SELECT * FROM a) q`, fails in the engine in the outermost SELECT when that query's SELECT list has a wildcard or a column list (or, for an unqualified `*`, the FROM has more than one source). A reference to a name that a subquery or CTE repeats fails with `002028` at any depth, as on Snowflake, except below a `* REPLACE` or `* ILIKE` over several tables ([joins](internals/joins.md#a-subquery-in-from-without-an-alias), #362, #386). `HAVING` over a repeated alias isn't checked. A set operation at the top level whose left side repeats a name calls the second one `ID_1` instead of `ID` (recorded 2026-12-25). Everything else about repeated names matches Snowflake (leftovers in #249; recorded in #142, #236).
- A `WITH` query that reads a table or an outer `WITH` query of its own name fails with `000013`. On Snowflake the first is `001100` and the second runs ([joins](internals/joins.md#differences), recorded 2026-12-25).
- Quoted names and string constants may hold any characters. Versions up to v0.14.12 could end one early at a quote after a backslash, or lose one of two quotes in a row, and read the rest of the value as SQL. An unaliased `SELECT` item is named after its text, so its constants were affected twice ([micro-partitions](internals/micro-partitions.md)).
- `* RENAME` and `t.* RENAME` work over a plain table and over a join with `USING` or `NATURAL` whose columns are known. Over another join, a subquery or a CTE they are rejected, and so is a rename of a name that isn't a column (#145).
- In a statement with a `USING` or `NATURAL` join, two sources of one name that aren't both tables with a written alias, `* ILIKE` (#351) and lambdas are rejected, and so is a statement whose meaning depends on columns snowmock doesn't know. When `id` is both the key and another column of the result, `ORDER BY ABS(id)` fails in a query with `DISTINCT` or `GROUP BY`, where Snowflake reads the result's column, or with a later `ON` join that has an `id`. `HAVING` over an alias named like the key fails with `SNOWMOCK-0001` instead of `000979` (recorded 2026-12-24; [joins](internals/joins.md), #350).
- Session variables: `SET`, `UNSET`, `SHOW VARIABLES`, `$name` and `GETVARIABLE('NAME')` work in any `SELECT`, including inside expressions and over tables, and in an INSERT source ([sessions](internals/sessions.md), #114, #233). `SET` takes any value the engine can compute, including `(SELECT ...)`, where Snowflake only takes constants it can fold. Variables can be dates, times, timestamps and binary values. `GETVARIABLE` takes a computed argument (#241); `$name` in statements other than queries is not supported. `SHOW SCHEMA VARIABLES` lists the stored `VARIABLE` objects with Snowflake's columns, but `data_type`, `value`, `default` and `is_constant` are NULL. Open gaps (#245): `SET (a, b) = (SELECT … WHERE false)` (unsupported; Snowflake's behaviour is not probed), the typing of an integer literal in the engine (`-$a`), the scale of a `TIME` or `TIMESTAMP` variable with a lower scale, and an unrecorded `CREATE VARIABLE`.
- A statement can have about 12,000 conditions in `AND`s and `OR`s (then `001796`, as Snowflake gives somewhere above 10,000), 1,000 other operators, casts, joins or set operations on each other, and about 50 levels of nesting (then `SNOWMOCK-0001`). Snowflake runs sums of 5,000 terms and 5,000 levels of nesting ([statement limits](internals/statement-limits.md), #341). Versions up to v0.14.10 exited at some hundreds of either.
- Not supported yet (`SNOWMOCK-0001`):
  - `UPDATE`, `DELETE` and `MERGE`;
  - `INSERT OVERWRITE` and multi-table `INSERT`;
  - views;
  - `CREATE TABLE … AS SELECT` / `LIKE`, and `CLONE`;
  - `VARIANT`, `OBJECT`, `ARRAY` and `TIMESTAMP_TZ` columns holding data;
  - most `ALTER TABLE` actions.
- Context functions (`CURRENT_USER()`, …) work only in statements that need no table.
- A correlated subquery groups by the value its filter converts, except in a scalar subquery with a `GROUP BY` over the converted column and in a `LATERAL (SELECT DISTINCT …)` whose filter is not an `=`, which can repeat an outer row. Text that can't be converted fails unless the subquery's own conditions exclude it: a match with the outer row isn't enough, as on Snowflake ([casts](internals/casts.md), #299).
- A conversion or division in a condition of a `WHERE` reads only the rows that the conditions before it keep, as on Snowflake, also through CTEs, derived tables, joins and each side of an `OR`. An `AND` or `OR` inside another expression doesn't do so yet. Above a join, a condition with a function that can fail (`TO_TIMESTAMP`, `FACTORIAL`), or a large one (such as `COALESCE` or `NVL` of conversions nested 3 deep, a sum of four `COALESCE`s or five conversions, a `CASE` with a conversion in each of 7 results, `IFF` nested 6 deep, `SQRT` nested 4 deep; not a long `IN` list, `DECODE` or `OR` of values), no longer drops rows before the join, so a conversion in the `ON` can fail on a row it excludes. Some statements that Snowflake fails run, such as a condition on a converted date over `DISTINCT` or `GROUP BY` ([casts](internals/casts.md), #318).
- A scalar subquery correlated by a comparison other than `=` (`(SELECT COUNT(*) FROM u WHERE u.id > t.id)`) isn't supported and fails with `SNOWMOCK-0001`. Above an aggregate without `GROUP BY`, versions up to v0.14.3 ignored the condition when the aggregate's input is known to be empty or its value isn't used elsewhere, and returned the row whether the condition holds or not (#330).
- A correlated `COUNT` of no rows can be `NULL` instead of 0, or 0 instead of `NULL`, when its `HAVING` reads only an uncorrelated subquery or only the outer row ([casts](internals/casts.md), #339). Versions up to v0.14.4 also gave `NULL` for a constant `HAVING`, and returned wrong rows when a correlated subquery compared the outer row with same-named columns of two joined tables (#338). The latter remains in a scalar subquery with a `GROUP BY` over a column that its filter converts (#346).
- A correlated scalar `MAX`, `MIN` or `SUM` ignores a `HAVING` that is true for no rows, such as `HAVING COUNT(*) = 0` ([casts](internals/casts.md), #345).
- Versions up to v0.14.9 took up to four times as long, and more memory, to plan each further level of nested `COALESCE`, `NVL`, `IFNULL`, `NVL2` or `BETWEEN`: 10 levels took seconds, and 20 could end the server. Three shapes still take longer for each level: `DECODE` nested in its first argument (#377), `CEIL` or `FLOOR` of a `FLOAT` with a scale (#378), and `COALESCE` or `NVL` nested in its last argument over one repeated column, in a `WHERE` (#379; [conditional-expressions](internals/conditional-expressions.md), #367).
- Versions up to v0.14.11 let names outside a subquery in `FROM` without an alias read the tables inside it. A correlated condition such as `a.id` could then read the inner `a` and return wrong rows without an error; a qualifier that is only inside now fails with `000904`, as on Snowflake. Under a written alias or in a CTE they read the first column of a name that `SELECT * FROM a, b` repeats, and called the second one `ID:1`; that name is ambiguous now. So is a name that two sources of one `FROM` have, which failed with `000013` or, in a correlated subquery, read the outer row. Two joined subqueries without an alias work here and fail on Snowflake (`002027`). A reference to the outer row from two subqueries further in isn't supported ([joins](internals/joins.md#a-subquery-in-from-without-an-alias), #362).
- Versions up to v0.14.8 lost an `ON` condition with `=` when one side reads several tables that are joined to each other, as in `a JOIN (c JOIN m ON c.id = m.id) ON a.id = COALESCE(c.id, m.id)`, and returned every combination of rows. With both `=` and `IS NOT DISTINCT FROM` in the inner joins of a statement, one could be evaluated as the other ([joins](internals/joins.md), #361).
- A conversion in an `ON` can fail on a row that another join excludes, depending on the order of the tables and on whether that join is in the same `FROM`, and sometimes when the other side is empty, where Snowflake returns the result (recorded 2026-12-24; [joins](internals/joins.md), #361). It can also fail on a row that only a `WHERE` condition over an outer-joined table excludes, as in `FROM y LEFT JOIN a ON a.id = y.s::INT WHERE COALESCE(IFF(y.s = 'x', 0, NULL), y.s::INT, a.id) > 1` (not recorded on Snowflake).

### Time and time zones

- `ALTER SESSION SET` and `UNSET` work, but only `TIMEZONE`, `WEEK_START` and `WEEK_OF_YEAR_POLICY` change behaviour, a few parameters' own value rules aren't checked, and `ALTER ACCOUNT SET` isn't supported yet ([parameters](internals/parameters.md), #255).
- `DATE_TRUNC`, `DATE_PART`, `EXTRACT`, the week functions and `YEAR`, `QUARTER`, `MONTH`, `DAY`, `DAYOFMONTH`, `DAYOFYEAR`, `HOUR`, `MINUTE` and `SECOND` follow `WEEK_START`, `WEEK_OF_YEAR_POLICY` and, for `TIMESTAMP_LTZ`, `TIMEZONE` as recorded, but take no `TIMESTAMP_TZ`. `DATE_PART` and `EXTRACT` still answer some calls Snowflake rejects (part names such as `MILLISECOND` or `ISODOW`, strings as the value, `DATEPART`), and some bad calls fail with other codes or only when rows are read. A part compared with a `DATE` or used as a condition fails, as on Snowflake, where it used to run. Zone offsets after 2099 ignore summer time ([weeks](internals/weeks.md), #255, #293).
- `CURRENT_TIMESTAMP`, `LOCALTIMESTAMP`, `GETDATE`, `SYSTIMESTAMP` and `SYSDATE` have Snowflake's types (#138).
- `CURRENT_TIME` and `LOCALTIME` give the time of day in the session zone, with Snowflake's types (#147). `CURRENT_DATE` is the date in the session zone (#186).
- Casts between `TIMESTAMP_LTZ` and `DATE`, `TIME`, `TIMESTAMP_NTZ` and strings use the session zone, written or implied by a comparison (subquery forms included), `UNION`, a conditional or `INSERT`; so `CURRENT_TIMESTAMP` stored in a `TIMESTAMP_NTZ` column keeps the session's wall clock ([casts](internals/casts.md), #294). `TO_CHAR`, `TO_DATE` and `TO_TIME` with a format still read UTC, the output format parameters have no effect on `::VARCHAR`, and `TRY_CAST` of a timestamp or date works where Snowflake rejects it. A string with an offset in a `TIMESTAMP_NTZ` column or cast to `DATE` is converted to UTC, where Snowflake keeps its wall clock. A whole `NUMBER` cast to a timestamp counts seconds (past 2262 it fails), but decimals with places and floats, any number inserted into a timestamp column, and `TRY_CAST` of a number (which Snowflake rejects) are read as nanoseconds, filters that need the conversion read every micro-partition, and a few result scales are 9 instead of 3. `COALESCE` of a `TIMESTAMP_LTZ` and a string fails to plan, and constant text ending in ` Z` cast to `DATE` or `TIMESTAMP_NTZ` fails (`TRY_CAST` to `DATE` gives NULL): a literal always, other constants such as a `CONCAT` of literals in a statement that converts no `TIMESTAMP_LTZ`.
- `NOW()` is accepted. Snowflake has no such function.

### Catalog and objects

- There is no RBAC: owners are the current role, system roles aren't listed, and `USE ROLE` / `USE WAREHOUSE` accept any name.
- Temporary tables are stored like permanent ones: they aren't session-scoped and aren't dropped at logout.
- Object types without their own model are stored as written, without validating their properties. `SHOW` for them returns generic columns, and their runtime actions do nothing: tasks don't run, alerts don't fire, stages hold no files.
- Columns for features snowmock doesn't model have fixed values. A few match a recording (`SHOW SCHEMAS` `is_nested`, `DESCRIBE TABLE` `write default`); the rest are snowmock's choice. `SHOW TABLES` `bytes` is the size of snowmock's Parquet files.
- Dropped objects are kept forever; there is no retention period.

### Storage and execution

- No transactions: each `INSERT` is its own table version, written at once.
- No Time Travel retention and no garbage collection of old partitions.
- Partitions are sized by rows (100 000 by default), not megabytes, and are never reclustered. Pruning uses min, max and NULL count only. There is no join or `LIMIT` pruning. Its numbers are in the server log, not a query profile.
- Warehouses run nothing: no compute is started or sized, whatever warehouse is current.

### Error messages

Codes and SQLSTATEs follow recordings where a note says so; elsewhere they are snowmock's best knowledge (#36). Message text often differs:
- Line and position are 0.
- Snowflake echoes values and calls as written (`[GETDATE(3)]`); snowmock shows the parsed name or value.

## Findings from recordings

These recorded behaviours are easy to get wrong, so each is listed here with the issue that recorded it.

- **Time zones** (#103, #136):
  - `TIMESTAMP_LTZ` values travel as instants, and the driver renders them in the session's `TIMEZONE`. The login and query responses carry that zone.
  - `CURRENT_TIMESTAMP` is `TIMESTAMP_LTZ(9)`.
- **Timestamp precision** (#138):
  - `SYSDATE()` is the UTC wall time as `TIMESTAMP_NTZ(9)`; `GETDATE()` and `SYSTIMESTAMP()` are `TIMESTAMP_LTZ(9)`.
  - `CURRENT_TIMESTAMP(p)` changes only the column's scale; the value keeps its full precision.
  - `LOCALTIMESTAMP` is an alias of `CURRENT_TIMESTAMP`: its errors name `CURRENT_TIMESTAMP`.
  - `p` must be an integer constant, but `3.0` counts.
  - A `p` too large for 32 bits wraps around instead of failing. snowmock rejects it.
- **Login parameters** are parsed loosely (#121):
  - Any boolean that isn't `true` is stored as `false`.
  - A malformed number is dropped without an error, and the login still succeeds.
- **Duplicate result names** are allowed (`select 7, 7`, `select 1 as a, 2 as a`, `select *, a from t`), and drivers see both columns (#139, #142). Naming a repeated name fails with `002028` as on Snowflake; `GROUP BY` and a subquery's reference to the outer query's repeated name do too (#236). A wildcard over a subquery or CTE works unless that query has a wildcard or a column list; an unqualified `*` also needs it to be the only FROM source (`d.*` doesn't).
- **`USING` and `NATURAL` joins** merge the key: unqualified it is the first value that isn't NULL over the joined tables, in every clause, while `a.id` is that table's own. `*` gives the keys first, in the order of the `USING` list, and then the other columns table by table. The key has the left column's type (the right one's in a right join, the common type in a full join), and a `NATURAL` join's keys come in the left table's order. A key listed twice fails with `002025`, two tables with one alias with `002027`, and a qualifier in the list is ignored (recorded 2026-12-24; [joins](internals/joins.md), #350).
- **Computed column names** come from the item's text as written, upper-cased, including string literals and quoted identifiers inside it (`'x'||"b"` is named `'X'||"B"`, `'straße'` is `'STRASSE'`). Comments inside an item are kept, and a name stops at 255 characters. `(a)` is named `A` (#149).
- **Qualified wildcards**: `t.*`, `schema.t.*` and `t.* EXCLUDE …` follow the same identifier rules as other names (#143).
- **`SHOW EVENT ROUTING TABLES`** takes no `IN` clause, `STARTS WITH` or `LIMIT`. `IN` and `STARTS WITH` fail with a `TOK_IN` or `TOK_STARTS_WITH` error, and `LIMIT` is read as an object name (#115, #132).
- **`DESCRIBE USER`** columns are `property`, `value`, `default` and `description`. That matches the docs' example, not their Output section.
- **`ALTER TABLE … ADD COLUMN`** on a table with rows (#153):
  - Existing rows read the new column's DEFAULT, or NULL.
  - A column dropped and added again reads NULL in old rows.
  - The DEFAULT must be a literal (`002263`) of a type that fits the column (`002023`), and a `NOT NULL` column needs a non-NULL default (`002200`).
- **Casts** (#109); see [casts](internals/casts.md):
  - A cast to a fixed-point type rounds half away from zero (`1.5::INT` is 2, `-2.5::INT` is -3).
  - Each target type has its own code for a string that doesn't parse: `100038` for numbers, `100037` for booleans, `100040` for dates, `100108` for times and `100035` for timestamps.
  - Too many digits fail with `100046`, or `100039` when the source is a string.
  - `::` binds tighter than unary minus.
- **Integer arguments** (#156); see [casts](internals/casts.md):
  - A function that needs an integer rounds any number half away from zero: `SUBSTR('abcd', 2.5)` is `'cd'`.
  - Out of range, `SUBSTR`, `LEFT` and `RIGHT` give an empty or whole string; `LPAD`, `RPAD`, `ROUND` and `TRUNC` fail with `100038` past 64 bits and `100039` past 32; `REPEAT` fails with `100046`, showing the count times the string's length. A `FLOAT` fails with `100046` from 18 digits (9 for the 32-bit functions).
  - `REPEAT`, `LPAD` and `RPAD` fail with `100078` when their result would be longer than 134217728 characters, before building it (#184). `||` and `CONCAT` fail the same way (#202), except `||` with an operand that isn't a string, which has no limit.
- **Arithmetic** (#109); see [arithmetic](internals/arithmetic.md):
  - A number literal takes the smallest type for its value: `1.50` is `NUMBER(2,1)`, `1e2` is `NUMBER(3,0)`.
  - `10 / 4` is `2.500000` (`NUMBER(8,6)`): division is never integer division, and it rounds half away from zero.
  - When the two scales differ, a sum has at least three digits before the point: `1.5 + 1` is `NUMBER(4,1)`. This isn't in the documentation.
  - Division or modulo by zero fails with `100051`.
  - A recursive CTE's number column is `NUMBER(38,s)` at the anchor's scale (#163); a `UNION`, `INTERSECT` or `EXCEPT` number column holds every branch's type (`select 1 union all select 1.5` is `NUMBER(2,1)`, #165). A recursive CTE's string columns have the longest of the anchor's and the step's length, `VARCHAR(134217728)` when the step grows them, and its columns are `NOT NULL` unless a term's may be (#165). Known gaps: a recursive CTE's number column always widens to 38 digits, and its string length is a guess where the step's function has no length in the engine (see [arithmetic](internals/arithmetic.md)).
- **`IFF`** (#150); see [conditional-expressions](internals/conditional-expressions.md):
  - Two numbers give the larger scale and the larger number of digits before the point (`IFF(c, 1, 1.5)` is `NUMBER(2,1)`); two strings the longer length; a string and a `NULL` give `VARCHAR(134217728)`.
  - The result is nullable when either branch is, even when the condition rules the NULL out (`IFF(n IS NOT NULL, n, 0)`).
  - A NULL condition takes the second branch; any other non-`BOOLEAN` condition fails with `001044`, even a typed `NULL`.
  - Only the branch taken is evaluated: `IFF(1 > 0, 1, 1/0)` doesn't fail.
- **A cast to `VARCHAR` without a length** (`x::VARCHAR`, `x::STRING`) is `VARCHAR(134217728)`, and one to `BINARY` is `BINARY(67108864)`. Table columns declared without a length are `VARCHAR(16777216)` and `BINARY(8388608)` (#109).
- **Literal lengths** (#109): `'abc'` is `VARCHAR(3)`, `x'4142'` is `BINARY(2)`, an empty literal has length 1 and a bare `NULL` is `VARCHAR(0)`, in table queries too. Drivers see precision 0 for `TIME` and timestamp columns.
- **Lengths of other string and binary results** (#260): `LEFT`, `RIGHT`, `REVERSE`, `LPAD` and `RPAD` of a binary value return text where Snowflake returns bytes, and `COALESCE`, `IFF` or `CASE` over a sized call (`b || b`, `UPPER(u)`) reports the engine's length ([casts](internals/casts.md)). Calls inside an aggregate's arguments, `ROLLUP`, `CUBE` and `GROUPING SETS` keys keep the engine's length too (#230).
- **String and binary casts check their length**: `100078` for text and `100145` for bytes, with NULL under `TRY_CAST`. A string cast to `BINARY` is read as hex (`100115` if it isn't), and its length isn't checked (#109).
- **Warehouse property errors** use a separate code for each kind of failure (#118); see [warehouses-roles-users](internals/warehouses-roles-users.md).

## Keeping this page current

When a change adds, removes or fixes a difference, update the internals note's **Differences** section, and update this page in the same PR.
