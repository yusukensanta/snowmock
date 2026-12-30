# Warehouses, roles and users (fidelity L2)

## How Snowflake does it

- **Warehouses.** A virtual warehouse is a named compute cluster definition: size, type, cluster counts, scaling policy, auto-suspend and auto-resume, and generation.
  - It is either `STARTED` or `SUSPENDED`. `ALTER WAREHOUSE … SUSPEND | RESUME` and `INITIALLY_SUSPENDED` change that state.
  - Sizes can be written several ways (`XSMALL`, `'X-SMALL'`), and `SHOW WAREHOUSES` prints them in one form (`X-Small`).
- **Roles** are account-level and the subject of RBAC. `SHOW ROLES` marks the session's current role.
- **Users** carry login and default settings: login and display names, default role, warehouse and namespace, secondary roles, and flags such as `DISABLED`.
  - Secrets are never shown. `DESCRIBE USER` masks the password and lists every property with its value and default.
- **Secondary roles** are used beside the current (primary) role: a session may do what any of them may. `USE SECONDARY ROLES` turns them on (`ALL`: every role granted to the user, looked up for each statement; or a list) and off (`NONE`). A login starts with `ALL` unless the user's `DEFAULT_SECONDARY_ROLES` is `()`. `CURRENT_SECONDARY_ROLES()` returns a JSON text with the roles and what was asked for. ([USE SECONDARY ROLES](https://docs.snowflake.com/en/sql-reference/sql/use-secondary-roles), [CURRENT_SECONDARY_ROLES](https://docs.snowflake.com/en/sql-reference/functions/current_secondary_roles))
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
- Invalid values fail with the codes recorded on a real account (#118). Each kind of failure has its own code: `001008` for a value of the wrong type, `001421` for an unknown size, `001420` for an unknown warehouse type, `001422` for a value the property doesn't allow, `001817` for a statement timeout out of range, and `090074` or `090075` for cluster counts. Wording differs in two ways:
  - Snowflake echoes the value as written, so a bare word appears unquoted. snowmock's parser keeps only the value, so the message quotes anything that isn't a number.
  - Snowflake names some keys as the statement spelled them (`'auto_suspend'`). snowmock always upper-cases the key.
- Whether negative values are allowed is recorded only for `AUTO_SUSPEND`, `DAYS_TO_EXPIRY`, `MAX_CONCURRENCY_LEVEL` and `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS`. snowmock treats `MINS_TO_UNLOCK` and `MINS_TO_BYPASS_MFA` like `DAYS_TO_EXPIRY` (any 32-bit integer). Ranges of the parameters a warehouse carries (statement timeouts, concurrency) are parameter rules, shared with users and login (see [parameters.md](parameters.md)).
- There is no RBAC yet:
  - System roles (`ACCOUNTADMIN`, `SYSADMIN`, …) are not listed.
  - `is_default` and `is_inherited` are always `N`. The three counters of `SHOW ROLES` count the stored grants ([grants](grants.md)), which nothing checks.
  - The logged-in user does not appear in `SHOW USERS`.
- `USE WAREHOUSE` / `USE ROLE` do not check that the object exists.
- `USE SECONDARY ROLES` changes only what `CURRENT_SECONDARY_ROLES()` and `IS_ROLE_IN_SESSION` return, because nothing checks privileges. A list with a role that doesn't exist is `002043` and changes nothing; whether the role is granted to the user is not checked.
- A login finds a stored user, and so its `DEFAULT_SECONDARY_ROLES`, by the user's name and not by its `LOGIN_NAME`. Any other login starts with `ALL`, and so does one of a user whose `DEFAULT_SECONDARY_ROLES` holds anything else than `()`: snowmock stores the property without checking it.
- `CURRENT_SECONDARY_ROLES()` works wherever an expression does, like the other context functions. Recorded (2026-12-30): under `ALL`, `roles` names the roles granted to the user directly without the primary role; after a list, `value` has the names in the order written and `roles` the other way round, with the primary role if it is listed; `USE ROLE` keeps the list. The text for nothing active (`{"roles":"","value":""}`) is recorded too. Not verified:
  - [ ] How `value` writes a quoted or lower-case name. snowmock: the name as stored (`r` is `R`), without quotes.
  - [ ] The order of the names. snowmock: by name under `ALL`; after a list, the reverse of what was written, as recorded once for two roles.
  - [ ] Whether `PUBLIC` is among them under `ALL`. snowmock: only if it was granted.
  - [ ] A list that names a role the user doesn't have, or a role twice. snowmock: accepted; once.
  - [ ] A listed role that is renamed or dropped. snowmock: the list keeps the name it had.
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
