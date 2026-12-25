# Grants: GRANT, REVOKE and SHOW GRANTS (fidelity L2)

**Grants are stored and shown, and nothing is checked: any role can do anything.** A statement never fails because the session's role lacks a privilege, and a revoked privilege stops nothing. What this note describes is the bookkeeping: what `GRANT` and `REVOKE` change and what `SHOW GRANTS` reads back, which is what scripts, dbt and the Terraform provider look at.

## How Snowflake does it

- **Privileges** are granted on a securable object (the account, a database, a schema, a table, …) to a role. Each object type has its own list of privileges. `ALL [PRIVILEGES]` grants every privilege of the type except `OWNERSHIP`.
- **Roles** are granted to other roles, which builds a hierarchy (the parent can do what the child can), and to users.
- **Ownership.** Every object has one owning role, which holds `OWNERSHIP` on it. `SHOW GRANTS ON <object>` lists it as a row like any other privilege. It moves only with `GRANT OWNERSHIP`.
- **The grantor** of each grant is recorded (`granted_by`). The same privilege can be granted to the same role by several grantors, and each is its own grant. A plain `REVOKE` removes the grants the current role made; a role with `MANAGE GRANTS` removes all of them.
- **`WITH GRANT OPTION`** lets the grantee grant the privilege on. `REVOKE` defaults to `RESTRICT` and fails when the grantee has granted the privilege on to someone else; `CASCADE` revokes those grants too. `REVOKE GRANT OPTION FOR` takes only the option away. Revoking something that was never granted succeeds.
- **Bulk and future grants.** `ON ALL <plural> IN SCHEMA | DATABASE` grants on every object of the type that exists now. `ON FUTURE <plural> IN …` is a rule: objects created later get the grant. When a schema and its database both have future grants for a type, only the schema's apply.
- **`SHOW GRANTS`** has several forms with different columns: `ON` an object or the account, `TO ROLE`, `TO USER`, `OF ROLE`, and `SHOW FUTURE GRANTS IN SCHEMA | DATABASE`. Without a clause it lists the roles of the current user.
- **dbt** reads `show grants on <relation>` and then sends one `grant <privilege> on <relation> to <role>` or `revoke … from <role>` per privilege and grantee, without the words `TABLE` and `ROLE`. It reads the columns `privilege`, `granted_to` and `grantee_name`, and skips `OWNERSHIP`.

