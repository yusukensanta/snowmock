# Parameters and SHOW PARAMETERS (fidelity L2)

## How Snowflake does it

Parameters are named settings with a system default that can be overridden at several levels. Each parameter type applies at certain levels only.

- **Session parameters** (`TIMEZONE`, `QUERY_TAG`, `AUTOCOMMIT`, …) can be set for the account, a user or a session. The most specific setting wins.
- **Object parameters** belong to an object type. Examples: `MAX_CONCURRENCY_LEVEL` and the statement timeouts for warehouses, `NETWORK_POLICY` for users.
- `SHOW PARAMETERS [LIKE '…'] [IN | FOR {SESSION | ACCOUNT | USER [u] | WAREHOUSE w | …}]` lists every parameter that applies there. For each one it shows the effective `value`, the `default`, and the `level` where it was set. `level` is empty when the default applies.

The Terraform provider relies on `level`. Its `snowflake_user` and `snowflake_warehouse` resources expose a `parameters` attribute read from `SHOW PARAMETERS IN USER` / `IN WAREHOUSE`. `level` tells the provider whether a value was set in configuration or is a default.

References: [Parameters](https://docs.snowflake.com/en/sql-reference/parameters), [SHOW PARAMETERS](https://docs.snowflake.com/en/sql-reference/sql/show-parameters).

## How snowmock does it

- **Catalog** (`snowmock-catalog`, `parameters.rs`): a table of about 60 parameters, each with a name, a type (`BOOLEAN`, `NUMBER`, `STRING`), a default and where it applies.
  - `show_parameters` takes a scope and a list of overrides, most specific first, and reports the first override that sets each parameter together with its level.
  - The column list is checked against `registry/schemas/show_parameters.yaml`.
- **Values** are the object's own properties. `CREATE WAREHOUSE w STATEMENT_TIMEOUT_IN_SECONDS = 60` or `ALTER USER u SET TIMEZONE = '…'` sets the value at that level. `UNSET` returns to the default.
  - `parameters::normalize` checks types: booleans must be `true` or `false` in any case and become lower case, and numbers must parse and are kept as written. Then it applies the parameter's own rules (`parameters::check`, below).
- **Rules** beyond the type, recorded on a real account (#102). The same rules apply in DDL and at login.
  - `TIMEZONE` must be a tz database name spelled exactly: `UTC` and `EST` pass; `utc`, `JST` and `5` don't.
  - `QUERY_TAG` holds at most 2000 characters.
  - Numeric ranges (inclusive): `CLIENT_PREFETCH_THREADS` 1–10, `CLIENT_RESULT_CHUNK_SIZE` 16–160, `CLIENT_SESSION_KEEP_ALIVE_HEARTBEAT_FREQUENCY` 900–3600, `TWO_DIGIT_CENTURY_START` 1900–2100, `WEEK_START` 0–7, `WEEK_OF_YEAR_POLICY` 0–1, `STATEMENT_TIMEOUT_IN_SECONDS` 0–604800. `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` and `MAX_CONCURRENCY_LEVEL` must not be negative; their upper bounds are unverified.
  - The `*_OUTPUT_FORMAT` parameters for dates, times and timestamps can't be `AUTO`, in any case (recorded 2026-12-25, #355).
  - `LOCK_TIMEOUT` and `ROWS_PER_RESULTSET` accept `-1`, and `JSON_INDENT` accepts `17`. Other parameters have no recorded rules, so any value of the right type passes.
  - A failure is `001008` (`invalid value [v] for parameter 'K'`, numbers echoed with grouping commas such as `[1,000]`). `STATEMENT_TIMEOUT_IN_SECONDS` fails with `001817` instead (`parameter value out of range: … Must be between 0 and 604,800.`). The SQLSTATE is `22023`, or `42601` for `001817`, in DDL, and `08001` at login.
- **Login**: drivers may send parameters in the login request (`SESSION_PARAMETERS`). Snowflake sets each known one for the session, so `SHOW PARAMETERS` reports it at level `SESSION`. Recorded behaviour is in issue #95.
  - `snowmock-protocol` keeps the parameters in the order they were sent, and the server turns each JSON value into text (`7` → `7`, `false` → `false`). Nulls, arrays and objects are dropped.
  - `parameters::session_values` matches names case-insensitively and keeps the ones that can be set for a session. That includes warehouse parameters such as `STATEMENT_TIMEOUT_IN_SECONDS`, but not user object parameters such as `NETWORK_POLICY`. When a name comes twice in different case, the later value counts.
  - Values are checked against the parameter's type more loosely than in DDL (recorded in issue #121):
    - A boolean is `true` only when the text is `true` in any case (JSON `true` arrives as that text). Every other value, such as `1`, `yes`, `on`, `0`, `abc` or JSON `1`, is stored as `false` at level `SESSION`; none is dropped.
    - A number must be written as an integer: digits with an optional sign. It is stored without a `+` or leading zeros (`"+7"` and `"007"` become `7`, `"7"` as text is fine). Anything else (`"7.0"`, `2.5`, `" 7"`, `"abc"`, JSON null) is dropped without an error, like an unknown name, and the login still succeeds. When a later duplicate is dropped this way, an earlier valid value stays.
  - A value that fits its type is then checked against the parameter's rules. One failure fails the whole login, and no session is created. The connector itself wraps the message (`Failed to login: Login error: …, code: 1008`). Which parameter is reported when several break a rule is not recorded; snowmock reports the first by name.
  - `Service::login` stores the result on the session.
- **`ALTER SESSION SET` and `UNSET`** (recorded 2026-12-23, #255) change the same session map. `snowmock-sql` (`session.rs`) reads the statement, `parameters::session_changes` checks it and `snowmock-service` applies it. The result is the `status` row `Statement executed successfully.`, statement type `0x4100`.
  - `SET name = value` takes one or several assignments, with or without commas. `UNSET name, ...` needs the commas. Neither takes parentheses or `IF EXISTS`.
  - All changes are applied or none.
  - Unlike login, a value must be written as the parameter's type. A boolean is `TRUE` or `FALSE` in any case (not `'true'`, `1` or `on`). A number is an integer literal, `-` allowed (not `'3'`, `2.0` or `+3`). A string is a string literal or a word: an unquoted word is upper-cased (`utc` is `UTC`), a quoted or dotted one kept. A number or a boolean is not a string. A wrong type fails with `001008`, echoing the value as written, quotes and escapes included (`['it''s']`). A value of the right type that breaks a parameter's rules is echoed without them.
  - An `L` after a number (`3L`) is not a suffix: Snowflake reads it as the next parameter's name, so the statement fails with `001003`.
  - `$name` takes the session variable's value, which must have the parameter's type: a variable holding `'7'` is not a number. A NULL variable fails with `001110`, an unset one with `002211`. No other expression is accepted, and `?` is the text `?`, not a bind.
  - `NULL`, `DEFAULT` and `UNSET` remove the session's value. The default applies again, not the value sent at login.
  - Names match in any case; a quoted name never matches. An unknown parameter fails with `001006`, and so do `MAX_CONCURRENCY_LEVEL` and the user parameters other than `NETWORK_POLICY`, which fails with `001009`. `STATEMENT_TIMEOUT_IN_SECONDS` and `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` can be set.
  - A name written twice fails with `001424`. Two spellings of one name pass, and the later one counts.
  - When several things are wrong, the order is: a repeated name, then an unknown name or variable (in statement order), then a wrong type, then `NETWORK_POLICY`, then the parameters' own rules (by parameter name).
  - A describe-only request checks the names and then fails with `000007`.
  - The response to the statement already reports the new `TIMEZONE`.
- **Time zone**: the login response and every query response carry a `parameters` list. Its `TIMEZONE` is the session's effective one: the value sent at login or set by `ALTER SESSION`, or else the default (`parameters::effective`). Drivers render `TIMESTAMP_LTZ` values in that zone, and casts between `TIMESTAMP_LTZ` and zoneless types use it ([casts](casts.md), #294). Snowflake sends them as instants, and so does snowmock. Recorded in issue #103: with `TIMEZONE=Asia/Tokyo` the Python connector returns `2024-01-01 00:00 +0000` as 09:00 in `Asia/Tokyo`. `TIMESTAMP_NTZ` and `TIMESTAMP_TZ` don't depend on it. `CURRENT_TIMESTAMP` (with or without parentheses) is a `TIMESTAMP_LTZ(9)` as well, so it too renders in the session zone (recorded in #136). The engine's own `now()` has no zone and would come out `TIMESTAMP_NTZ`. So `exec` registers its own current-time functions (`crates/exec/src/now.rs`). They return UTC instants, the way `TIMESTAMP_LTZ` columns are stored. The engine's session time zone stays unset, because setting it would also give a zone to `TO_TIMESTAMP`, which Snowflake types `TIMESTAMP_NTZ`. Recorded in #138:
  - Each one is the statement's single start instant; only the type differs.
  - The start instant comes from the service's clock (`snowmock_core::Clock`), so a virtual clock sets it. The engine would take it from the system clock each time it plans a statement; `exec` gives every plan the time the service passed instead (#140). `CURRENT_DATE`, `CURRENT_TIME` and the `DEFAULT`s an `INSERT` fills in use the same instant.
  - `CURRENT_TIMESTAMP` and its alias `LOCALTIMESTAMP` (Snowflake's errors for the alias name `CURRENT_TIMESTAMP`) take an optional precision. The result is `TIMESTAMP_LTZ(p)`.
  - The precision must be an integer constant (`3.0` and `-0` count). A wrong one fails with `001046`; `1+2`, `'3'`, `NULL` and `3.5` are wrong. Outside 0–9 it fails with `001813`.
  - The precision changes only the column's scale. `TO_CHAR(CURRENT_TIMESTAMP(0), …FF9)` still shows milliseconds on Snowflake, and the wire encoding cuts the value to the scale.
  - Arrow timestamps have no scale. So the scale rides in the result field's metadata (`snowmock.scale`), which aliases and subqueries keep. It also keeps a table column of the same name and type from lending its declared type. The engine copies it through a cast too, so it counts only for a `TIMESTAMP_LTZ` or `TIME` result: `current_timestamp(3)::timestamp` is `TIMESTAMP_NTZ(9)`, as on Snowflake. A cast to `TIME` sets its own scale, so `current_time(3)::time` is `TIME(9)` ([casts](casts.md), #187).
  - `GETDATE()` and `SYSTIMESTAMP()` are `TIMESTAMP_LTZ(9)`. `SYSDATE()` is the UTC wall time as `TIMESTAMP_NTZ(9)`.
  - None of these three takes an argument (`000939`). Without parentheses they are column names (`000904`).
- **Output formats**: the same `parameters` list has the session's effective `DATE_OUTPUT_FORMAT`, `TIME_OUTPUT_FORMAT` and `TIMESTAMP[_NTZ|_LTZ|_TZ]_OUTPUT_FORMAT`. Node's driver writes result columns with them, and Python's reads them. That Snowflake sends them is taken from the drivers' code, not recorded.
- **`CURRENT_TIME`** and its alias `LOCALTIME` give the wall-clock time of day in the session's `TIMEZONE`, as a `TIME`. Both work with or without parentheses. Recorded in #147:
  - With `Asia/Tokyo` the time is 9 hours ahead of `SYSDATE()::time`. Zones whose offset is not whole hours follow it too (`Asia/Kathmandu` +05:45, `America/St_Johns` -03:30), and so does daylight saving time (`Pacific/Chatham` was +13:45 in December).
  - The result is `TIME(9)`, not nullable. The precision works like `CURRENT_TIMESTAMP`'s: `CURRENT_TIME(3)` is `TIME(3)` and the value keeps every digit (`TO_CHAR(CURRENT_TIME(0), …FF9)` shows milliseconds).
  - Outside 0–9 it fails with `001815` (`Invalid time scale: 10. …`). A precision that isn't an integer constant fails with `001046`, naming `CURRENT_TIME` for the alias too. More than one argument fails with `000939`.
  - The engine learns the zone with the start time: `Engine::query`, `describe` and `insert` take a `StatementTime` (start instant and zone), which the service fills from `CatalogExec.now` and the session's effective `TIMEZONE`. `exec` registers `current_time` per statement with that zone. It converts the start instant with the tz database Arrow ships (`chrono-tz`); the catalog checks names against `jiff-tzdb`, so a name only one of them knows fails at planning with an internal error.
- **`CURRENT_DATE`** (with or without parentheses) is the date in the session's `TIMEZONE`, as a `DATE` that is not nullable. With `Pacific/Chatham` (#147) and `Pacific/Kiritimati` (#186) it was already the next day while UTC was not. It takes no argument: `current_date(1)` and `current_date(null)` fail with `000939`. `exec` registers it next to `current_time`, with the same zone and start instant.
- **Scopes**: `SESSION` (and `SHOW PARAMETERS` with no scope) reports the values sent at login or set by `ALTER SESSION` with level `SESSION` and defaults for the rest. `ACCOUNT` shows defaults. `IN USER u` / `IN WAREHOUSE w` look the object up (`002003` when it is missing) and report its overrides.

- **In answers**: every login and query answer has the session's `TIMEZONE` among its `parameters`, and for the JDBC driver its `AUTOCOMMIT`. Its form, a boolean, comes from that driver: `SFLoginOutput.getAutoCommit` casts it to one, and without it no login works. The other parameters there are fixed.

## Parameters of one request

The `parameters` of a query request (the Python connector's `statement_parameters`) count for that statement alone (#875). A value is checked as `ALTER SESSION` checks it, but may come as text whatever the parameter's type. A name that is no session parameter is dropped, as at login (the JDBC and Go drivers send `NEW_SQL_FORMAT`). What an `ALTER SESSION` of the same statement or block sets stays.

## Differences

- **`AUTOCOMMIT` in answers** goes only to the JDBC driver. Snowflake sends it (noted with #255, without the raw answer or the client it was seen with). The Python connector commits at the end of a `with` block unless the server reported `AUTOCOMMIT` as on, so here `with connect(...)` commits what an explicit `BEGIN` opened. On Snowflake it may be rolled back.
  - [ ] To record: the `parameters` of a login answer, and the rows left after `BEGIN; INSERT` in a `with` block.
- A request that sets `AUTOCOMMIT` to another value than the session's fails with `SNOWMOCK-0001`. Snowflake's handling of a request's parameters, its errors included, is not recorded.
- `ALTER ACCOUNT SET …` is not supported yet, so the account level always shows defaults.
- Of the session's parameters, only the `*_INPUT_FORMAT` and `*_OUTPUT_FORMAT` ones ([casts](casts.md)), `TIMEZONE`, `WEEK_START` and `WEEK_OF_YEAR_POLICY` ([weeks](weeks.md)), `AUTOCOMMIT` ([transactions](transactions.md)) and `ERROR_ON_NONDETERMINISTIC_MERGE` and `ERROR_ON_NONDETERMINISTIC_UPDATE` ([merge](merge.md)) change behaviour. The others (`QUERY_TAG` included) only change what `SHOW PARAMETERS` reports.
- `ALTER SESSION` (#255):
  - Some parameters have rules on Snowflake that snowmock does not check, so it accepts any string: `LOG_LEVEL` (`394007`) and `S3_STAGE_VPCE_DNS_NAME` (`001008`). Login and DDL don't check them either.
  - `TIMESTAMP` is always `TIMESTAMP_NTZ` here, so a session can't set `TIMESTAMP_TYPE_MAPPING` to `TIMESTAMP_LTZ` or `TIMESTAMP_TZ` (`SNOWMOCK-0001`, #814), neither with `ALTER SESSION` nor at login, where Snowflake follows it. `ALTER USER` stores any string, and no session reads it.
  - Snowflake stores some odd values that snowmock rejects as syntax errors: `('x')` is stored as `TOK_CONSTANT_LIST`, `:1` as `:` and `x'41'` as written.
  - A variable of another type than text, number or boolean fails with `SNOWMOCK-0001`; Snowflake's behaviour is not recorded.
  - With two wrong types in one statement, which one Snowflake names follows no order we could tell; snowmock names the first by parameter name.
  - For two spellings of one name, Snowflake's winner was not always the later one.
  - Words other than `ON` and `SELECT` that Snowflake reserves are read as strings. A path written without quotes (`America/New_York`) is a syntax error on both, with fewer lines in snowmock's message.
  - `SHOW PARAMETERS IN SESSION` lists `MAX_CONCURRENCY_LEVEL`, which Snowflake doesn't list there (not new).
- The `TIMEZONE` part is described under **Time zone** above. Recorded on Snowflake but not yet in snowmock:
  - A precision too large for 32 bits wraps around on Snowflake: `current_timestamp(4294967296)` is `TIMESTAMP_LTZ(0)`, and `99999999999999999999` is reported as `1,661,992,959`; `CURRENT_TIME` does the same (#147). snowmock rejects any whole number outside 0–9 with `001813` (`001815` for `CURRENT_TIME`) and shows its integer value (`10.0` shows as `10`); one beyond 38 digits fails with `001046`.
  - Error messages show the function name where Snowflake shows the call as written (`[GETDATE(3)]`, `[1 + 2]`), and line and position are 0.
  - A user's own `TIMEZONE` applies to their sessions. In snowmock the logged-in user is not a catalog object, so only the session's value and the default count.
- `IN USER` without a name (the current user) shows defaults, because the logged-in user is not a catalog object yet.
- `IN DATABASE`, `SCHEMA`, `TABLE`, `TASK` and `PIPE` are not supported yet (`SNOWMOCK-0001`).
- Only parameters in the table are listed. The `CLIENT_*` parameters (names, types and defaults) were compared with a real account's `SHOW PARAMETERS LIKE 'CLIENT_%' IN SESSION` (#94); the other defaults are snowmock's best knowledge until they are compared with recorded output (#36).
- `description` is empty, so no documentation text is copied.
- In DDL (`ALTER USER … SET`, a warehouse's parameters), a value of the wrong type fails with `001008` (recorded, #118). Snowflake echoes the value as written; snowmock quotes anything that is not a number, because its parser keeps only the value.

## Try it

```sql
CREATE WAREHOUSE wh STATEMENT_TIMEOUT_IN_SECONDS = 60;
SHOW PARAMETERS LIKE 'STATEMENT_%' IN WAREHOUSE wh;   -- level WAREHOUSE for the timeout
CREATE USER u TIMEZONE = 'Asia/Tokyo';
SHOW PARAMETERS LIKE 'TIMEZONE' FOR USER u;           -- Asia/Tokyo, level USER
```

From Python, parameters sent at login show at session level:

```python
conn = snowflake.connector.connect(..., session_parameters={"QUERY_TAG": "probe"})
conn.cursor().execute("SHOW PARAMETERS LIKE 'QUERY_TAG' IN SESSION")  # probe, level SESSION
```

Or in the session:

```sql
ALTER SESSION SET TIMEZONE = 'Asia/Tokyo' WEEK_START = 7;
SELECT CURRENT_TIMESTAMP();  -- rendered in Asia/Tokyo
ALTER SESSION UNSET TIMEZONE, WEEK_START;
```
