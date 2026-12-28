# Grants: GRANT, REVOKE and SHOW GRANTS (fidelity L2)

**Grants are stored and shown, and nothing is checked: any role can do anything.** A statement never fails because the session's role lacks a privilege, and a revoked privilege stops nothing. What this note describes is the bookkeeping: what `GRANT` and `REVOKE` change and what `SHOW GRANTS` reads back, which is what scripts, dbt and the Terraform provider look at.

## How Snowflake does it

- **Privileges** are granted on a securable object (the account, a database, a schema, a table, …) to a role. Each object type has its own list of privileges. `ALL [PRIVILEGES]` grants every privilege of the type except `OWNERSHIP`.
- **Roles** are granted to other roles, which builds a hierarchy (the parent can do what the child can), and to users.
- **Ownership.** Every object has one owning role, which holds `OWNERSHIP` on it. `SHOW GRANTS ON <object>` lists it as a row like any other privilege. It moves only with `GRANT OWNERSHIP`, which fails while there are other grants on the object, unless the statement says `COPY CURRENT GRANTS` (they stay, and the new owner becomes their grantor) or `REVOKE CURRENT GRANTS`. When a role is dropped or replaced, the role that does it becomes the owner of its objects.
- **The grantor** of each grant is recorded (`granted_by`). The same privilege can be granted to the same role by several grantors, and each is its own grant. A plain `REVOKE` removes the grants the current role made; a role with `MANAGE GRANTS` removes all of them.
- **Order of checks.** Snowflake looks for the object, then for the grantee, then at the privilege.
- **`WITH GRANT OPTION`** lets the grantee grant the privilege on. `REVOKE` defaults to `RESTRICT` and fails when the grantee has granted the privilege on to someone else; `CASCADE` revokes those grants too. `REVOKE GRANT OPTION FOR` takes only the option away. Revoking something that was never granted succeeds.
- **Bulk and future grants.** `ON ALL <plural> IN SCHEMA | DATABASE` grants on every object of the type that exists now. `ON FUTURE <plural> IN …` is a rule: objects created later get the grant. When a schema and its database both have future grants for a type, only the schema's apply.
- **`SHOW GRANTS`** has several forms with different columns: `ON` an object or the account, `TO ROLE`, `TO USER`, `OF ROLE`, and `SHOW FUTURE GRANTS IN SCHEMA | DATABASE`. Without a clause it lists the roles of the current user. The rows are sorted, not in the order granted.
- **Transactions.** `GRANT` and `REVOKE` stand outside an open transaction: unlike DDL they don't commit it, and a `ROLLBACK` doesn't undo them.
- **dbt** reads `show grants on <relation>` and then sends one `grant <privilege> on <relation> to <role>` or `revoke … from <role>` per privilege and grantee, without the words `TABLE` and `ROLE`. It reads the columns `privilege`, `granted_to` and `grantee_name`, and skips `OWNERSHIP`.
- **Terraform** (provider 2.25) sends one statement for each grant resource, with quoted names and the words `TABLE` and `ROLE`. It reads back with `SHOW GRANTS ON` the object, `SHOW GRANTS OF ROLE` and `SHOW FUTURE GRANTS IN SCHEMA`. To destroy `snowflake_grant_ownership` it gives the object back to its own role. `clients/terraform` runs all of this in CI.

