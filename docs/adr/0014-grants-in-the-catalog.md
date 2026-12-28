# 0014: Grants are catalog state that the store keeps in step

Date: 2026-12-25

## Context

`GRANT`, `REVOKE` and `SHOW GRANTS` are needed long before privilege checks: scripts and dbt send them, and the Terraform provider reads grants back. The `governance` crate is planned to hold the role graph and the checks (docs/design.md), which suggests that it should hold the grants too.

Grants also depend on almost every other object. They must go when a table, schema, database, role or user is dropped or replaced, follow a rename, and appear when an object is created under a future grant. Objects are created and dropped in many places of the service, and other work adds more (views, `CREATE TABLE … AS`, `CLONE`).

## Decision

1. **Grants are stored in the catalog**, behind `MetadataStore` (`grant`, `revoke`, `grants`), next to the objects they are on. `governance` holds what needs no state: the privileges of each object type and the rules of the role hierarchy. The service connects the two.
2. **The store keeps grants in step with objects.** `create_*`, `drop_*` and `update_*` of the store change the grants themselves. No caller can create or drop an object and forget its grants.
3. **Both stores share one implementation.** A store keeps the grants as one ordered list and changes it with the functions of `snowmock-catalog`'s `grant.rs`. `SqliteStore` reads the list, applies the function and writes the list back when it changed, in the transaction of the change it belongs to, instead of expressing each rule a second time in SQL. A statement that makes many grants hands them over at once, so the list is written once.
4. **Ownership is not a grant.** It stays the `owner` of the object, and `SHOW GRANTS` adds the `OWNERSHIP` row when it builds its output. `GRANT OWNERSHIP` changes the owner and the grants on the object in one step of the store (`transfer`).
5. **Nothing is checked yet.** A grant has no effect on what a statement may do.

## Consequences

- A new way to create or drop an object gets the right grants without knowing about them.
- Rewriting the list is linear in the number of grants for every change that touches one. An emulator holds hundreds of grants, not millions; if that changes, the SQLite store can move to targeted statements behind the same functions' tests.
- Privilege checks, when they come, read grants through the store and the role graph from `governance`; the split made here stays.
- An owner is a name on the object. When a role is renamed, dropped or replaced, the service has the store change it on every object the role owned (`reassign`). That is the one rule the store doesn't follow by itself: it would need to know the system roles, which own objects without being stored.

## Amendment, 2026-12-27: database roles

A database role is a third kind of grantee, and something that can be granted.

- In `SqliteStore` the grants to and of database roles are in tables of their own, `database_role_grants` and one `database_role_…` table for each table of grants on dropped versions. They are created when a data directory opens. The store joins them with the others when it reads, so the functions of `grant.rs` see one list.
- The reason is v0.17.0 and earlier. They read any grantee that isn't a user as an account role, and write it back as one: a row for database role `A` in `grants` would be a grant to the account role `A` there. They never read the new tables, so they don't show, use or change these grants. A database role granted to an account role goes there too, or they would list it.
- The price: what such a version drops or renames doesn't take these grants along. A database role that is created removes what is left under its name; an account role that is created again can find the database roles of the one before it.
