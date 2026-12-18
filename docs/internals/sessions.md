# Sessions and context functions

## How Snowflake does it

A client logs in once and gets two tokens: a short-lived session token sent with every request (`Authorization: Snowflake Token="…"`), and a longer-lived master token used to renew it. The session holds the current role, warehouse, database and schema; the client can request them at login and change them later with `USE`. Context functions such as `CURRENT_ROLE()` read those values. Logging in, heartbeats and context functions are handled by the cloud services layer: none of them needs a running warehouse.

References: [Context functions](https://docs.snowflake.com/en/sql-reference/functions-context), [Session policies and idle timeout](https://docs.snowflake.com/en/user-guide/session-policies).

## How snowmock does it

- `snowmock-server` decompresses the gzip request body, parses it with the `snowmock-protocol` types and calls `snowmock-service`.
- `Service::login` checks that a user name is present (any password is accepted), upper-cases unquoted names with `Ident::normalize`, defaults the role to `PUBLIC`, and stores a `Session` under a random session token. Parameters the client sent in `SESSION_PARAMETERS` are kept on the session when snowmock knows them, they can be set for a session and, for a number, the value is written as an integer. Others are ignored, as on Snowflake. A value that breaks the parameter's own rules (an unknown time zone, a number out of range) fails the login with SQLSTATE `08001` (see [parameters.md](parameters.md)). They can only be set at login: `ALTER SESSION SET` is not supported yet.
- `Service::execute` compiles the SQL with `snowmock-sql`. A `SELECT` with no `FROM` whose items are literals or context functions is evaluated directly from the session, without an engine, mirroring how cloud services answers these on Snowflake.
- **Literal types** in a constant SELECT follow what Snowflake reports (recorded in #93):
  - A numeric literal, exponent form included, is an exact NUMBER whose type comes from its value, not from how it is written. Trailing zeros after the decimal point are dropped, so the remaining fractional digits are the scale; the precision is the scale plus the integer digits, counting a lone leading `0` as one digit. `-2.50` is `NUMBER(2,1)` with value `-2.5`, `0.5` is `NUMBER(2,1)`, `1.5e3` is `NUMBER(4,0)` with value `1500`, and `1.5e-3` is `NUMBER(5,4)`. `Value::numeric_literal` in `snowmock-core` does the parsing; `Value::literal_type` does the typing.
  - This holds only while the precision fits in 38 digits. Past that, a decimal or exponent literal becomes a FLOAT (`1e38`, `1e-38`, a decimal with 39 significant digits), and one too large for a FLOAT is infinite (`1e400`). A plain integer literal with more than 38 digits is not converted: it fails to compile with `001067` / `42601`, and the message names the line and position (counted from 0) where the literal starts.
  - A leading `-` does not change the type, and it may wrap parentheses: `-(2.50)` is `NUMBER(2,1)` like `(1.50)`. A leading `+` adds one to the precision (`+5` is `NUMBER(2,0)`), which `snowmock-sql` reports with `ConstExpr::Typed`. `+(5)` is typed like `+5`. A `-` directly before a `+` literal (`-+5`) does not compile: Snowflake reports `001005` / `42P13`, invalid function `'-'`. `+-5` and `- -5` are accepted.
  - A string literal is a `VARCHAR` as long as its character count, at least 1: `''` is `VARCHAR(1)`, `'日本'` is `VARCHAR(2)`.
  - A bare `NULL` is a `VARCHAR` of length 0.
  - On the wire, boolean and NULL literals are nullable and every other literal is not. (`DESCRIBE RESULT` on Snowflake calls every column nullable; drivers read the wire flag.)
  - The column name is the expression as written, upper-cased (`1.5e3` is named `1.5E3`, `'héllo'` is named `'HÉLLO'`).
- Every statement gets a query id, also returned with errors.
- **Bind variables.** Drivers send binds next to the SQL text, never spliced into it, keyed by position (`"1"`, `"2"`, …). Each bind has a type (`FIXED`, `REAL`, `TEXT`, `BOOLEAN`) and a value, always sent as text.
  - Positions come from one place, `snowmock-sql`'s `placeholder` module: each `?` takes the next position in order of appearance, and `:n` is position *n* (`:0` is not one).
  - `Service::execute_with_binds` converts each value according to its *bind type*, not the shape of its text: a `FIXED` bind is a `NUMBER(38, s)` column, and a NULL `TEXT` bind is a nullable VARCHAR.
  - Binds work in constant SELECT statements, queries over tables and INSERT. In a table statement each bind becomes a quoted literal in the parsed statement, so a text bind can never change the SQL.
  - **Array binding** (bulk INSERT): each bind carries one value per row, and a one-row `INSERT ... VALUES` becomes one row per element. Arrays must all be the same length.
  - **Stage binding threshold.** On Snowflake, an array bind with at least `CLIENT_STAGE_ARRAY_BINDING_THRESHOLD` cells (rows × columns) does not travel in the request. The driver writes it as CSV, creates a temporary stage `SYSTEM$BIND`, `PUT`s the file there, and the server reads the binds from the stage. Each driver has its own default (Python connector 5.x: 65280, `>=`; Node 3.x: 100000, `>`) and uses the value the server sends with the login response and, for Node, every query response. snowmock sends `i32::MAX` (JDBC reads the value as an `int`), so drivers always bind inline.
  - A placeholder without a bind fails with `002049`. As recorded (#118), the message gives the line (from 1) and column (from 0) of the first such placeholder.
  - The response's `numberOfBinds` is the number of positions the statement uses, not the number of binds sent.
- **Describe-only requests.** A request with `describeOnly: true` asks for a statement's result shape without running it. Drivers send one to prepare a statement: the Python connector before every qmark `executemany`, and JDBC and ODBC for prepared statements. `Service::describe` handles it.
  - The reply has the columns, no rows, `numberOfBinds`, `arrayBindSupported`, and the statement's own `statementTypeId` (see [catalog.md](catalog.md)). `arrayBindSupported` is true only for `INSERT ... VALUES` with one row, which tells the driver it may send every row in one array-bound request instead of one request per row.
  - Nothing changes:
    - Reads (SHOW, DESCRIBE) run, and their rows are dropped.
    - Queries are planned by the engine but not executed, so no partition is read.
    - INSERT checks the table and columns exist, and writes nothing.
    - Every other statement (DDL, USE, and anything added later) returns its `status` column without running.
  - Binds may be missing when describing; they describe as NULL.
- `Service::close` removes the session; later requests with that token fail with `390111`.

## Differences

- Bind types other than `FIXED`, `REAL`, `TEXT` and `BOOLEAN` (for example `VARIANT`, dates and timestamps) and named binds are reported as not supported.
- `CLIENT_STAGE_ARRAY_BINDING_THRESHOLD` is `i32::MAX` rather than Snowflake's value, so large array binds are always sent inline and never through a `SYSTEM$BIND` stage. Reading binds from a stage needs `PUT`, which snowmock doesn't have yet (#91). A client that sets its own threshold (Node's `arrayBindingThreshold` connection option) still takes the stage path; the `PUT` fails and current Python and Node drivers then retry inline.
- Describe-only replies don't include per-bind metadata (`metaDataOfBinds`), and a describe doesn't report errors that Snowflake would only find at run time.

- Any password is accepted, and only the default (password) authenticator is supported.
- Session and master tokens do not expire yet, and `/session/token-request` (renewal) is not implemented.
- `CURRENT_VERSION()` returns snowmock's version, not a Snowflake release number.
- A requested database or schema that does not exist is ignored, as on Snowflake; with only a database requested, the schema defaults to `PUBLIC` when it exists (see [catalog.md](catalog.md)).
- Column names and types of numeric, string, boolean and NULL literals in a constant SELECT match recorded traffic (#93). Everything else in a SELECT list goes to the engine, which types it its own way: binary, date, time and timestamp literals and arithmetic, as well as literals in queries over tables and in INSERT. Those do not follow these rules yet (their sizes differ from Snowflake). Casts follow [casts.md](casts.md).
- A result column from the engine is nullable when the engine says so (#109). Table columns carry their declared `NOT NULL`, and the planner derives nullability from there: arithmetic and casts keep it, `COALESCE` with a non-NULL argument and `COUNT` drop it, and `SUM`, `MAX`, `CASE` without `ELSE`, `NULL` and the outer side of an outer join add it, all as recorded on Snowflake. Snowflake reports comparisons, predicates (`IS NULL`, `IN`, `LIKE`, `BETWEEN`, `EXISTS`) and boolean literals and binds nullable, even `a = 1` over a `NOT NULL` column. snowmock can't tell those apart from other BOOLEAN results, so it reports every BOOLEAN result nullable; a `NOT NULL` BOOLEAN column, `NOT` and `AND` over one, and casts to BOOLEAN are NOT NULL on Snowflake. A scalar function's result is nullable only when an argument is, as recorded for `ABS`, `LENGTH`, `CONCAT`, `TRIM`, `SUBSTR`, `FLOOR`, `GREATEST`, `REPLACE`, `CURRENT_DATE` and others (#152). `snowmock-exec` (`null_args.rs`) wraps every function the engine session has, and the engine's own `SUBSTR`, `EXTRACT`, `POSITION`, `OVERLAY` and `AT TIME ZONE` planning, so that the result field takes its nullability from the argument fields (the engine marks most built-ins always nullable). Functions that can return NULL from non-NULL input, or that treat NULL arguments as values, keep the engine's own: `NULLIF`, `NVL`, `IFNULL`, `COALESCE`, `TRY_*`, `REGEXP_SUBSTR`, `STRTOK`, and array, map and element lookups. Recorded 2026-12-19 on the trial account: `NVL`, `IFNULL`, `NVL2`, `COALESCE` over a nullable argument and a constant are NOT NULL, `ZEROIFNULL`, `REGEXP_SUBSTR`, `STRTOK`, `TRY_TO_NUMBER`, `TRY_CAST`, `TRY_TO_DATE`, `TRY_TO_BOOLEAN`, `TRY_TO_TIMESTAMP`, `PARSE_JSON` and `TRY_PARSE_JSON` are nullable over NOT NULL arguments, and `TO_DATE`, `TO_NUMBER`, `TO_BOOLEAN`, `SPLIT_PART`, `REGEXP_INSTR`, `REGEXP_REPLACE`, `DIV0`, `HASH`, `UUID_STRING` and `RANDOM` are NOT NULL.
- A function that Snowflake reports nullable over `NOT NULL` arguments is NOT NULL here unless it is on the list above: `ZEROIFNULL` (not implemented), `PARSE_JSON`, `ARRAY_SIZE` (not implemented) and `CONTAINS` / `STARTSWITH` (not implemented; BOOLEAN results are reported nullable anyway). `PARSE_JSON` and the other semi-structured functions have no engine counterpart yet, so they need the same entry when they arrive (#152).

## Try it

```sql
SELECT CURRENT_USER(), CURRENT_ROLE(), CURRENT_DATABASE(), CURRENT_SESSION();
```