References: [GRANT privileges](https://docs.snowflake.com/en/sql-reference/sql/grant-privilege), [REVOKE privileges](https://docs.snowflake.com/en/sql-reference/sql/revoke-privilege), [GRANT ROLE](https://docs.snowflake.com/en/sql-reference/sql/grant-role), [REVOKE ROLE](https://docs.snowflake.com/en/sql-reference/sql/revoke-role), [SHOW GRANTS](https://docs.snowflake.com/en/sql-reference/sql/show-grants), [Access control privileges](https://docs.snowflake.com/en/user-guide/security-access-control-privileges), [dbt grants](https://docs.getdbt.com/reference/resource-configs/grants).

## How snowmock does it

1. **Parse (`snowmock-sql`, `grant.rs`).** `GRANT`, `REVOKE` and `SHOW [FUTURE] GRANTS` are read from tokens, like the generic DDL, into `Compiled::Grant` and `Compiled::ShowGrants`. This crate doesn't decide what a privilege or a type means. A privilege is the words up to the next comma or `ON`.
   - `ON <name>` without a type is a table, as dbt writes it.
   - Forms snowmock doesn't have fail with `SNOWMOCK-0001`: `GRANT OWNERSHIP`, database roles, shares, applications, privileges `TO USER`, `GRANT ROLE … FOR INTERVAL | UNTIL`, and `INCLUDE HIERARCHY`.
2. **Privilege lists (`snowmock-governance`, `privileges.rs`).** One table says which privileges exist for which kind of object and what `ALL` expands to. `roles.rs` holds the names of the system roles and the test for a role that would contain itself.
3. **Execute (`snowmock-service`, `grant_exec.rs`).**
   - The object and the grantee must exist (`002003` otherwise). A role exists when it is stored or is a system role (`ACCOUNTADMIN`, `ORGADMIN`, `PUBLIC`, `SECURITYADMIN`, `SYSADMIN`, `USERADMIN`), which snowmock doesn't store. A user exists when it is stored or is the session's own user.
   - A table name also finds a view, a materialized view and the other kinds of table that snowmock stores as generic objects. The grant is then on that object, and `granted_on` says `VIEW`.
   - Each privilege is checked against the list for the object's kind before anything is stored, so a statement that fails stores nothing.
   - `ON ALL …` is expanded to the objects that exist at that moment.
   - `granted_by` is the session's current role.
   - A role granted to a role or a user is stored as `USAGE` on the role, which is how `SHOW GRANTS TO ROLE` shows it.
4. **Store (`snowmock-catalog`, `grant.rs`).** `MetadataStore` has `grant`, `revoke` and `grants`. A grant is a privilege, a securable (the account, an object's key, or a future rule for a type in a schema or database), a grantee (role or user), the grant option, the grantor and the time. Both stores keep one list in the order granted and change it with the same functions ([ADR 0012](../adr/0012-grants-in-the-catalog.md)):
   - a dropped or replaced object, schema or database takes the grants on it and in it;
   - a dropped role takes the grants to it and the grants of it; a dropped user takes the roles granted to the user;
   - a renamed table, object, role or user keeps its grants;
   - a created table, schema or object gets the future grants for its type.
5. **Show.** `SHOW GRANTS ON <object>` puts a row for the owner first (`OWNERSHIP`, held by and granted by the object's `owner`), then the stored grants in the order granted. `SHOW GRANTS TO ROLE` lists what the role owns the same way, then its grants. `SHOW ROLES` counts the grants for `assigned_to_users`, `granted_to_roles` and `granted_roles`.

`GRANT` and `REVOKE` commit an open transaction first, like other statements that change the catalog ([transactions](transactions.md)).

Both statements report the `statementTypeId` recorded for `GRANT ROLE` and `REVOKE ROLE` (`0x6600`, `0x6700`), and return `Statement executed successfully.`

## Differences

- **Nothing is checked.** No statement needs a privilege, `USE ROLE` accepts any name, and the role hierarchy gives nothing to anyone. A grant whose grantor would not be allowed to make it in Snowflake is stored all the same.
- `granted_by` is always the current role. Snowflake names the owner of the object when the grantor acts through `MANAGE GRANTS`.
- `REVOKE` removes the privilege whoever granted it, as a role with `MANAGE GRANTS` does in Snowflake. Granting the same privilege again as the same role keeps the first grant and its time, and adds the grant option if the new statement has it.
- `REVOKE` without `CASCADE` of a privilege that the grantee granted on fails with `SNOWMOCK-0001`: Snowflake fails too, with an error that isn't recorded. A grant counts as granted on when its `granted_by` is the grantee.
- Granting a role to itself, or to a role below it, fails with `SNOWMOCK-0001`. Snowflake refuses a cycle too, with an error that isn't recorded.
- A privilege that is not in snowmock's list for the object's kind fails with `SNOWMOCK-0001`, whether Snowflake has no such privilege or snowmock doesn't know it. Kinds without a list (most of the newer object types, and roles) take no grants. `ALL` on the account, on a tag or on a policy is refused.
- The rows `ALL` expands to come from the documentation's lists, not from a recording. For a schema it is a fixed list of `CREATE <type>` privileges plus `ADD SEARCH OPTIMIZATION`, `APPLYBUDGET`, `MODIFY`, `MONITOR` and `USAGE`.
- Functions and procedures take no grants (`SNOWMOCK-0001`): their name in `SHOW GRANTS` includes the return type, which snowmock doesn't keep (#432). For the same reason `SHOW GRANTS TO ROLE` leaves out the functions a role owns.
- Grants on a dropped object are gone. `UNDROP` of the object doesn't bring them back.
- `SHOW GRANTS ON ACCOUNT` lists only what was granted. Snowflake also lists the privileges its system roles have from the start. For the same reason `SHOW GRANTS TO ROLE` of a system role shows only what the role owns or was granted.
- `SHOW GRANTS TO USER` and `SHOW GRANTS` list roles only, with the columns `created_on`, `role`, `granted_to`, `grantee_name`, `granted_by`. Snowflake's documentation now shows more columns there, for privileges granted to users directly, which snowmock refuses (#433).
- `SHOW GRANTS OF ROLE` and `SHOW GRANTS TO USER` have no `expires_on` column, and timed grants of a role are refused.
- The session's own user can be granted roles without being a stored user. It still doesn't appear in `SHOW USERS`.
- The order of rows is the order granted, with ownership first. Snowflake's order isn't recorded.
- `CREATE OR REPLACE TABLE … COPY GRANTS` is not supported (`SNOWMOCK-0001`), so a replaced table never loses its grants silently. `CREATE OR REPLACE VIEW … COPY GRANTS` is still accepted, and the view's grants are dropped (#431).
- `SHOW GRANTS ON ROLE r` lists the owner and every grant of the role, to roles and to users. A system role is not a stored object, so `SHOW GRANTS ON ROLE SYSADMIN` fails with `002003`.
- No conformance cases exist yet, so these commands are L2.

### Not verified against Snowflake

Nothing here was run on a real account. `scripts/record/cases/round2/40_grants.sql` holds the statements that need no new role; the rest need two roles and a user, which the recording script doesn't create.

- [ ] `GRANT SELECT ON TABLE t TO ROLE PUBLIC`: the status text. snowmock: `Statement executed successfully.` The same for a bulk grant (`ON ALL TABLES IN SCHEMA s`); Snowflake may add the number of objects.
- [ ] `SHOW GRANTS ON TABLE t`: columns, their types, and the order of rows. snowmock: `created_on` (`TIMESTAMP_LTZ`), then eight text columns, `grant_option` as the text `true` or `false`; ownership first, then the order granted.
- [ ] `GRANT SELECT ON t TO PUBLIC` and `SHOW GRANTS ON t`, without `TABLE` and `ROLE`. snowmock accepts both.
- [ ] `GRANT SELECT ON TABLE v TO ROLE PUBLIC` where `v` is a view, and `SHOW GRANTS ON TABLE v`. snowmock accepts them; `granted_on` is `VIEW`.
- [ ] `name` for `CREATE TABLE "lower" (…)`. snowmock: `DB.SCHEMA."lower"`.
- [ ] `GRANT ALL ON TABLE t`, `ON VIEW v`, `ON SCHEMA s`, `ON DATABASE d`, `ON WAREHOUSE w`, `ON STAGE st` (internal): the rows of `SHOW GRANTS ON` afterwards. snowmock: the lists of `privileges.rs`.
- [ ] `GRANT USAGE ON TABLE t TO ROLE PUBLIC` and `GRANT FLY ON TABLE t TO ROLE PUBLIC`: the errors. snowmock: `SNOWMOCK-0001` for both.
- [ ] `GRANT SELECT ON TABLE t TO ROLE no_such_role`, `… ON TABLE no_such_table …`: code and message. snowmock: `002003`, `Role 'NO_SUCH_ROLE' does not exist or not authorized.` and `Table 'DB.S.NO_SUCH_TABLE' does not exist or not authorized.`
- [ ] The same `GRANT` twice, the second `WITH GRANT OPTION`: one row or two, and its `created_on`. snowmock: one row, the first time, option `true`.
- [ ] `REVOKE SELECT ON TABLE t FROM ROLE PUBLIC` when nothing is granted. snowmock: succeeds.
- [ ] `SHOW FUTURE GRANTS IN SCHEMA s` after `GRANT SELECT ON FUTURE TABLES IN SCHEMA s` and `… IN DATABASE d`: columns, `name` (snowmock: `D.S.<TABLE>`), and whether `IN SCHEMA` lists the database's rule (snowmock: no; `IN DATABASE` lists `D.<TABLE>` and not the schemas' rules).
- [ ] A table created under a future grant: `granted_by` of its `SELECT` row. snowmock: the role that made the future grant.
- [ ] `CREATE OR REPLACE TABLE t` and `ALTER TABLE t RENAME TO u` under grants, then `SHOW GRANTS ON`. snowmock: gone; kept.
- [ ] `DROP TABLE t`, `UNDROP TABLE t`, `SHOW GRANTS ON TABLE t`. snowmock has no `UNDROP TABLE` yet; for the object types that have it, the grants don't come back.
- [ ] `REVOKE ALL ON ALL TABLES IN DATABASE d FROM ROLE PUBLIC`: the documented syntax has only `IN SCHEMA` for `REVOKE`. snowmock accepts both.
- [ ] `SHOW GRANTS ON TABLE t LIMIT 1`. snowmock: the first row.

- [ ] `BEGIN`, `INSERT INTO t VALUES (1)`, `GRANT SELECT ON TABLE t TO ROLE PUBLIC`, `ROLLBACK`: is the row there? snowmock: yes, `GRANT` and `REVOKE` commit the open transaction like other DDL ([transactions](transactions.md)).

Needing roles and a user (`CREATE ROLE a`, `CREATE ROLE b`, `CREATE USER u`):

- [ ] `GRANT ROLE a TO ROLE b`, `GRANT ROLE a TO USER u`, then `SHOW GRANTS OF ROLE a`, `SHOW GRANTS TO ROLE b`, `SHOW GRANTS TO USER u`, `SHOW GRANTS`: columns and rows. snowmock: five columns for `OF ROLE`, `TO USER` and the bare form; `USAGE` on `ROLE` `A` in `TO ROLE b`.
- [ ] `GRANT ROLE a TO ROLE a`, and `GRANT ROLE b TO ROLE a` after `GRANT ROLE a TO ROLE b`: the errors. snowmock: `SNOWMOCK-0001`.
- [ ] `GRANT SELECT ON TABLE t TO ROLE a WITH GRANT OPTION`, `USE ROLE a`, `GRANT SELECT ON TABLE t TO ROLE b`, `USE ROLE <first>`, `REVOKE SELECT ON TABLE t FROM ROLE a`: the error, and the rows after `… CASCADE`. snowmock: `SNOWMOCK-0001`; both rows gone.
- [ ] `REVOKE ROLE a FROM ROLE b` when it isn't granted. snowmock: succeeds.
- [ ] `SHOW GRANTS ON ROLE a`: whether the users the role is granted to are listed. snowmock: yes.
- [ ] `DROP ROLE a` with grants to it and of it, then `SHOW GRANTS ON TABLE t` and `SHOW GRANTS TO ROLE b`. snowmock: its rows are gone from both.
- [ ] `ALTER ROLE a RENAME TO c`: `grantee_name` and `granted_by` of existing rows. snowmock: `grantee_name` follows, `granted_by` keeps the old name.
- [ ] `SHOW ROLES` after the grants: `assigned_to_users`, `granted_to_roles`, `granted_roles`. snowmock: 1, 1 and 0 for `a`.

## Try it

```sql
CREATE DATABASE shop;
CREATE TABLE orders (id INT);
CREATE ROLE reporter;
GRANT USAGE ON DATABASE shop TO ROLE reporter;
GRANT SELECT ON ALL TABLES IN SCHEMA shop.public TO ROLE reporter;
GRANT SELECT ON FUTURE TABLES IN SCHEMA shop.public TO ROLE reporter;
SHOW GRANTS ON TABLE orders;            -- OWNERSHIP of the creating role, SELECT of REPORTER
SHOW GRANTS TO ROLE reporter;
SHOW FUTURE GRANTS IN SCHEMA shop.public;  -- SELECT on SHOP.PUBLIC.<TABLE>
GRANT ROLE reporter TO ROLE sysadmin;
SHOW GRANTS OF ROLE reporter;
REVOKE SELECT ON TABLE orders FROM ROLE reporter;
```
