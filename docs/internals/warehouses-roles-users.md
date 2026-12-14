# Warehouses, roles and users (fidelity L2)

## How Snowflake does it

- **Warehouses.** A virtual warehouse is a named compute cluster definition: size, type, cluster counts, scaling policy, auto-suspend and auto-resume, and generation.
  - It is either `STARTED` or `SUSPENDED`. `ALTER WAREHOUSE … SUSPEND | RESUME` and `INITIALLY_SUSPENDED` change that state.
  - Sizes can be written several ways (`XSMALL`, `'X-SMALL'`), and `SHOW WAREHOUSES` prints them in one form (`X-Small`).
- **Roles** are account-level and the subject of RBAC. `SHOW ROLES` marks the session's current role.
- **Users** carry login and default settings: login and display names, default role, warehouse and namespace, secondary roles, and flags such as `DISABLED`.
  - Secrets are never shown. `DESCRIBE USER` masks the password and lists every property with its value and default.
- **Terraform** relies on these outputs. The provider (v2) reads objects back with `SHOW … LIKE` and `DESCRIBE` and compares the columns by name. Any difference in names, value formats or defaults shows up as drift in `terraform plan`.

References: [CREATE WAREHOUSE](https://docs.snowflake.com/en/sql-reference/sql/create-warehouse), [SHOW WAREHOUSES](https://docs.snowflake.com/en/sql-reference/sql/show-warehouses), [SHOW ROLES](https://docs.snowflake.com/en/sql-reference/sql/show-roles), [SHOW USERS](https://docs.snowflake.com/en/sql-reference/sql/show-users), [DESCRIBE USER](https://docs.snowflake.com/en/sql-reference/sql/desc-user), [DESCRIBE WAREHOUSE](https://docs.snowflake.com/en/sql-reference/sql/desc-warehouse).

## How snowmock does it

These three types build on the generic object store ([generic-objects.md](generic-objects.md)). `snowmock-catalog`'s `typed.rs` adds the following:

- **Validation and normalisation** (`typed::normalize`) runs after every CREATE and ALTER (`SET`/`UNSET`) on the *full* property map, so cross-field rules such as `MIN_CLUSTER_COUNT ≤ MAX_CLUSTER_COUNT` see the final state.
  - Sizes, types, enums and booleans are stored in one canonical spelling.
  - `WAIT_FOR_COMPLETION` is dropped, because Snowflake does not keep it either.
- **Defaults** are filled in when output is built, not when the object is stored. An unset `AUTO_SUSPEND` shows `600`, an unset size shows `X-Small` (`Medium` for Snowpark-optimized), and `GENERATION` shows `1` for standard warehouses.
  - A user's login and display names default to the user name.
  - Unset `DESCRIBE USER` values print as `null`.
- **State snowmock tracks itself** (`STARTED`/`SUSPENDED`, `resumed_on`, `updated_on`) is stored under lower-case `snowmock.*` keys. The parser upper-cases every user key, so no statement can set them.
- **Real columns.** `SHOW WAREHOUSES`, `SHOW ROLES`, `SHOW USERS`, `DESCRIBE USER` and `DESCRIBE WAREHOUSE` return the columns recorded from a real account (#36), in Snowflake's order. Golden tests check them against `registry/schemas/*.yaml`. `SHOW WAREHOUSES` reports its counters and sizes as `NUMBER(9,0)`, as Snowflake does.
- **`is_current`** compares each row with the session's current role or warehouse, which the service passes in.

## Differences

- No compute runs. A `STARTED` warehouse executes nothing, and the cluster and query counters are always 0.
- `uuid` is a stable id derived from the name and creation time. `resumed_on` is the creation time until the first resume. `resource_constraint` is always set (`STANDARD_GEN_<n>` for standard warehouses), following Snowflake's 2025_07 behaviour change. None of these are NULL, because the Terraform provider scans them into non-null Go values.
- `SUSPEND` and `RESUME` can be repeated without error. Snowflake rejects suspending a suspended warehouse, and resuming a started one without `IF SUSPENDED`. Those errors aren't modelled yet.
- Invalid values fail with `SNOWMOCK-0400`. Snowflake's code and wording for these errors haven't been recorded yet (#36).
- There is no RBAC yet:
  - System roles (`ACCOUNTADMIN`, `SYSADMIN`, …) are not listed.
  - `is_default`, `is_inherited` and the grant counts are always `N`/0.
  - The logged-in user does not appear in `SHOW USERS`.
- `USE WAREHOUSE` / `USE ROLE` do not check that the object exists.
- The last-login, expiry and lock columns are always NULL. The MFA and PAT flags are `false`.
- `SHOW USERS` `allowed_interfaces` is the `ALLOWED_INTERFACES` property, upper-cased in brackets: `[ALL]` by default (recorded). A lowercase value is upper-cased (`streamlit` shows as `[STREAMLIT]`, recorded). A list renders as `[A, B]`, the form Snowflake uses in its `001422` error message. Only `ALL` and `STREAMLIT` were accepted when recorded, and `ALL` can't be combined, so no list display could be recorded.
- Columns for features snowmock doesn't model show fixed values, chosen by snowmock rather than recorded:
  - `SHOW WAREHOUSES`: `query_throughput_multiplier`, `max_query_performance_level` and `disabled_reasons` are NULL. The Terraform provider reads all three as nullable.
  - `SHOW ROLES`: `is_from_organization_user_group` is `N` (no organization users).
- `DESCRIBE USER` leaves `description` empty (not NULL, which Go drivers can't scan), so no documentation text is copied. Its column names (`property`, `value`, `default`, `description`) match the recorded output, which follows the docs' example rather than the Output section.
- Unknown properties are kept but not validated, so new Snowflake parameters don't break existing scripts.

## Try it

```sql
CREATE WAREHOUSE wh WAREHOUSE_SIZE = 'x-small' INITIALLY_SUSPENDED = TRUE;
SHOW WAREHOUSES LIKE 'WH';          -- size X-Small, state SUSPENDED, auto_suspend 600
ALTER WAREHOUSE wh RESUME;
ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = '2X-LARGE';
CREATE ROLE analyst;
CREATE USER bob PASSWORD = '...' DEFAULT_ROLE = analyst;
DESCRIBE USER bob;                  -- PASSWORD shows ********
```
