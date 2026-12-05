# Generic objects (fidelity L1)

## How Snowflake does it

Besides databases, schemas and tables, Snowflake has about a hundred object types: warehouses, roles, stages, file formats, tags, policies, integrations, tasks, and more. Each type has its own `CREATE` options and its own `SHOW`/`DESCRIBE` columns, but they all share one lifecycle:

- `CREATE` with `KEY = value` options and an optional `COMMENT`.
- `ALTER ... SET`, `UNSET` and `RENAME TO`, plus type-specific actions such as `SUSPEND`.
- `DROP`, and for many types `UNDROP`, which works because dropped objects stay in Time Travel for a while.
- Each type lives at one level: the account (warehouses), a database (database roles) or a schema (stages).
- Functions and procedures are identified by their name *and* argument types, so overloads can coexist.
- Some types share a namespace. `SHOW INTEGRATIONS` and `DROP INTEGRATION` cover API, storage, security and other integrations.

References: [SQL command reference](https://docs.snowflake.com/en/sql-reference/sql-all), [UNDROP](https://docs.snowflake.com/en/sql-reference/sql/undrop), [Object identifiers](https://docs.snowflake.com/en/sql-reference/identifiers-syntax).

## How snowmock does it

- **Type table** (`snowmock-catalog`, `object_types.rs`): 106 types, each with its `SHOW` plural, scope, documented verbs, whether it has a signature, and an optional `stored_as` (namespace).
  - The table was generated from the seeded registry.
  - The `registry_matches_object_types` test keeps the two in sync in both directions. Every statement the table supports must be L1 in the registry, and every registry entry this crate claims must be parsed.
- **Parsing** (`snowmock-sql`, `generic.rs`): sqlparser knows only a handful of these types, so the shared shape is parsed directly from sqlparser's tokens.
  - The longest type name wins, so `MATERIALIZED VIEW` beats `VIEW`.
  - Databases, schemas and tables fall through to the typed sqlparser path.
  - Leading `KEY = value` pairs become properties. Anything after them (a view's query, a function's body) is kept verbatim as the *definition*.
  - Values of secret-like keys (`PASSWORD`, `SECRET`, `TOKEN`, `PRIVATE_KEY`, `CREDENTIALS`) are replaced with `********` before they reach the store. Real credentials typed into a test never end up in `metadata.sqlite3`.
  - Argument types are normalised to base type names, e.g. `(NUMBER, VARCHAR)`.
- **Execution** (`snowmock-service`): names are resolved by scope, like tables, including the `090105`/`090106` errors.
  - A function named without argument types resolves to its only overload, if there is exactly one.
  - Status messages follow Snowflake's wording, e.g. `File format CSV_FF successfully created.`
- **Storage** (`MetadataStore`): one generic record per object, with key, subtype, owner, comment, properties and definition.
  - Dropping sets `dropped_on` instead of deleting, which is what makes `UNDROP` possible. `CREATE OR REPLACE` drops the old version the same way.
  - In SQLite, a partial unique index allows only one live version per key. Foreign keys remove a database's or schema's objects when it is dropped.

## Differences

These are L1 differences: the object is accepted and stored, and has no runtime effect.

- `SHOW <objects>` returns generic columns (`created_on`, `name`, `database_name`, `schema_name`, `owner`, `comment`, `owner_role_type`), not each type's own columns. `DESCRIBE <object>` returns `property`/`value` rows. Matching the real columns of each type is the L2 work for that type, starting with the ones the Terraform provider reads: warehouses, roles and users.
- Properties are stored as written and not validated. Unknown keys and invalid values are accepted.
- Runtime actions (`ALTER WAREHOUSE ... SUSPEND`, `ALTER TASK ... RESUME`) succeed but do nothing. Tasks don't run, alerts don't fire, and stages hold no files.
- Dropped versions are kept forever, with no retention period and no purge. `UNDROP` brings back the most recent version.
- Specialised tables (`DYNAMIC`, `ICEBERG`, `EXTERNAL`, `EVENT`, `HYBRID`, `INTERACTIVE`) are generic objects, so they don't share a namespace with tables and don't appear in `SHOW TABLES`. Views don't appear in `SHOW OBJECTS`.
- `SHOW FUNCTIONS` and `SHOW PROCEDURES` list only user-created objects, not built-ins.
- Some scopes were assigned by hand and still need checking against real Snowflake (#36). Several newer types are affected (`GATEWAY`, `EXTERNAL AGENT`, `RESTRICTED SESSION SCOPE` and others).
- `CREATE OR ALTER`, `IDENTIFIER(...)` names, and `WITH TAG (...)` are not handled specially. `WITH TAG` ends up in the definition.

## Try it

```sql
CREATE WAREHOUSE compute_wh WAREHOUSE_SIZE = 'XSMALL' COMMENT = 'etl';
SHOW WAREHOUSES LIKE 'compute%';
ALTER WAREHOUSE compute_wh SET WAREHOUSE_SIZE = 'SMALL';
DESCRIBE WAREHOUSE compute_wh;
CREATE DATABASE shop;
CREATE TAG cost_center;
DROP TAG cost_center;
UNDROP TAG cost_center;   -- Tag COST_CENTER successfully restored.
```
