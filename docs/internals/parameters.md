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
  - `parameters::normalize` checks types: booleans must be `true` or `false` in any case and become lower case, and numbers must parse and are kept as written.
- **Login**: drivers may send parameters in the login request (`SESSION_PARAMETERS`). Snowflake sets each known one for the session, so `SHOW PARAMETERS` reports it at level `SESSION`. Recorded behaviour is in issue #95.
  - `snowmock-protocol` keeps the parameters in the order they were sent, and the server turns each JSON value into text (`7` → `7`, `false` → `false`). Nulls, arrays and objects are dropped.
  - `parameters::session_values` matches names case-insensitively and keeps the ones that can be set for a session. That includes warehouse parameters such as `STATEMENT_TIMEOUT_IN_SECONDS`, but not user object parameters such as `NETWORK_POLICY`. When a name comes twice in different case, the later value counts.
  - Values are checked against the parameter's type only, more loosely than in DDL (recorded in issue #121).
    - A boolean is `true` only when the text is `true` in any case (JSON `true` arrives as that text). Every other value, such as `1`, `yes`, `on`, `0`, `abc` or JSON `1`, is stored as `false` at level `SESSION`; none is dropped.
    - A number must be written as an integer: digits with an optional sign. It is stored without a `+` or leading zeros (`"+7"` and `"007"` become `7`, `"7"` as text is fine). Anything else (`"7.0"`, `2.5`, `" 7"`, `"abc"`, JSON null) is dropped without an error, like an unknown name, and the login still succeeds. When a later duplicate is dropped this way, an earlier valid value stays.
  - `Service::login` stores the result on the session.
- **Scopes**: `SESSION` (and `SHOW PARAMETERS` with no scope) reports the values sent at login with level `SESSION` and defaults for the rest. `ACCOUNT` shows defaults. `IN USER u` / `IN WAREHOUSE w` look the object up (`002003` when it is missing) and report its overrides.

## Differences

- `ALTER ACCOUNT SET …` and `ALTER SESSION SET …` are not supported yet, so the account level always shows defaults and the session level shows only what the client sent at login.
- Parameters sent at login only change what `SHOW PARAMETERS` reports. They do not change behaviour (for example `TIMEZONE` for `TIMESTAMP_LTZ`), and the `parameters` list in the login response stays the same.
- At login Snowflake also applies each parameter's own rules: an unknown time zone or an out-of-range number fails the whole login (`001008` or `001817`, SQLSTATE `08001`). snowmock checks only the type, so it accepts and reports such values.
- `IN USER` without a name (the current user) shows defaults, because the logged-in user is not a catalog object yet.
- `IN DATABASE`, `SCHEMA`, `TABLE`, `TASK` and `PIPE` are not supported yet (`SNOWMOCK-0001`).
- Only parameters in the table are listed. The `CLIENT_*` parameters (names, types and defaults) were compared with a real account's `SHOW PARAMETERS LIKE 'CLIENT_%' IN SESSION` (#94); the other defaults are snowmock's best knowledge until they are compared with recorded output (#36).
- `description` is empty, so no documentation text is copied.
- In DDL (`ALTER USER … SET`, a warehouse's parameters), a value of the wrong type fails with `001008` (recorded, #118). So does a `TIMEZONE` that isn't a tz database name spelled exactly: `UTC` and `EST` pass, `utc` and `JST` don't. Other per-parameter rules (ranges) are only checked for warehouses (see warehouses-roles-users.md).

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
