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
  - Values of secret-like keys (`PASSWORD`, `SECRET`, `TOKEN`, `PRIVATE_KEY`, `CREDENTIALS`, `API_KEY`) are replaced with `********` before they reach the store. The value of such a property never ends up in `metadata.sqlite3`. One written in the kept text of a task, a pipe, an alert, a procedure or a function, in a statement that would mask it, is masked in the text as well (#1180, [ADR 0017](../adr/0017-external-stages-are-definitions.md)); v0.20.0 and earlier kept it there, and opening their data directory masks it. v0.19.0 and earlier kept `API_KEY` as written; opening their data directory masks it (#1174), but logs and copies made before keep it. The server's debug log masks the value after such a key too, wherever it stands in a statement ([ADR 0017](../adr/0017-external-stages-are-definitions.md)).
  - Argument types are normalised to base type names, e.g. `(NUMBER, VARCHAR)`.
- **Execution** (`snowmock-service`): names are resolved by scope, like tables, including the `090105`/`090106` errors.
  - A function named without argument types resolves to its only overload, if there is exactly one.
  - Status messages follow Snowflake's wording, e.g. `File format CSV_FF successfully created.`
- **Storage** (`MetadataStore`): one generic record per object, with key, subtype, owner, comment, properties and definition.
  - Dropping sets `dropped_on` instead of deleting, which is what makes `UNDROP` possible. `CREATE OR REPLACE` drops the old version the same way.
  - In SQLite, a partial unique index allows only one live version per key. Foreign keys remove a database's or schema's objects when it is dropped.

## Differences

These are L1 differences: the object is accepted and stored, and has no runtime effect. Views and scalar functions in SQL are the exceptions: a query can read or call them ([views and CTAS](views-and-ctas.md), [SQL functions](sql-functions.md)), while their DDL, `SHOW` and `DESCRIBE` stay generic.

- For most types `SHOW <objects>` returns generic columns (`created_on`, `name`, `database_name`, `schema_name`, `owner`, `comment`, `owner_role_type`), not each type's own columns. `DESCRIBE <object>` returns `property`/`value` rows. Matching the real columns of each type is the L2 work for that type. Warehouses, roles and users have it ([warehouses-roles-users](warehouses-roles-users.md)), and so do sequences ([sequences](sequences.md)) and tasks.
- `SHOW TASKS` and `DESCRIBE TASK` have Snowflake's columns (recorded 2026-12-27; `task_rows.rs`). `definition` is the body, `predecessors` their full names and `condition` what follows `WHEN`; `predecessors` are sorted as shown. snowmock keeps no `id` or user, so those and what only a run would give are NULL; the other parameters of a task aren't columns. `state` stays `suspended`, also after `RESUME`. A task made with a clause that isn't read (`EXECUTE AS USER`, whose `GET_DDL` text couldn't be recorded, or a tag) shows its whole definition, without predecessors and condition.
- **The root of a finalizer is in its schema.** A `CREATE TASK` or `ALTER TASK … SET FINALIZE` that names a root of another schema is `091479`, with the name as written (recorded 2026-12-30, #1332). A name that matches a task beside the finalizer means that task, also where Snowflake reads an unqualified name in the session's schema. A finalizer of this kind that v0.21.0 or earlier stored stays, and its `GET_DDL` text is refused when run again after its root's. A name with a dot is read by its parts, because the stored name has no quotes. A root that doesn't exist, or has a predecessor, is taken ([#1386](https://github.com/yusukensanta/snowmock/issues/1386)).
- `CREATE TASK` refuses a predecessor that isn't there (`091085`), itself (`091402`), one of another schema (`091413`, recorded for `ALTER TASK` only) and predecessors beside a `SCHEDULE` (`091400`), which `ALTER TASK ... SET SCHEDULE` refuses too. A task with a clause that isn't read is taken without these checks. An unqualified predecessor is looked for in the session's schema, as on Snowflake.
- Dropping a task cuts it from those that come after it, also in their `GET_DDL` (recorded 2026-12-27). Snowflake has no `ALTER TASK ... RENAME`; after one here, the task is no predecessor any more, and one moved to another schema has none. A task with a clause that isn't read keeps its text, as does one that an older version made: its predecessor shows again when a task is made under the name. A cycle is accepted, as Snowflake accepts it until the tasks are resumed (recorded 2026-12-27).
- **Passwords and keys in kept text** (#1180): `GET_DDL`, `SHOW TASKS` and `DESCRIBE PROCEDURE` or `FUNCTION` show `********` for the password or key of a `CREATE`/`ALTER` `USER`, `SECRET` or `INTEGRATION` statement in the text, where Snowflake shows it as written (recorded 2026-12-28). Masked too: such a statement written in a string of a JavaScript or Python body, or in strings that only blanks, `+` and brackets part. A body in another language and a text that v0.20.0 stored with broken quoting are read by rules, not by a parser of the language: unusual quoting can hide a value from them. Not masked, so don't write a real secret there: a positional argument or other plain data, a key that isn't named as a secret, a value in a comment, and a value put together when it runs.
- Properties are stored as written and not validated. Unknown keys and invalid values are accepted.
- Runtime actions (`ALTER WAREHOUSE ... SUSPEND`, `ALTER TASK ... RESUME`) succeed but do nothing. Tasks don't run and alerts don't fire. Internal stages do hold files ([stages](stages.md)), but a stage's properties other than `FILE_FORMAT` and `URL` have no effect.
- A task's body can be a block without `$$` (`AS BEGIN ... END`, `AS DECLARE ... END`), also in `MODIFY AS`; whether its blocks and branches begin and end is checked as for a procedure (`001003`), the statements inside are not. The position in that error is counted from the block's start, not the statement's. Inside a scripting block or a file run by `EXECUTE IMMEDIATE FROM`, the statement ends behind the block, not at a `;` in it; the same holds for `CREATE PROCEDURE` and `FUNCTION`. Where the block ends is read from the words that open and close one, so a name `begin` that starts a statement of the block can hide its end.
- `ALTER TASK ... { ADD AFTER | REMOVE AFTER | MODIFY AS | MODIFY WHEN | REMOVE WHEN }` rewrites the stored definition, which `DESCRIBE TASK` shows and `GET_DDL` writes ([get-ddl](get-ddl.md)). As recorded on Snowflake 2026-12-27: all named predecessors must exist (`091085`), in the task's schema (`091413`), and not be the task itself (`091402`); a task with a schedule can't have one (`091400`); only a predecessor the task has can be removed (`091417`); a statement that fails changes nothing. Differences: the body and the condition are not compiled (Snowflake rejects `SELEC 1`, and an unknown column in `WHEN`); the task's state is not checked, as tasks are never resumed here. A task with a clause that `GET_DDL` can't write, or that an older version made, is refused (`SNOWMOCK-0001`).
- Dropped versions are kept forever, with no retention period and no purge. `UNDROP` brings back the most recent version.
- Specialised tables (`DYNAMIC`, `ICEBERG`, `EXTERNAL`, `EVENT`, `HYBRID`, `INTERACTIVE`) are generic objects, and don't appear in `SHOW TABLES` or `SHOW OBJECTS`. Nor do materialized views appear in `SHOW OBJECTS`.
- Dynamic, materialized and event tables share their names with tables and views, as on Snowflake (recorded 2026-12-28): making one over another kind is `001998` (`Object 'X' already exists as EVENT_TABLE`), also with `OR REPLACE` or `IF NOT EXISTS`, and a `RENAME` or `UNDROP` onto it is `002002`. A temporary table or view can have the name of one, both ways. `DROP TABLE` drops a dynamic or event table. The other specialised tables share no names (not recorded), and `UNDROP TABLE` brings back none of these two.
- A data directory of 0.20.0 or earlier can hold two of them with one name. Both are listed. A query, `GET_DDL`, `DESCRIBE`, DML and `DROP TABLE` mean the table or view. `CREATE`, with `OR REPLACE` too, is refused until one of them is renamed or dropped.
- `SHOW [USER] FUNCTIONS` and `SHOW [USER] PROCEDURES` have Snowflake's columns and values (recorded 2026-12-26; `show_routines` in `show.rs`). `min_num_arguments` counts arguments with a default too, a default can be an array or an object, and a type is the same however it is spaced (#564; `INFORMATION_SCHEMA` shows `VECTOR` without its element type and size on Snowflake, which snowmock doesn't copy; see below for what versions up to v0.14.13 stored), and `STARTS WITH` and `LIMIT` are read and ignored, as there. Without `USER`, Snowflake also lists its own functions and procedures; snowmock doesn't. `secrets` and `external_access_integrations` are always empty here. A data metric function's argument is `TABLE(NUMBER, VARCHAR)` on Snowflake and has the columns' names here. How Snowflake shows an `OUT` argument of a procedure and the language of an external function is not recorded. dbt sends `SHOW USER FUNCTIONS IN <schema>` before every run.
- Versions up to v0.14.13 kept the text behind the arguments of a function or procedure without reading it. Opening such a data directory reads it (`upgrade.rs`): the language, return type, body and the rest are listed, and a signature is spelled as today (`VECTOR(FLOAT, 3)`); where the text can't be read, only the signature is. The names of the arguments were not kept, so they aren't listed, a default is marked only where the stored signature has it, and a call is refused until the routine is created again. Of two routines that then have one signature, the one made last stays and the other is dropped.
- Scopes were first assigned by hand. They have since been compared with a real account by running `SHOW <plural>` with each `IN` form (#36, #98), and the table follows that probe. Three types are still unsettled:
  - `ZEROCOPY CONNECTOR` stays account-level. Snowflake accepts `SHOW ZEROCOPY CONNECTORS IN SCHEMA`, but its output has no database or schema columns.
  - `APPLICATION ROLE` stays database-level. In Snowflake these roles belong to an application and are listed with `IN APPLICATION`, which snowmock does not support.
  - `ORGANIZATION USER` stays account-level. The probe account could not run its `SHOW`.
- `SHOW EVENT ROUTING TABLES` takes no `IN` clause (the type's `show_in` is false). As recorded on a real account (#115), every `IN` form fails with `000904` naming `TOK_IN` at the token after `IN`, and a bare trailing `IN` is a `001003` syntax error. One recorded exception isn't copied: for `IN APPLICATION <name>` Snowflake reports line 0, position 0. Other account-level types still accept the `IN` forms and ignore them.
- `SHOW EVENT ROUTING TABLES` also takes neither `STARTS WITH` nor `LIMIT` (the type's `show_filters` is false). As recorded on a real account (#132), `STARTS WITH` fails with `000904` naming `TOK_STARTS_WITH` at the token after `WITH`, and `LIMIT 5` fails with `002003` because Snowflake reads `LIMIT` as an object name (`Event Routing Table 'LIMIT' does not exist or not authorized.`). Not probed, so only guessed: a bare trailing `STARTS WITH` is reported as a `001003` syntax error like a bare `IN`, and any other word after the plural (which Snowflake probably also reads as an object name) is not modelled.
- `SHOW SCHEMA VARIABLES` lists snowmock's stored `VARIABLE` objects, and `SHOW VARIABLES` lists the session's `SET` variables ([sessions.md](sessions.md), #114). Snowflake's `SHOW SCHEMA VARIABLES` has the columns `created_on, name, database_name, schema_name, data_type, value, default, is_constant, owner, comment, owner_role_type` (recorded in #114, #241), and snowmock's output has the same columns. It stores no data type, value or default, so `data_type`, `value`, `default` and `is_constant` are NULL.
- `CREATE OR ALTER` and `WITH TAG (...)` are not handled specially. `WITH TAG` ends up in the definition. A name given as `IDENTIFIER('...')`, `IDENTIFIER(?)` or `IDENTIFIER($variable)` is replaced by the name before the statement is read ([stages](stages.md)).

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
