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
  - `parameters::normalize` checks types: booleans become `true`/`false`, and numbers must parse.
- **Scopes**: `SESSION` and `ACCOUNT` show defaults. `IN USER u` / `IN WAREHOUSE w` look the object up (`002003` when it is missing) and report its overrides.

## Differences

- `ALTER ACCOUNT SET …` and `ALTER SESSION SET …` are not supported yet, so the account and session levels always show defaults.
- `IN USER` without a name (the current user) shows defaults, because the logged-in user is not a catalog object yet.
- `IN DATABASE`, `SCHEMA`, `TABLE`, `TASK` and `PIPE` are not supported yet (`SNOWMOCK-0001`).
- Only parameters in the table are listed. The `CLIENT_*` parameters (names, types and defaults) were compared with a real account's `SHOW PARAMETERS LIKE 'CLIENT_%' IN SESSION` (#94); the other defaults are snowmock's best knowledge until they are compared with recorded output (#36).
- `description` is empty, so no documentation text is copied.
- A wrongly typed value fails with `SNOWMOCK-0400`; Snowflake's code has not been recorded yet.

## Try it

```sql
CREATE WAREHOUSE wh STATEMENT_TIMEOUT_IN_SECONDS = 60;
SHOW PARAMETERS LIKE 'STATEMENT_%' IN WAREHOUSE wh;   -- level WAREHOUSE for the timeout
CREATE USER u TIMEZONE = 'Asia/Tokyo';
SHOW PARAMETERS LIKE 'TIMEZONE' FOR USER u;           -- Asia/Tokyo, level USER
```