References: [GRANT OWNERSHIP](https://docs.snowflake.com/en/sql-reference/sql/grant-ownership), [GRANT privileges](https://docs.snowflake.com/en/sql-reference/sql/grant-privilege), [REVOKE privileges](https://docs.snowflake.com/en/sql-reference/sql/revoke-privilege), [GRANT ROLE](https://docs.snowflake.com/en/sql-reference/sql/grant-role), [REVOKE ROLE](https://docs.snowflake.com/en/sql-reference/sql/revoke-role), [SHOW GRANTS](https://docs.snowflake.com/en/sql-reference/sql/show-grants), [Access control privileges](https://docs.snowflake.com/en/user-guide/security-access-control-privileges), [dbt grants](https://docs.getdbt.com/reference/resource-configs/grants).

## How snowmock does it

1. **Parse (`snowmock-sql`, `grant.rs`).** `GRANT`, `REVOKE` and `SHOW [FUTURE] GRANTS` are read from tokens, like the generic DDL, into `Compiled::Grant` and `Compiled::ShowGrants`. This crate doesn't decide what a privilege or a type means. A privilege is the words up to the next comma or `ON`.
   - `ON <name>` without a type is a table, as dbt writes it.
   - A name whose first part is the word of a type (`ON model.public.t`) is a table.
   - Forms snowmock doesn't have fail with `SNOWMOCK-0001`: shares, applications, `GRANT ROLE … FOR INTERVAL | UNTIL`, and `INCLUDE HIERARCHY`.
2. **Privilege lists (`snowmock-governance`, `privileges.rs`).** One table says which privileges exist for which kind of object and what `ALL` expands to, as recorded (below). `roles.rs` holds the names of the system roles, which of them are granted to each other, and the test for a role that would contain itself.
3. **Execute (`snowmock-service`, `grant_exec.rs`).**
   - The object and the grantee must exist (`002003` otherwise). A role exists when it is stored or is a system role (`ACCOUNTADMIN`, `ORGADMIN`, `PUBLIC`, `SECURITYADMIN`, `SYSADMIN`, `USERADMIN`), which snowmock doesn't store. As a grantee, a user exists when it is stored or is the session's own user.
   - `TABLE` and `VIEW` find the same things: a table, a view, a materialized view and the other kinds of table that snowmock stores as generic objects. `granted_on` says what was found.
   - Each privilege is checked against the list for the object's kind before anything is stored, so a statement that fails stores nothing. A privilege of another kind is `003008`, `CREATE` of an unknown type `398014`, a word that is no privilege `001003`, `OWNERSHIP` in a list `003950`.
   - `ON ALL …` checks the privileges, and is then expanded to the objects that exist at that moment.
   - On a stage, `WRITE` can't be held without `READ` (`003040`) and an internal stage has no `USAGE` (`003038`). `ON ALL STAGES` passes over the stages where that fails.
   - `REVOKE … RESTRICT` (the default) fails, and `CASCADE` revokes further, when the grantee granted the privilege on with its grant option. What it granted without holding the option (as an owner does) doesn't count.
   - `granted_by` is the session's current role.
   - A role granted to a role or a user is stored as `USAGE` on the role, which is how `SHOW GRANTS TO ROLE` shows it. The clauses `WITH GRANT OPTION` (to a role only), `GRANT OPTION FOR`, `RESTRICT` and `CASCADE` are accepted as in Snowflake; the last two change nothing. A cycle is `003010`.
   - `GRANT OWNERSHIP` changes the `owner` of the objects, all or none. A grant on one of them stops it (`003036`) without a clause, except where the role owns the object already. `ON FUTURE` is refused (`SNOWMOCK-0001`).
   - `DROP ROLE` and `CREATE OR REPLACE ROLE` make the current role the owner of what the role owned, and `ALTER ROLE … RENAME` the new name; the session that renames its own role goes on under the new name. A stored role with a system role's name owns nothing: the system role is still there.
4. **Store (`snowmock-catalog`, `grant.rs`).** `MetadataStore` has `grant`, `revoke` and `grants`, and `transfer` and `reassign` for owners. A grant is a privilege, a securable (the account, an object's key, or a future rule for a type in a schema or database), a grantee (role, database role or user), the grant option, the grantor and the time. The SQLite store leaves a row whose kind of grantee it doesn't know as it is, neither read nor rewritten, and warns when it opens (up to v0.17.0 it read such a row as a grant to a role, and rewrote it as one). It stays under its object's name when the object is dropped or renamed, and one in the tables of dropped objects, which no version writes, would go with an `UNDROP`. So grants to and of database roles are in tables of their own (`database_role_grants` and its like for dropped versions), which v0.17.0 and earlier never read. A database role holds nothing outside its database: a copy or a move that would give it that drops the grant. Both stores keep one list and change it (in the order granted, except that `SqliteStore` puts the grants of database roles after the others; what `SHOW` prints is sorted) with the same functions ([ADR 0014](../adr/0014-grants-in-the-catalog.md)):
   - a dropped or replaced object, schema or database takes the grants on it and in it. Each dropped version of an object that `UNDROP` can restore keeps its own, out of sight, and gets them back;
   - a dropped role takes the grants to it and the grants of it; a dropped user takes the roles granted to the user;
   - a renamed table, object, role or user keeps its grants;
   - a created table, schema or object gets the future grants for its type.
5. **Show.** `SHOW GRANTS ON <object>` adds a row for the owner (`OWNERSHIP`, held by and granted by the object's `owner`) to the stored grants and sorts by grantee, then privilege. `SHOW GRANTS TO ROLE` does the same with what the role owns, and sorts by type, name and privilege; `TO USER` sorts alike and `OF ROLE` by grantee. `SHOW GRANTS ON ROLE` leaves out the users the role is granted to. `SHOW ROLES` counts the grants for `assigned_to_users`, `granted_to_roles` and `granted_roles`.

`GRANT` and `REVOKE` leave an open transaction as it is ([transactions](transactions.md)).

Both statements report the `statementTypeId` recorded for `GRANT ROLE` and `REVOKE ROLE` (`0x6600`, `0x6700`). The status is `Statement executed successfully.`, followed by `N objects affected.` for a bulk `GRANT` (the objects) and for a `REVOKE` of privileges (the grants that went; with `ON ALL`, the objects that lost one).

## Differences

- **Nothing is checked.** No statement needs a privilege, `USE ROLE` accepts any name, and the role hierarchy gives nothing to anyone. A grant whose grantor would not be allowed to make it in Snowflake is stored all the same.
- `granted_by` is always the current role. Snowflake names the owner of the object when the grantor acts through `MANAGE GRANTS`.
- `REVOKE` removes the privilege whoever granted it, as a role with `MANAGE GRANTS` does in Snowflake.
- `REVOKE` without `CASCADE` of a privilege that the grantee granted on fails with `SNOWMOCK-0001`: Snowflake fails too, with an error that isn't recorded.
- Kinds without a privilege list (most of the newer object types) take no grants (`SNOWMOCK-0001`). A privilege that Snowflake has and snowmock doesn't know fails with `001003`, as if it were no privilege. `ALL` on a network policy is refused.
- `003008` names the type `TABLE` for every kind of table and view, and `POLICY` for a masking or row access policy. That is recorded for a table, a view and a masking policy only.
- "Does not exist" errors end after "not authorized." Snowflake adds a sentence about the privileges the primary role needs.
- **Functions and procedures** take grants, named with their argument types (recorded 2026-12-27): `SHOW GRANTS` lists them as `DB.SCHEMA.F(NUMBER, DEFAULT VARCHAR)`, without names or a return type, and `SHOW GRANTS TO ROLE` has the ones a role owns. `ALL` is `APPLY COMMENT`, `MONITOR` and `USAGE`. Without argument types the statement is `090208`. `ON FUTURE FUNCTIONS | PROCEDURES` gives the privileges to those made later. A data metric function, whose argument is a `TABLE(...)` with column names, isn't found by `TABLE(<types>)` (`002003`). The message of `002003` lacks Snowflake's sentence about the primary role. Up to v0.17.0 all of these were refused.
- **Database roles** (recorded 2026-12-27; up to v0.17.0 refused) take and lose privileges on their database and what is in it, with `WITH GRANT OPTION` and `ON ALL`. `SHOW GRANTS TO DATABASE ROLE` lists them, with the `USAGE` on the database that the role has from the start, which no role granted; `SHOW GRANTS ON` lists the others. `GRANT DATABASE ROLE` gives one to a role or to a database role of the same database (a cycle is `003010`; `WITH GRANT OPTION` and `GRANT OPTION FOR` work), and `SHOW GRANTS OF | ON DATABASE ROLE` list who has it. Still `SNOWMOCK-0001`: a database role for a user, a share or a database role of another database, future grants and ownership to a database role, and privileges outside its database (Snowflake's error for these isn't recorded). `SHOW DATABASE ROLES IN DATABASE` counts who has each role and what it has (up to v0.18.0 it had a `database_name` column and no counts), with `is_inherited` `Y` for one the session's role has; without `IN` it is Snowflake's error `000004`. `IN d` is the database `d`; `IN d.s` (`002043`), `IN SCHEMA` (`002041`) and `IN ACCOUNT` (`391839`) are errors (up to v0.18.0 the first two forms with a schema listed the current database). `SHOW ROLES`, `APPLICABLE_ROLES` and `ENABLED_ROLES` don't count or list these grants; what Snowflake shows there isn't recorded. Secondary roles don't count for `is_inherited` (not recorded). Not recorded: whether `SHOW GRANTS ON DATABASE` lists the automatic `USAGE` (snowmock doesn't).
- Grants to and of database roles don't follow what v0.17.0 or earlier does to a data directory: an account role that such a version drops, and that is created again, finds the database roles it had. And an `UNDROP` in one version of a table, schema or database that the other dropped loses the grants of database roles on it.
- `UNDROP` brings an object's grants back as they were, as Snowflake does (recorded for a table only, #439). A role or user that was dropped meanwhile doesn't get them back, even if one of its name was made again; one with a new name does. What Snowflake does there isn't recorded. Versions up to v0.14.13 don't know these grants: if one drops or renames the role in between, `UNDROP` here brings them back under the old name.
- Without `MANAGE GRANTS`, a role in Snowflake can give away a view (`003645` otherwise), or use `COPY CURRENT GRANTS` (`003001` otherwise), only if the new owner is a role that its session has too. snowmock doesn't check that.
- `SHOW GRANTS ON ACCOUNT` lists only what was granted. Snowflake also lists the privileges its system roles have from the start. In the same way the forms for roles leave out that the system roles are granted to each other; the test for a cycle knows it.
- **Privileges for a user** (recorded 2026-12-27; up to v0.17.0 refused): `SHOW GRANTS ON` lists them with `granted_to` `USER`, and `SHOW GRANTS TO USER` with no `role`. On the account, with `WITH GRANT OPTION` or on future objects they are `SNOWMOCK-0001` (not recorded). Snowflake's `SHOW GRANTS TO USER` also lists what belongs to the user's personal database, which snowmock doesn't have.
- `expires_on` is always NULL, and timed grants of a role are refused.
- The system roles aren't stored, so `CREATE ROLE`, `DROP ROLE` and a rename take their names like any other. Once `sysadmin` is stored that way, dropping or replacing it drops the grants to it and of it, and renaming it takes them along. What the system role owns stays.
- The session's own user can be granted roles without being a stored user. It still doesn't appear in `SHOW USERS`, and `… ON USER` doesn't find it.
- `COPY GRANTS` writes the grants right after it creates the object, not in the same step, so another session can see the new object without them for a moment.
- `COPY GRANTS` is refused (`SNOWMOCK-0001`) where a temporary and a permanent object of one name would be involved.
- After `COPY GRANTS`, what the old owner granted has the creating role as `granted_by`, and what another role granted keeps it. Snowflake's `granted_by` with two roles isn't recorded.
- `GRANT OWNERSHIP ON FUTURE …`, and of a system role, is refused (`SNOWMOCK-0001`).
- Another session that uses a role goes on with the old name when the role is renamed, and what it creates then belongs to a role that doesn't exist.
- `GRANT`, `REVOKE` and other DDL (not `UNDROP`) run one after the other, whatever they are on. Where two sessions change the same object at the same moment, Snowflake may let one fail; here both succeed if they can one after the other. A `SHOW` doesn't wait for them.
- No conformance cases exist yet, so these commands are L2.

## Recorded on Snowflake

Run on 2026-12-25 against Snowflake 10.44 with a role that may create roles but has no `MANAGE GRANTS`. snowmock does the same unless **Differences** says otherwise.

- **Status.** `GRANT` on one object, `GRANT ROLE` and `REVOKE ROLE`: `Statement executed successfully.` A `REVOKE` of `SELECT, INSERT, UPDATE` of which two were held adds `2 objects affected.`, and one of nothing held `0 objects affected.` `GRANT SELECT, INSERT ON ALL TABLES` in a schema of two tables adds `2 objects affected.`, also the second time. `REVOKE SELECT, INSERT ON ALL TABLES` counts tables too: 4 for five grants on four tables.
- **Columns.** `ON`: `created_on`, `privilege`, `granted_on`, `name`, `granted_to`, `grantee_name`, `grant_option`, `granted_by`, `granted_by_role_type`. `TO ROLE`: the same without the last. `OF ROLE`: `created_on`, `role`, `granted_to`, `grantee_name`, `granted_by`, `expires_on`. `TO USER` and without a clause: `created_on`, `privilege`, `granted_on`, `name`, `role`, `granted_to`, `grantee_name`, `grant_option`, `granted_by`, `expires_on`. The two dates are `TIMESTAMP_LTZ(3)`, the rest text.
- **Order.** `ON`: by grantee, then privilege; `OWNERSHIP` has no special place. `TO ROLE` and `TO USER`: by type, name, privilege; `"o"` comes before `O`, so the quotes count. `OF ROLE`: by grantee, roles and users mixed.
- **Names.** `DB.SCHEMA."g lower"`. `ON t` and `TO r` work without `TABLE` and `ROLE`. `GRANT … ON TABLE` finds a view, and `ON VIEW` a table. `ON TAG.t` is the table `T` in the schema `TAG`, and `ON STAGE TO ROLE r` the table `STAGE`.
- **Granting again** with `WITH GRANT OPTION` leaves one row with the option.
- **`ALL`** gives, beside what the documentation lists, privileges it doesn't mention. Recorded for a table, view, materialized view, internal and external stage, sequence, file format, stream, task, pipe, tag, secret, warehouse, masking policy, row access policy, schema (92 rows) and database. For the account the list comes from the error of a role that may not grant most of them. The lists are in `privileges.rs`.
- **Errors.** `GRANT USAGE ON TABLE t`: `003008`, `42601`, also for `ON ALL TABLES` in an empty schema. `GRANT FLY ON TABLE t`: `001003`. `GRANT CREATE BANANA ON SCHEMA s`: `398014`, `02000`. `GRANT SELECT, OWNERSHIP`: `003950`, `42601`. A cycle: `003010`, `42601`. A missing table or view: `002003`, `42S02`; anything else missing: `002003`, `02000`. `SHOW GRANTS … LIMIT 0`: `090037`, `22023`. `GRANT USAGE ON ROLE r`: `391811`, `0A000`. `GRANT IMPORTED PRIVILEGES` on a database that is no share: `003022`, `0A000`. `GRANT ROLE r TO USER u WITH GRANT OPTION`: `000002`, `0A000`. On an internal stage `GRANT USAGE` is `003038` and `REVOKE USAGE` succeeds with `0 objects affected.`; `WRITE` without `READ` is `003040` on both kinds of stage.
- **Roles.** `GRANT ROLE a TO ROLE b WITH GRANT OPTION`, `REVOKE GRANT OPTION FOR ROLE a FROM ROLE b` and `REVOKE ROLE a FROM ROLE b CASCADE` work. `SHOW GRANTS OF ROLE` shows `SYSADMIN` and `SECURITYADMIN` granted to `ACCOUNTADMIN`, `USERADMIN` to `SECURITYADMIN`, and `ORGADMIN` and `PUBLIC` to no role.
- **Following an object.** A rename keeps the grants, `CREATE OR REPLACE` drops them, `COPY GRANTS` keeps them, and `DROP TABLE` with `UNDROP TABLE` brings them back. A renamed role keeps the grants to it and of it; a dropped role takes both.
- **`COPY GRANTS`** (2026-12-26). `CREATE OR REPLACE TABLE`, the same `AS SELECT`, and `CREATE OR REPLACE VIEW` keep the grants of the object they replace, with the grant option, and `created_on` is the time of the replacement. `LIKE` copies the source's grants to a new table, and over an existing one the new table has both. `CLONE` copies the source's grants to a new table, and over an existing one keeps that table's only. Without `OR REPLACE`, `LIKE` or `CLONE`, also with `IF NOT EXISTS`, it is `002008` / `55000`; for a function the message ends with `Please use OR REPLACE`. A sequence has no such clause.
- **Ownership.** Any grant on the object stops a transfer, also one held by the new owner, and `USAGE` on a role that is granted to a role: `003036`, `23001`, naming the first by grantee and privilege. To the present owner the statement succeeds and changes nothing; with `REVOKE CURRENT GRANTS` it takes the grants. After `COPY CURRENT GRANTS`, `granted_by` is the new owner. `ON ALL` moves all or none, and counts objects that were the role's already. `ON TABLE` finds a view, `TO r` works without `ROLE`, and `WITH GRANT OPTION` is accepted. `REVOKE OWNERSHIP`: `003937`, `23001`. To a user: `511501`, `23001`. `ON ALL PIPES`: `003111`, `0A000`. `CREATE OR REPLACE ROLE`, like `DROP ROLE`, gives the old role's objects to the role that runs it. What a role owned under its old name went to the role that dropped it under the new one.
- **Transactions.** `BEGIN; INSERT …; GRANT SELECT ON TABLE t …; ROLLBACK;` leaves no row and keeps the grant. The same for `REVOKE`, `GRANT ROLE` and `GRANT OWNERSHIP`. With `COMMIT` both stay.

### Not verified against Snowflake

- [ ] `GRANT SELECT ON TABLE t TO ROLE a WITH GRANT OPTION`, `USE ROLE a`, `GRANT SELECT ON TABLE t TO ROLE b`, `USE ROLE <first>`, `REVOKE SELECT ON TABLE t FROM ROLE a`: the error, and the rows and the number in the status after `… CASCADE`. snowmock: `SNOWMOCK-0001`; both rows gone, `1 objects affected.`
- [ ] Future grants: the status of `GRANT` and `REVOKE … ON FUTURE` (snowmock: without a number), the order of `SHOW FUTURE GRANTS` (snowmock: as granted), `name` (snowmock: `D.S.<TABLE>`), whether `IN SCHEMA` lists the database's rule (snowmock: no; `IN DATABASE` lists `D.<TABLE>` and not the schemas' rules), and `granted_by` of a table created under one (snowmock: the role that made the future grant).
- [ ] `ALL` on the kinds that aren't in the recorded list above. Their lists (alert, dynamic table, event table, external table, external volume, failover group, Iceberg table, integration, replication group, resource monitor, user) come from the documentation.
- [ ] Future grants on stages. snowmock doesn't apply the rules for stages to them: a new internal stage can get `USAGE`, or `WRITE` without `READ`, and `ALL` stands for `READ` and `WRITE` on an external stage too.
- [ ] `GRANT READ, USAGE ON ALL STAGES` where some are internal. snowmock grants on each stage the ones that fit.
- [ ] `UNDROP` of anything but a table, and of an object whose grantee was dropped or renamed since the `DROP`.
- [ ] `ALTER ROLE a RENAME TO c`: `granted_by` of what `a` granted. snowmock: the new name.
- [ ] `GRANT OWNERSHIP ON FUTURE …`: the status, a second one for another role, and the owner of a new object. Refused by snowmock.
- [ ] `GRANT OWNERSHIP` of a role that is granted to a user, without a clause. snowmock: `003036`, as for a role.
- [ ] `COPY GRANTS` and future grants: snowmock follows the documentation, and applies none when there is an object to copy from. With `OR REPLACE` and nothing to copy from it applies them. Recording this needs `MANAGE GRANTS`.
- [ ] `COPY CURRENT GRANTS` where another role than the owner made one of the grants. snowmock keeps that `granted_by`.
- [ ] `DROP ROLE` of the session's own role, and `ALTER ROLE … RENAME` of it. snowmock: what a dropped one owned keeps its name as the owner; the session goes on with a renamed one.
- [ ] `DROP ROLE a`: what becomes of the grants `a` made. snowmock keeps them, with the name in `granted_by`.

## Try it

```sql
CREATE DATABASE shop;
CREATE TABLE orders (id INT);
CREATE ROLE reporter;
GRANT USAGE ON DATABASE shop TO ROLE reporter;
GRANT SELECT ON ALL TABLES IN SCHEMA shop.public TO ROLE reporter;
GRANT SELECT ON FUTURE TABLES IN SCHEMA shop.public TO ROLE reporter;
SHOW GRANTS ON TABLE orders;            -- SELECT of REPORTER, OWNERSHIP of the creating role
SHOW GRANTS TO ROLE reporter;
SHOW FUTURE GRANTS IN SCHEMA shop.public;  -- SELECT on SHOP.PUBLIC.<TABLE>
GRANT ROLE reporter TO ROLE sysadmin;
SHOW GRANTS OF ROLE reporter;
REVOKE SELECT ON TABLE orders FROM ROLE reporter;   -- 1 objects affected
```
