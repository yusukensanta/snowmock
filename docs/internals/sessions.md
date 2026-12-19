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
- **Session variables** (#114). `SET` stores variables on the session, so another session never sees them and they end with it (`Service::close`).
  - `SET a = 1` and `SET (a, b) = (1, 'x')` set one or several; the statement's id is `0x6901`, and `UNSET a` / `UNSET (a, b)` is `0x6902`. Both return the `status` row `Statement executed successfully.` `UNSET` of a name that is not set is not an error. `SET a = 1, b = 2` is a syntax error, and a different number of names and values fails with `002123` / `42601`.
  - Names follow identifier rules: `a` is `A`, `"a"` is `a`. `$name` is a name without quotes; Snowflake has no `$"a"`.
  - A value is a constant expression, compiled like an item of a constant SELECT: a literal, a context function, a bind (`SET a = ?`) or another variable. The variable then has the type that item has (`1` is `NUMBER(1,0)`, `'hi'` is `VARCHAR(2)`, `1.50` is `NUMBER(2,1)`); `SET a = NULL` is a zero-length `VARCHAR`. A failing `SET (a, b) = (1, $missing)` sets nothing.
  - `SELECT $a` reports the stored type. The column is named `$A` (upper-cased text as written), and a boolean variable is nullable on the wire, as a boolean literal is. An unset `$a` fails with `002211` / `02000` and the line and position of the `$`.
  - `GETVARIABLE('A')` returns the value as text (`VARCHAR(134217728)`, nullable). Unlike `$a` it matches the name exactly: `getvariable('a')` finds nothing and is NULL, as does an unset name.
  - `SHOW VARIABLES [LIKE '<p>']` has the columns `session_id` (`NUMBER(38,0)`, the `CURRENT_SESSION()` number), `created_on`, `updated_on` (`TIMESTAMP_LTZ(3)`), `name`, `value`, `type` and `comment`, all nullable, one row per variable in name order. `value` is the text of the value (`TRUE`, `1.5`; NULL for a NULL variable), `type` is `fixed`, `text`, `boolean`, `real` or `date`, and `comment` is an empty string. Setting a variable again keeps `created_on` and moves `updated_on`. `SHOW VARIABLES IN ...` is a syntax error. The stored `VARIABLE` objects are listed by `SHOW SCHEMA VARIABLES` ([generic-objects.md](generic-objects.md)).
  - A describe-only request for `SET`, `UNSET` checks the values and changes nothing.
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
- `SET` takes only constants (see above): `SET a = (SELECT 1)`, `SET a = 1 + 2` and `SET a = CURRENT_DATE()` are reported as not supported (`SNOWMOCK-0001`). `$name` works only in the items of a `SELECT` without `FROM`, and a numeric variable such as `$1` is a column reference, not a variable. `GETVARIABLE` with an argument that is not a string literal is not supported. Values of type `DATE`, `TIME`, timestamps and `BINARY` cannot be stored, so `SHOW VARIABLES` never reports them. A float's `value` text is Rust's, not Snowflake's. Errors in a `SET` value (such as a missing bind) point at the position in the statement `SELECT <value>`, not in the `SET` text.
- snowmock caps neither the number of variables a session holds nor their size.
- Describe-only replies don't include per-bind metadata (`metaDataOfBinds`), and a describe doesn't report errors that Snowflake would only find at run time.

- Any password is accepted, and only the default (password) authenticator is supported.
- Session and master tokens do not expire yet, and `/session/token-request` (renewal) is not implemented.
- `CURRENT_VERSION()` returns snowmock's version, not a Snowflake release number.
- A requested database or schema that does not exist is ignored, as on Snowflake; with only a database requested, the schema defaults to `PUBLIC` when it exists (see [catalog.md](catalog.md)).
- Column names and types of numeric, string, boolean and NULL literals in a constant SELECT match recorded traffic (#93). Everything else in a SELECT list goes to the engine, which types it its own way: binary, date, time and timestamp literals and arithmetic, as well as literals in queries over tables and in INSERT. Those do not follow these rules yet (their sizes differ from Snowflake). Casts follow [casts.md](casts.md).
- A result column from the engine is nullable when the engine says so (#109). Table columns carry their declared `NOT NULL`, and the planner derives nullability from there: arithmetic and casts keep it, `COALESCE` with a non-NULL argument and `COUNT` drop it, and `SUM`, `MAX`, `CASE` without `ELSE`, `NULL` and the outer side of an outer join add it, all as recorded on Snowflake. Snowflake reports comparisons, predicates (`IS NULL`, `IN`, `LIKE`, `BETWEEN`, `EXISTS`) and boolean literals and binds nullable, even `a = 1` over a `NOT NULL` column. snowmock can't tell those apart from other BOOLEAN results, so it reports every BOOLEAN result nullable; a `NOT NULL` BOOLEAN column, `NOT` and `AND` over one, and casts to BOOLEAN are NOT NULL on Snowflake. snowmock also reports many built-in functions nullable where Snowflake does not, because their arguments are `NOT NULL` (#152).

## Try it

```sql
SELECT CURRENT_USER(), CURRENT_ROLE(), CURRENT_DATABASE(), CURRENT_SESSION();
```
