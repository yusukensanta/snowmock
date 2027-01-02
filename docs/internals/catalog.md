# Catalog: databases, schemas and tables (fidelity L2)

Every other object type (warehouses, stages, tags, ...) is stored generically; see [generic-objects.md](generic-objects.md).

## How Snowflake does it

Snowflake keeps object metadata (databases, schemas, tables and their columns) in the cloud services layer, in a transactional key-value store (FoundationDB). DDL, `USE`, `SHOW` and `DESCRIBE` only touch that metadata, so they run without a warehouse and return straight away.

Behaviour that clients notice:

- Unquoted identifiers are stored upper-case; double-quoted ones keep their exact case.
- A new database gets a `PUBLIC` schema, and `CREATE DATABASE` / `CREATE SCHEMA` make the new object the session's current one. `CREATE SCHEMA` takes `TRANSIENT` and `COMMENT`; a `COMMENT` or `DATA_RETENTION_TIME_IN_DAYS` written twice in the same spelling is `001424`, also for a schema that exists (recorded 2026-12-30). `VOLATILE` is another word for `TEMPORARY`; a new table has change tracking and schema evolution off and a retention of 1 day (recorded 2026-12-27).
- DDL returns a single `status` column with a sentence such as `Table ORDERS successfully created.`
- `IF NOT EXISTS` and `IF EXISTS` turn the "already exists" (002002) and "does not exist" (002003) errors into status messages.
- An unqualified name needs a current database (and, for tables, a current schema). Without one the statement fails with error 090105 or 090106.
- `SHOW` commands return fixed column lists. Snowflake adds columns over time, so snowmock keeps the expected lists in `registry/schemas/` and tests against them.

References: [CREATE DATABASE](https://docs.snowflake.com/en/sql-reference/sql/create-database), [CREATE TABLE](https://docs.snowflake.com/en/sql-reference/sql/create-table), [USE DATABASE](https://docs.snowflake.com/en/sql-reference/sql/use-database), [SHOW TABLES](https://docs.snowflake.com/en/sql-reference/sql/show-tables), [DESCRIBE TABLE](https://docs.snowflake.com/en/sql-reference/sql/desc-table), [Identifier requirements](https://docs.snowflake.com/en/sql-reference/identifiers-syntax).

## How snowmock does it

1. **Compile (`snowmock-sql`).** `compile` parses the SQL with sqlparser's `SnowflakeDialect`.
   - `ddl.rs` and `show.rs` turn the AST into `Compiled::CreateTable`, `Compiled::ShowTables` and so on.
   - Names are canonicalised in `names.rs`. Each part is upper-cased unless it was quoted.
   - `database..name` means `database.PUBLIC.name` (recorded 2026-12-26). Some statements are read by sqlparser and some from tokens, so `double_dot.rs` writes `PUBLIC` into the text before either reads it, and leaves the paths of stages and files alone.
   - Type names map to `SfType` in `types.rs`. For example, `INT` becomes `NUMBER(38,0)` and `STRING` becomes `VARCHAR(16777216)`. An unknown type raises error 002040.
   - This crate is pure. It resolves nothing against the session or the store.
2. **Resolve and execute (`snowmock-service`, `catalog_exec.rs`).** `CatalogExec` resolves partial names against the session context, calls the store and applies the context side effects. It builds the status messages and errors.
3. **Store (`snowmock-catalog`).** Everything goes through the `MetadataStore` trait.
   - `MemoryStore` is the default.
   - `SqliteStore` is used when `--data-dir` is set. It writes `metadata.sqlite3` with foreign keys and `ON DELETE CASCADE`, so dropping a database drops its schemas and tables. A file `metadata.sqlite3.open-<number>` beside it is the lock of a server that has rows in the log of streams ([micro-partitions](micro-partitions.md#the-log-of-added-rows)).
   - A column type that this version doesn't know, which a later version wrote, is kept as its own text (`SfType::Unknown`), so a row is written back as it was. `MetadataStore::table` and `typed::view_columns` refuse such a table or view with `SNOWMOCK-0001`; `tables`, `listed_table` and `listed_view_columns` have it, for lists. So `SHOW`, `INFORMATION_SCHEMA`, `SHOW GRANTS` and a rename of another table go on, and `SHOW COLUMNS` shows the type by its name: `{"type":"HOLOGRAM","nullable":true}`. Reading, writing, describing, altering and cloning such a table are refused, and so are a clone and `GET_DDL` of its schema; `GRANT`, `DROP` and `UNDROP` work. Of a view the columns are only shown, as its query runs from its text: `DESCRIBE VIEW` and `CREATE TABLE … LIKE` are refused, and the rest works as far as the query does. v0.23.0 and earlier fail in all of these with `000013`, also for other tables. What reads or copies a table of a list calls `Table::check_types` first.
   - Column definitions are stored as JSON, with each type in its `DESCRIBE` text form.
   - Both stores pass the same conformance suite in `lib.rs`.
   - A session's temporary tables are in a `MemoryStore` of its own (`temporary/tables.rs` in `snowmock-service`), with their partitions, load history, keys and grants. `Recording`, the store that a session's statements use, asks that one first by the table's name, so that every statement sees a temporary table before the one it hides. The engine takes the values of an `AUTOINCREMENT` column from the catalog on threads of its own; for a temporary table it also gets the number of the session.
   - **Comments** (`comment.rs` in `snowmock-sql`). `COMMENT ON TABLE` and `COMMENT ON COLUMN`, and `ALTER TABLE … ALTER | MODIFY` with a list of `COMMENT` or `UNSET COMMENT`, are changes of an `ALTER TABLE`; `COMMENT ON` any other type is the `ALTER … SET COMMENT` of that type. The text is `'…'` or `$$…$$`, as dbt writes it. A comment can be empty, which isn't the same as none in `INFORMATION_SCHEMA`.
4. **SHOW / DESCRIBE rows (`snowmock-catalog::show`).**
   - The column lists in `show.rs` are checked against `registry/schemas/*.yaml` by golden tests. Those files hold names, types and nullability in the order recorded from a real account (#36).
   - Snowflake reports `object_visibility`, `data_quality_monitoring_settings`, `resharing_settings` and `privacy domain` as `OBJECT`, and `search_optimization_progress`/`search_optimization_bytes` as `NUMBER(38,0)`; snowmock uses the same types.
   - `created_on` is `TIMESTAMP_LTZ(3)`. On the wire it goes out as epoch seconds with milliseconds, and drivers turn it into a date value.
   - `SHOW OBJECTS` is the rows of `SHOW TABLES` and `SHOW VIEWS` in one list, in which a transient table is a `TABLE`. `SHOW TERSE` for objects, tables, views, schemas and databases has five columns (`show_exec.rs` in `snowmock-service`). dbt reads both.
   - `SHOW COLUMNS` has a row for each column, its type as JSON. `null?` is `NOT_NULL` or `true`, and the sequence of an identity column or of a default is in `autoincrement`, not in `default`. JDBC's `getColumns` reads it.
   - `LIMIT <n> FROM '<name>'` of `SHOW TABLES`, `VIEWS`, `OBJECTS` and the others gives the names after that one, by their characters, so that a tool can read pages; for `SHOW STREAMS` that one comes too (recorded 2027-01-01). `SHOW COLUMNS` accepts `LIMIT` and ignores it, as Snowflake does.
   - **Actions of `ALTER TABLE`** (`alter_actions.rs` in `snowmock-sql`, recorded 2026-12-26). A statement has one. `ADD [COLUMN] a INT, b INT` and `ADD (a INT, b INT)` add a list of columns, `DROP [COLUMN] a, b` drops one; `IF [NOT] EXISTS` is that of the column behind it, a column that is named twice is dropped once, and the statement changes all of them or nothing. A second action behind a comma is `001003`, and so is `RENAME AS`. A column that exists is `001430`, a missing one `001431`, and dropping them all `001432`.
   - **`RENAME COLUMN`** (`generic.rs` in `snowmock-sql`, recorded 2026-12-26). Only the name changes: the column keeps its id, so the rows written before are read under the new name, and type, default, identity and comment stay. Keys follow, also the foreign keys of other tables that refer to the column. The column may be written behind the table's name (`t.a`); of a new name with dots the last part counts. Errors: a missing column `002001`; a name that a column has, also the column's own, `002002`; a column of the clustering key `003320`; a view `001757`; a reserved word unquoted, `RENAME` without `COLUMN` or a second action `001003`. `IF EXISTS` behind `COLUMN` skips a missing column, but not a new name that is taken. Unlike `ADD` and `DROP`, it leaves an open transaction open ([transactions](transactions.md)). A view that names the old column fails with `000904` when it is read. A column with rows in files from before columns had ids, which are read by name, can't be renamed (`SNOWMOCK-0001`).
   - **Keys** (`constraint.rs` in `snowmock-catalog`, `constraints.rs` in `snowmock-service`). `PRIMARY KEY`, `UNIQUE` and `FOREIGN KEY`, inline, out of line or with `ALTER TABLE … ADD`/`RENAME`/`DROP CONSTRAINT`, are kept with the table and never enforced. One without a name is called `SYS_CONSTRAINT_<uuid>`. `SHOW PRIMARY`, `UNIQUE`, `IMPORTED` and `EXPORTED KEYS` list them, a row for each column; JDBC and BI tools read these to find joins. A foreign key needs a primary or unique key over the same columns, follows that key and its table when they are renamed, and goes when they do. What may be written behind a key (`key_options.rs` in `snowmock-sql`, recorded 2026-12-26) means one of three things. `RELY` and `COMMENT` are kept with it and shown; the comment of a key within a column is the column's. `NOT ENFORCED`, `ENFORCED`, `NOT DEFERRABLE`, `INITIALLY DEFERRED`, `DISABLE [NOVALIDATE]`, `MATCH FULL` and `NO ACTION` change nothing. With anything else that Snowflake can parse, such as `ENABLE`, `DEFERRABLE` or `ON DELETE CASCADE`, the statement succeeds and, as on Snowflake, there is no such key; the column of such a `PRIMARY KEY` is `NOT NULL` all the same. `ALTER TABLE … ALTER {CONSTRAINT <name> | PRIMARY KEY | UNIQUE (…) | FOREIGN KEY (…)} [NO]RELY` changes that one thing. Keys over the same columns in the same order (recorded 2026-12-26): within one `CREATE TABLE` or one added column, a unique key over the primary key's columns is dropped, also when the primary key is never kept; a second unique key is `001455`; `ADD UNIQUE` over the primary key's columns is `001459`; `ADD PRIMARY KEY` over a unique key's takes its place, and the foreign keys that referred to it refer to the primary key. Foreign keys can be declared twice.
   - `LIKE` is case-insensitive and `STARTS WITH` is case-sensitive, as in Snowflake.
5. **Wire (`snowmock-server`).** Every answer carries a `statementTypeId`, except the one that has a driver upload or download files. `snowmock-service` derives a `StatementKind` from the compiled statement (so a describe-only request reports the same value as running the statement), and `wire.rs` maps it to the id. Drivers use the id to decide whether a statement returns rows: the Python connector 5.x reads the family (`id & 0xF000`) and treats the SHOW and DESCRIBE classes (`0x4400`, `0x4500`) as row-returning.

   | Statement | `statementTypeId` | Source |
   |---|---|---|
   | `SELECT` | `0x1000` | recorded |
   | `INSERT` | `0x3100` | recorded |
   | `UPDATE` | `0x3200` | recorded |
   | `DELETE` | `0x3300` | recorded |
   | `TRUNCATE TABLE` | `0x6210` | recorded |
   | `USE` (any target) | `0x4300` | recorded for DATABASE, SCHEMA, ROLE and WAREHOUSE |
   | `SHOW` (any) | `0x4400` | recorded for eight object types |
   | `DESCRIBE` (any) | `0x4500` | recorded for TABLE, WAREHOUSE, DATABASE, SCHEMA and VIEW |
   | `COMMIT` | `0x5100` | recorded |
   | `ROLLBACK` | `0x5200` | recorded |
   | `CREATE TABLE` | `0x6101` | recorded |
   | `CREATE ROLE` | `0x6105` | recorded |
   | `CREATE VIEW` (secure or not) | `0x6114` | recorded for a plain view |
   | `CREATE` of other types (database, schema, warehouse, ...) | `0x6100` | recorded for DATABASE, SCHEMA and WAREHOUSE |
   | `ALTER TABLE ... ADD COLUMN` | `0x6202` | recorded |
   | `ALTER TABLE ... DROP COLUMN` | `0x6203` | recorded |
   | Other `ALTER` (table rename, mixed table changes, other types) | `0x6200` | recorded for `ALTER WAREHOUSE`/`ALTER DATABASE ... SET` |
   | `DROP` (any type but a role) | `0x6300` | recorded for TABLE, DATABASE, SCHEMA and VIEW |
   | `DROP ROLE` | `0x6305` | recorded |
   | `ALTER ROLE ... RENAME TO` | `0x640B` | recorded |
   | `UNDROP` (any type) | `0x6800` | recorded for TABLE and SCHEMA |
   | A block of Snowflake Scripting | `0x9000` | recorded for one in `EXECUTE IMMEDIATE` |
   | `REMOVE` | `0` | recorded |

   Recordings: Python connector 5.4.0 against Snowflake, tables in #36 and #116. Where every recorded variant of a statement shares one id (USE, SHOW, DESCRIBE, UNDROP, and DROP apart from a role), the other variants get it too; what Snowflake reports for `DROP DATABASE ROLE` or for renaming one is not recorded. CREATE and ALTER ids vary with the object type or the action, so variants snowmock does not tell apart get the value recorded for most types (`0x6100`, `0x6200`); some unrecorded ones (a materialized view, a database role) may differ on Snowflake. `UPDATE` (`0x3200`), `DELETE` (`0x3300`) and `TRUNCATE TABLE` (`0x6210`) report their recorded ids ([micro-partitions](micro-partitions.md#update-delete-and-truncate)). `GRANT` and `REVOKE` report the ids recorded for `GRANT ROLE` and `REVOKE ROLE` (`0x6600`, `0x6700`; [grants](grants.md)). `BEGIN` (`0x5400`), `ALTER TABLE ... RENAME COLUMN` reports its recorded id (`0x6402`). `MERGE` (`0x3400`) and `SET`/`UNSET` of a variable (`0x6901`/`0x6902`) were recorded too, and their constants are in `snowmock-protocol`.

## `DATA_RETENTION_TIME_IN_DAYS`

A database, a schema and a table can each have a value, set by `CREATE` or by `ALTER … SET | UNSET`. One without has that of what it is in, and 1 where nothing says so; a transient or temporary object inherits 1 at most. The value is looked up when it is shown (`snowmock_catalog::retention`), so a table follows its schema (#1011).

Recorded 2026-12-27, for schemas and tables (`SHOW`, `ALTER`, the errors, `UNDROP`, `GET_DDL`):

- `SHOW SCHEMAS` and `SHOW TABLES` show the value that applies; `INFORMATION_SCHEMA.TABLES` shows 0 for a temporary table, whatever it has.
- More than 90 is `001048`. A value that is no whole number of days, or more than 1 for a transient object, is `001008`.
- A table that inherits 0 as it is dropped can't be restored. A schema with 0 can.
- `GET_DDL` of a schema leaves the value out.

Not recorded: all that a database gives (creating or altering one is an account-level statement), a clone of a schema or database (snowmock keeps the source's own value), and a table's own value in `GET_DDL`.

## `CREATE TABLE … CLONE`

`CREATE [OR REPLACE] [TRANSIENT | TEMPORARY] TABLE [IF NOT EXISTS] c CLONE s [AT | BEFORE (…)] [COPY GRANTS]`, with a `COMMENT` or `DATA_RETENTION_TIME_IN_DAYS` of its own (`create_table_clone` in `catalog_exec.rs`). What a clone with `AT` or `BEFORE` has is in [time travel](time-travel.md).

The clone is a new table in the catalog whose partition list names the **source's files**. Nothing is copied. This is what Snowflake calls a zero-copy clone ([CREATE … CLONE](https://docs.snowflake.com/en/sql-reference/sql/create-clone)), and it is safe here for two reasons: a file is never changed, and nothing removes a partition file. A statement that changes one of the two tables writes new files into that table's list only. Whoever adds garbage collection has to count the tables that list a file. The columns keep their ids, by which the files are read ([micro-partitions](micro-partitions.md)).

The catalog lock of the sequences and the lock of the table writes are held from the first read of the source until the clone is stored, so that the definition and the rows are of one moment.

Recorded 2026-12-26:

- **Kept:** columns with their defaults and comments, the comment of the table (the statement's `COMMENT` wins), the clustering key, the retention time, and the keys with their names, also `SYS_CONSTRAINT_…` names, and `RELY`. A transient or temporary clone keeps at most one day of retention.
- **Not kept:** the comments of keys, the load history (`COPY` loads the same staged files into the clone again) and the grants.
- A foreign key refers to what the source's refers to, also when that is the source itself.
- An identity column goes on where the source's stands, and the two count on their own. A default that reads a sequence reads the same sequence.
- Automatic clustering of a clone with a key is suspended.
- **`COPY GRANTS`** needs no `OR REPLACE`. Over an existing table the clone has that table's grants only; a new one has the source's.
- **Errors:** `002002` for a name that is taken, looked at before the source; `002003` for a missing source, also with `IF NOT EXISTS`; `002118` (`0A000`) for a view as the source; `002120` for a permanent clone of a transient table and `002119` of a temporary one, both only when the clone would be made. `CREATE OR REPLACE TABLE t CLONE t` is `002002`.

Refused with `SNOWMOCK-0001`: `CLUSTER BY` (Snowflake answers `Invalid clustering key` for a column the source has), columns, `LIKE`, a query, and the table options that are refused with `LIKE`.

Not verified against Snowflake: the statement type id of a clone (snowmock reports that of `CREATE TABLE`), and a clone of a temporary table (each recorded statement ran in a session of its own).

## `CREATE SCHEMA … CLONE` and `CREATE DATABASE … CLONE`

`CREATE [OR REPLACE] [TRANSIENT] { SCHEMA | DATABASE } [IF NOT EXISTS] name CLONE source`, with a `COMMENT` of its own. `clone.rs` in `snowmock-sql` reads it from tokens, because the parser would drop an `AT`, and refuses every other clause, except that a schema takes `AT` or `BEFORE` and `IGNORE TABLES WITH INSUFFICIENT DATA RETENTION` ([Time Travel](time-travel.md)). A property of a schema clone written twice in the same spelling is `001424` (recorded 2026-12-30, #1378; up to v0.21.0 the last `COMMENT` counted); a database clone keeps the last one, as that was not recorded. `clone_exec.rs` in `snowmock-service` reads the whole source before it creates anything, so a schema can be cloned over itself. Everything that the clone has is created in one transaction of the metadata store: with a data directory, after a failure or a killed server none of it is there, and with `OR REPLACE` the old schema or database stays ([micro-partitions](micro-partitions.md#a-server-that-stops-while-a-statement-runs)). Calls of the store from other sessions wait until it is written.

Recorded 2026-12-26 for a schema:

- **Cloned:** tables (as for [a table](#create-table--clone); Snowflake gives them one time of creation, snowmock a microsecond apart, because it finds a table again by that time), views, sequences, file formats, functions and external stages. An internal stage is left out. A clone's table stages are empty.
- **Temporary tables, stages and file formats are left out** (recorded 2026-12-27), as temporary views are; the permanent object that a temporary one hides is cloned. Up to v0.16.0 snowmock refused a schema with a temporary object.
- **References into the schema point into the clone:** a default that reads a sequence, and a foreign key. Those to another schema stay. A view keeps its text, so a full name in it still reads the source, and a bare name reads the clone.
- A sequence goes on where the source's stands.
- **Tasks, streams and tags** are cloned (recorded 2026-12-27). A cloned task is suspended, and its predecessors are the clone's. So is the root of a finalizer in the same schema, also one named with its schema or database (`FINALIZE` is rewritten in the clone, recorded 2026-12-30, #1325); any other name stays as written. A stream on a table or view inside the schema is on the clone's, one on an outside object stays on it; the clone has none of the unread records, and snowmock's streams hold none. A stream on a temporary table or view of the schema, or on a stage or external table, is `SNOWMOCK-0001`: what Snowflake does with it is not recorded. Up to v0.16.0 a schema with one of these was refused.
- A pipe that reads an internal stage is left out on Snowflake (recorded 2026-12-27). snowmock still refuses a schema with a pipe: what it does with one on an external stage is not recorded.
- The objects keep the grants on them; the schema does not get those on the source schema.
- A transient clone, also one in a transient database, makes every table transient. A permanent clone of a transient schema is `002120`.
- `002002` for a name that is taken, `002003` for a missing source, also with `IF NOT EXISTS`, `003001` for `INFORMATION_SCHEMA`. `CREATE OR REPLACE SCHEMA s CLONE s` succeeds. The clone becomes the current schema.

A database clone does the same for every schema, with references between them; the schemas keep their grants, the database does not. **This is not verified against Snowflake**: no database was made on the account. It follows the schema recordings and [Cloning considerations](https://docs.snowflake.com/en/user-guide/object-clone).

`SNOWMOCK-0001`: `AT`, `BEFORE` and `IGNORE TABLES …` for a database, `INCLUDING INTERNAL STAGES`, `IGNORE HYBRID TABLES`, and a source with a temporary function or procedure, with an object of another type (a pipe, dynamic table, alert and so on), or with an object of the database itself, such as a database role. Snowflake clones many of these, each with rules of its own.

Not verified against Snowflake either: who owns the cloned objects (snowmock: the role that clones, as for a table), procedures, future grants of the source schema (not copied), and whether future grants of the database reach the cloned objects (here they do, besides the copied ones).

## `CREATE FILE FORMAT … CLONE` and `CREATE SEQUENCE … CLONE`

`generic.rs` in `snowmock-sql` reads the statement, and `clone_object` in `clone_exec.rs` copies the source's catalog object. As recorded (2026-12-26):

- A **file format** clone has the source's type, options and comment. Options and a comment written after the source win.
- A **sequence** clone has the increment and comment, and goes on from the source's next value. The two then count apart. It takes no clause after the source (`001003`). Snowflake hands out values in blocks, so there the next value is further on.
- `002002` for a name that is taken, `002003` for a missing source, also with `IF NOT EXISTS`. `OR REPLACE` can name the object itself.
- A view, function or procedure can't be cloned (`001003`).
- An internal or temporary stage is `000002` (`Unsupported feature 'Cloning internal and temporary stages'.`).

`SNOWMOCK-0001`: an external stage, a changed `TYPE` of a file format, and every other type, also where Snowflake clones it (streams, tasks and so on). A `CLONE` behind other clauses is refused too. Versions up to v0.14.13 kept such a statement's `CLONE` as text and made an object without the source's content.

## `UNDROP TABLE`

A table that is dropped, or replaced by any `CREATE OR REPLACE`, is kept by the store with its partitions, load history and grants. `UNDROP TABLE` puts back the one of the name that was dropped last, within [its period](#the-period-of-undrop) (`undrop_table` in `catalog_exec.rs`). The partition files never left the store.

Recorded 2026-12-26:

- It comes back as it was: rows, columns, comment, clustering, time of creation, load history, grants and the position of an identity column. It answers `Table T successfully restored.`
- **Foreign keys do not come back:** neither its own nor those of other tables that referred to it. Primary and unique keys do. To that end they are made anew, so `SHOW PRIMARY KEYS` gives them the time of the `UNDROP` (not recorded).
- A transaction of another session that changed the table before the `DROP` can still roll back: the kept table changes. So does an identity column that an `INSERT` takes values from while the table is dropped.
- The one dropped last comes first. After it is renamed away, another `UNDROP` brings back the one before.
- `002002` when a table or a view has the name. `090025` (`02000`), `Table T did not exist or was purged.`, when none is kept, also when its retention time was 0 as it was dropped, and when that time has passed ([below](#the-period-of-undrop)). A transient table can be restored. A missing schema is `002003`, and `IF EXISTS` is `001003`.

A temporary table is kept in its session. Of a temporary and a permanent one of the name, the one dropped last comes back.

`SHOW TABLES HISTORY` lists the kept versions with `dropped_on` behind `retention_time`, those of one name in the order in which they were dropped and the live table last (`show_tables_history`, recorded 2027-01-01). With `TERSE` the tables are the same and the column is missing. A version goes from the list with `UNDROP`, and with its schema or database while that is dropped (not recorded).

Differences: a table that was dropped with a retention time of 0 isn't kept, so the list doesn't have it, where Snowflake still shows it for a while. Dropped temporary tables aren't listed; what Snowflake does isn't recorded. `SHOW SCHEMAS HISTORY` and `SHOW DATABASES HISTORY` are `SNOWMOCK-0001`.

Not modelled: what is kept is never deleted, also when its days are over; a table's staged files (`@%t`) across `DROP` and `UNDROP` are not recorded on Snowflake.

## `UNDROP SCHEMA` and `UNDROP DATABASE`

A schema or database that is dropped, or replaced, is kept with everything it has: tables and their rows, views and other catalog objects, the versions that `UNDROP` could restore before, and the grants. The memory store sets the entry aside; the SQLite store renames it to a name that starts with a control character, can't be guessed and is left out of every list, so that no row has to move.

Recorded 2026-12-26 for a schema:

- Everything comes back, also internal stages, the grants on the schema and in it, and **foreign keys**, within the schema and across its boundary (unlike `UNDROP TABLE`).
- A foreign key into the schema also stays when its table is changed while the schema is dropped.
- A table that was dropped before the schema can still be restored afterwards, and one that has a retention time of 0 comes back with its schema.
- `002002` when the name is taken; `090025`, `Schema S did not exist or was purged.`, when none is kept; `002003` for a table of a dropped schema.
- The schema does not become the current one.

`UNDROP DATABASE` does the same. **It is not verified against Snowflake:** no database was made on the account.

### The period of `UNDROP`

What was dropped longer ago than its `DATA_RETENTION_TIME_IN_DAYS` is `090025` (`retention::is_over`). The days are those that apply now, and one at least, because a table whose schema goes to 0 days after the `DROP` can be restored (recorded 2027-01-01). That a longer or shorter value after the `DROP` counts otherwise isn't verified. Of several versions of one name, the last one dropped whose days aren't over comes back. Nothing is deleted, so a longer value of the schema or database makes a permanent table without a value of its own restorable again. A view, a stage or another object has no period.

When a schema or database was dropped is in `dropped_container_times`, a table of its own, which v0.26.0 and earlier don't read. One that such a release dropped has the time of the next start.

A schema or database with a retention time of 0 can still be restored, as recorded for a schema. Temporary tables of the session go with their schema when the session next looks for them, and are not brought back for certain; what Snowflake does with them is not recorded.

## `ALTER TABLE … ALTER COLUMN`

A list of changes of columns (`ALTER` or `MODIFY`, in brackets or not) is made as a whole or not at all, as recorded 2026-12-26 (#871):

- `SET NOT NULL` (also `NOT NULL`) is `001471` over a column with a NULL, `DROP NOT NULL` takes it away, also from a primary key. A change that has nothing to do says so in the status, that of the last such one if there are several, also when others changed something (recorded 2026-12-28). One column can have several changes in one statement: `SET NOT NULL`, a type and `DROP DEFAULT` with each other and with comments, and several comments, of which the last stays (recorded 2026-12-28, #1195). snowmock takes any changes of different properties (nullability, default, type, comment).
- A type changes in the length of a text (`040050` when it would shrink) and the precision of a number (`040051` when a value doesn't fit, `040052` for another scale). Another type, another scale of a time or timestamp and another length of a binary are `002108` (the last two recorded 2026-12-30). Rows from before an added column count with its default.
- `DROP DEFAULT` takes the default, or the identity, away. A column that `ADD COLUMN` added to a table with rows keeps both: `001484`, also without a default and after the rows are deleted.
- `SET DEFAULT` of a sequence's next value, over a default that reads a sequence, takes its place. Every other `SET DEFAULT` is `000002`, also of a sequence that isn't there (recorded 2026-12-30).

## Differences

- `CREATE OR ALTER TABLE` over a table that exists (`create_or_alter.rs` in `snowmock-service`, #1427) alters less than Snowflake: columns added at the end, columns dropped and the table's comment (removed when the statement writes none). Refused as `SNOWMOCK-0001`: another type, nullability, default, comment or identity of a column, a change of a key or another constraint, its name and comment included (also a key that `ALTER TABLE` added, which leaves its column nullable, so no definition matches it), and of the clustering key, retention time or schema evolution. Snowflake's refusals that it repeats: a column added before the end (`000002`), another order (`002008`), another kind of table (`001521`). A refused statement and one that changes nothing leave an open transaction open, as on Snowflake (recorded 2026-12-30). A permanent table that a temporary one of its name hides isn't altered: the statement is `002002`, where Snowflake alters it. With `IF NOT EXISTS`, `AS`, `LIKE` or `CLONE` the words `OR ALTER` are passed over, as before. Up to v0.23.0 the statement was `002002`.
- A written column list, of a table, a view or `ADD COLUMN`, can't name a column `$` with digits alone: `002044`, before anything is looked up (recorded 2026-12-30, #1335; `column_names.rs` in `snowmock-sql`; up to v0.22.0 it was taken). `RENAME COLUMN`, a query's own names and `LIKE` take one. So `GET_DDL` of such a table is text that is refused when run again. Dynamic and hybrid tables are kept as written, so their lists are not looked at, where Snowflake refuses those too.
- A column list of `CREATE TABLE` can't have one name twice: `002025` (#1409, recorded 2026-12-30; up to v0.22.0 it was taken), after the schema is found and, for a plain `CREATE`, after the table that stands (`002002`); `IF NOT EXISTS` over one fails too. A table already stored so loads as before, as does its `LIKE` or clone, and its `GET_DDL` text is refused when run again. It leaves an open transaction open. A materialized view, a dynamic table and a hybrid table fail so too (#1428, recorded 2026-12-30; up to v0.23.0 they were taken), after the schema is found and after what stands: only `IF NOT EXISTS` over a view or dynamic table of the name succeeds. Without a written list the names of the query count, but only those it writes, as aliases or columns: a `*` isn't expanded, so `SELECT *, x` over a table with a column `x` is still taken, where Snowflake refuses it. External, Iceberg and event tables still take such a list and were not checked. A `CREATE HYBRID TABLE … AS SELECT` isn't checked for its query's names.
- A `COMMENT` written before `CLONE` is taken. For a schema, Snowflake answers with a syntax error (`001003`, recorded 2026-12-30); a database clone was not recorded.
- A property of `CREATE SCHEMA` written in two spellings (`Comment = 'a' COMMENT = 'b'`) takes the first value, and with `CLONE` the last. Snowflake takes one by the spellings, whatever their order: `COMMENT` before `comment` before `Comment` (recorded 2026-12-30). snowmock does not imitate that (#1342).
- `DESCRIBE TABLE | VIEW … TYPE = COLUMNS` lists the columns, as without the clause, and another word is `001008`. The clause can be written more than once: the last one counts, and the first word that is none of the two is the error (recorded 2026-12-30; up to v0.21.0 two in a row were a syntax error, and a clause right behind a `;` was taken, which is a syntax error now). `TYPE = STAGE` lists the 32 properties of a table's stage with their defaults, and for a view its location alone (recorded 2026-12-28, #1194). A table's stage has no options here: `STAGE_FILE_FORMAT = (TYPE = CSV)`, the format it has, runs and changes nothing, and other options of the stage are `SNOWMOCK-0001`.
- A `ROLLBACK`, or a write that began before `SET NOT NULL` or a lower precision, is not kept apart from the `ALTER` ([transactions](transactions.md#differences)). A NULL that comes back is found by queries, though the column says `NOT NULL`; a number too wide for the new precision fails the queries that read it.
- `ALTER COLUMN … SET DEFAULT <value>` with another change behind the value, as `NOT NULL` or `COMMENT`, is `000002`, where Snowflake has a syntax error (`001003`, recorded 2026-12-30).
- `ALTER COLUMN`: two changes of the nullability, the default or the type of one column in a statement are `SNOWMOCK-0001`, and so is a lower precision of a column that was added to rows with a default other than a plain number.
- A statement with `database..name` is read with `PUBLIC` written into it. So the text of a view made that way has `PUBLIC`, an unaliased column that is computed from such a name shows it, and the position in an error on the same line is 6 further for each. A name in the argument of `IDENTIFIER(…)` is not read that way.
- There is no RBAC yet. Owners are the current role, and `USE ROLE` and `USE WAREHOUSE` accept any name. Grants are stored and shown, and nothing checks them ([grants](grants.md)).
- `CREATE TABLE ... AS SELECT` and `CREATE TABLE ... LIKE` work, with the differences listed in [views and CTAS](views-and-ctas.md#differences).
- Temporary tables (`temporary/tables.rs` in `snowmock-service`): the data files of one that is gone stay in the data directory, as those of any dropped table. What another session renames or drops keeps its name in them: a role in the grants on them and as their owner, a sequence in a default (`002073` on the next `INSERT`), and a permanent table in a foreign key. A foreign key of a permanent table to a temporary one is removed when another session alters that table. A temporary table that a version before this one stored in the data directory stays there for all sessions until it is dropped.
- `DESCRIBE DATABASE` lists the schemas of a database, `INFORMATION_SCHEMA` included, and `DESCRIBE SCHEMA` the tables and views of a schema, each with `created_on`, `name` and `kind` and ordered by name. Stages, file formats and sequences are not listed, and a transient table is a `TABLE` (recorded 2026-12-26).
- A clone made by v0.21.0 or earlier keeps a lost finalizer root: of a schema, where the root was named with its schema or database; of a database, where it was named with its database. `SHOW AS RESOURCE TASKS` gives no `finalize` for it, until the task is created again.
- A sequence clone goes on from the source's next value, which is the next number here. Snowflake hands out blocks, so there the clone starts further on, at the `next_value` that `SHOW SEQUENCES` lists. `SHOW SEQUENCES` here lists the end of the block for both, as for any sequence.
- `AUTOINCREMENT` / `IDENTITY` columns are described in [sequences](sequences.md). `DESCRIBE TABLE` shows `IDENTITY START n INCREMENT n ORDER|NOORDER` as their default, as Snowflake does.
- `SHOW ... HISTORY` of anything but tables, `CLONE` of anything but a [table](#create-table--clone), a [schema or a database](#create-schema--clone-and-create-database--clone), a [file format or a sequence](#create-file-format--clone-and-create-sequence--clone), check constraints, and most `ALTER TABLE` actions other than add column, drop column, rename column, rename, set or unset a comment, and add, rename, drop and alter constraint are not supported (`SNOWMOCK-0001`).
- `COMMENT ON DATABASE | SCHEMA` replaces the comment and commits an open transaction. `IF EXISTS` is about the named object, so a schema in a database that doesn't exist is `002003` with it too; `INFORMATION_SCHEMA` is `003001`, and a name with too many parts `002043` (all recorded 2026-12-26). A comment on a database that exists wasn't recorded.
- `ALTER VIEW … ALTER | MODIFY … COMMENT` changes the comments that `DESCRIBE`, `SHOW COLUMNS` and `INFORMATION_SCHEMA.COLUMNS` show, on a view or a table, with `000904` for an unknown column, and `ALTER TABLE <view> RENAME TO` renames the view, both as recorded 2026-12-26 (#565). The view's definition keeps the comments it was written with. For a view whose query snowmock can't plan the statement is `SNOWMOCK-0001`.
- **Syntax errors of a list in `ALTER TABLE`.** Snowflake can report two places; snowmock reports the first. For a second `ADD`, `ADD (…)` behind `COLUMN` and `DROP (…)` the code is `001003`, but the message is the parser's and has no place.
- `ALTER TABLE` of a view: the other changes have the recorded errors (`002203`, `001434`, `001450`).
- `COMMENT ON ROLE ACCOUNTADMIN` and `COMMENT ON USER` of the session's user are `002003`, because neither is a stored object here; Snowflake's answer isn't recorded.
- `ALTER TABLE … RENAME COLUMN`: a `SELECT *` view over the table then fails with `002334`, as on Snowflake ([views](views-and-ctas.md#differences)). A new name that is reserved is refused only for the words that were tried on Snowflake.
- An unqualified target of `ALTER TABLE ... RENAME TO` stays in the table's own schema.
- `ADD COLUMN` follows the recorded rules (#153). See [micro-partitions](micro-partitions.md) for how existing rows read the new column.
  - Its DEFAULT must be a literal, possibly in parentheses or with a minus sign (`002263` otherwise).
  - The literal's type must fit the column (`002023`): numbers fit `NUMBER` and `FLOAT`, strings fit `VARCHAR` of any length and `VARIANT`, booleans fit `BOOLEAN`, and NULL fits everything. A BINARY column takes no default (`002260`).
  - A `NOT NULL` column without a non-NULL default can't be added to a table with rows (`002200`).
  - A default is stored as Snowflake writes it for the recorded forms (`TRUE`, `CURRENT_TIMESTAMP()`, `CAST(… AS DATE)`, brackets around inner operations; `default_text.txt`), so `DESCRIBE`, `SHOW COLUMNS` and `INFORMATION_SCHEMA` show it like `GET_DDL`. `1.50` stays where Snowflake shows `1.5`, `DEFAULT NULL` shows `null` where Snowflake shows none, and functions that Snowflake writes as others (`SYSDATE()`, `TO_NUMBER`) stay (#798).
  - The `002263` message shows the expression as written. Snowflake shows its own rendering (`UPPER('x')`, `UNARY PLUS(3)`, `CAST('2024-01-01' AS DATE)`), and reports `- -1` as `001005`.
- Tables changed before column ids existed, that already had a column dropped and added again, can still read the dropped column's old data ([ADR 0009](../adr/0009-column-ids-in-partitions.md)).
- Dropping the session's current database leaves the session context unchanged. Later statements fail with "does not exist".
- `SHOW TABLES` sums `rows` and `bytes` over the partitions of the table's current version. `bytes` is the size of snowmock's Parquet files, so it differs from the figure Snowflake reports for the same data. Search-optimization columns show defaults.
- Columns for features snowmock doesn't model show fixed values:
  - `SHOW DATABASES`: `resharing_settings` is NULL, like `object_visibility` and `data_quality_monitoring_settings`.
  - `SHOW SCHEMAS`: `classification_profile_database`, `classification_profile_schema` and `classification_profile` are NULL (no classification profiles); `is_nested` is the text `false` (recorded; snowmock has no nested schemas).
  - `SHOW TABLES`: `is_dynamic` and `is_cluster_by_auto` are `N`; `row_timestamp` is `OFF` (the Terraform provider reads `ON` as enabled).
  - `DESCRIBE TABLE`: `write default` is NULL, as in the recording for plain columns.
  - `SHOW TERSE` of any other type returns the full columns.
- **`SHOW COLUMNS` doesn't know a view's columns.** `SHOW COLUMNS IN VIEW v` is `SNOWMOCK-0001`, and a schema's or a database's list leaves out the columns of its views without saying so. The views of `INFORMATION_SCHEMA` have theirs, listed only when the schema or the view is named; whether Snowflake lists them for a whole database is not recorded. The JSON of `BOOLEAN`, `DATE`, `TIME`, `VARIANT`, `OBJECT` and `ARRAY` is not recorded either.
- `ALTER TABLE … ALTER CONSTRAINT` takes `RELY` and `NORELY` only (`SNOWMOCK-0001` for others).
- Tables of a catalog from before constraints were kept show their primary key as `SYS_CONSTRAINT_1` and each `UNIQUE` column as a key of its own.
- A clustering key (`CLUSTER BY`, `DROP CLUSTERING KEY`, `SUSPEND | RESUME RECLUSTER`) and `DATA_RETENTION_TIME_IN_DAYS` (also `ALTER TABLE … SET | UNSET`) are kept with a table and shown by `SHOW TABLES` and `INFORMATION_SCHEMA.TABLES`; nothing is clustered. Recorded 2026-12-26:
  - the key is shown as `LINEAR` and the brackets as written, or from the word `LINEAR` on when that was written; `LIKE` copies it, resumed, and not the retention.
  - errors: an unknown column `000904`; an aggregate or `RANDOM()` `003215`; a `VARIANT`, `OBJECT` or `ARRAY` column `003300`; dropping a column of the key `003203`; `SUSPEND`/`RESUME` without a key `003205`; more than 1 day for a transient or temporary table `001008`, more than 90 days `001048`.
- `ALTER DATABASE | SCHEMA` reads only `DATA_RETENTION_TIME_IN_DAYS`, alone; with another property it is `SNOWMOCK-0001` or a syntax error.
- Not modelled: a key's other expressions aren't type-checked, and only some functions are refused; `SUSPEND RECLUSTER` is not recorded beyond `automatic_clustering`.
- **`CHANGE_TRACKING` and `ENABLE_SCHEMA_EVOLUTION`** of a plain `CREATE TABLE` are kept and shown by `SHOW TABLES`; they change nothing else. A stream turns change tracking on for its table, or for the tables under its view. A clone keeps change tracking, unless it writes `CHANGE_TRACKING = FALSE`, and not schema evolution, `LIKE` keeps neither (recorded 2026-12-27). Snowflake also turns tracking on for the table under a view made with `CHANGE_TRACKING`, which snowmock doesn't. Up to v0.16.0 both options were refused and `SHOW TABLES` had them off, also for a table with a stream; tables made before have them off.
- **`ALTER TABLE … SET` and the words of `CREATE TABLE`** (`table_words.rs`, #1716, recorded 2027-01-01). `SET` takes `COMMENT`, `CHANGE_TRACKING`, `ENABLE_SCHEMA_EVOLUTION`, `DATA_RETENTION_TIME_IN_DAYS` (`NULL` unsets it) and `ENABLE_DATA_COMPACTION`, which changes nothing here, with or without commas, and of one written twice the last counts. A property that a table doesn't have is `001420`, before any bad value (`001008`), and `FILE_FORMAT` is `000002`. A comment that is a word without quotes is stored in capitals, also for a table or a sequence being created. `COPY TAGS` without `LIKE` or `CLONE`, `ERROR_LOGGING = FALSE` and `ENABLE_DATA_COMPACTION` run and change nothing. A `CREATE TABLE` takes a comma behind a property and behind no other clause. Differences: `ERROR_LOGGING = TRUE`, options of the table's stage other than `(TYPE = CSV)`, `MAX_DATA_EXTENSION_TIME_IN_DAYS`, `DEFAULT_DDL_COLLATION`, `ROW_TIMESTAMP` and `DATA_METRIC_SCHEDULE` are `SNOWMOCK-0001`, because ignored they would give other answers; so is `CHANGE_TRACKING = FALSE` of a table with a stream, which Snowflake takes and then fails the stream.
- An option of `CREATE DATABASE`, `CREATE SCHEMA`, `CREATE TABLE` or `ALTER TABLE` that snowmock reads and doesn't keep is `SNOWMOCK-0001`, such as `WITH TAG`, a row access policy, `WITH MANAGED ACCESS` or `RESTRICT` in an `ALTER TABLE … DROP` (#986). Of the values that say what is so anyway, these are taken: `CASCADE` of an `ALTER TABLE`; other defaults written out are refused too. `unkept.rs` names every field of the parsed statement, so a new one can't go unnoticed. Up to v0.14.13 these options were dropped without a word. Generic objects, such as warehouses and `DYNAMIC` tables, still take any property ([generic objects](generic-objects.md)).
- Which of the fixed values above Snowflake leaves NULL and which it fills hasn't been recorded for every column, so they are snowmock's choice.
- `statementTypeId` values for variants that have not been recorded follow the rule above and are not checked against Snowflake: `CREATE` of types other than database, schema, warehouse, table, role and view; `ALTER` other than the recorded ones; and `SHOW`, `DESCRIBE`, `DROP`, `UNDROP` and `USE` of unrecorded types.
- The conformance cases in `clients/conformance/cases/core/ddl.txt` cover a part of these features, so they are L2 rather than L3.

## Recorded on Snowflake: temporary tables

Recorded 2026-12-26; the statements are in `scripts/record/cases/round2/53_temporary_tables.sql`. snowmock answers the same, unless it says otherwise here or in **Differences**.

- **Names.** A temporary table can be made beside a permanent one of its name, whichever is first and also with `IF NOT EXISTS`. Every statement then means the temporary one. With both there, `CREATE TABLE` is `002002`, `CREATE OR REPLACE TABLE` replaces the permanent one, and `DROP TABLE` takes the temporary one first.
- **Lists.** `SHOW TABLES` and `SHOW TERSE OBJECTS` have only the temporary one, of the kind `TEMPORARY`; `SHOW TERSE TABLES` says `TABLE`. `INFORMATION_SCHEMA.TABLES` and `COLUMNS` have both.
- **Renaming.** The name of a permanent table is taken (`002002`), while a permanent table can get the name of a temporary one. A temporary table can go to another schema, and it goes with its schema.
- **Views.** A temporary table hides a view of its name, and a view can be created beside it. `DROP VIEW` is then `002203`, and so is `DROP TABLE` of a view that is not hidden. `DESCRIBE VIEW` shows the temporary table. A view reads the table that its name means in the session that reads it.
- **Transactions.** `CREATE` and `DROP` of a temporary table commit an open transaction like any DDL; what is written to one is rolled back like anywhere else.
- **Files.** The table has its own stage (`@%t`) and its own load history: a file that was loaded into the hidden table is loaded again.
- **Keys.** A foreign key of a permanent table can refer to a temporary one.
- **`SCOPED`.** Snowpark writes `CREATE SCOPED TEMPORARY TABLE | VIEW | STAGE | FILE FORMAT` for its own temporary objects, and each is the temporary object. Snowflake also takes `LOCAL SCOPED TEMPORARY` and `SCOPED VOLATILE`, which are refused here; `SCOPED TRANSIENT`, `SCOPED` alone and `TEMPORARY SCOPED` are syntax errors there.
- **`CREATE TEMPORARY TABLE … AS SELECT`, `LIKE` and `CLONE`** work with a temporary table as the source and as the target. Only a permanent clone of a temporary table is refused: `002119` (`0A000`), `SQL compilation error: Temp table cannot be cloned to a permanent table; clone to a transient table instead.` A clone has the rows. `CREATE OR REPLACE TABLE tt AS SELECT` beside a temporary `tt` replaces the permanent one. `UNDROP TABLE` restores a temporary table with its rows. When a permanent table of the name was dropped after it, that one comes back.

## Try it

```sql
CREATE DATABASE shop;                      -- also creates SHOP.PUBLIC and makes it current
CREATE SCHEMA raw;                         -- SHOP.RAW becomes current
CREATE TABLE orders (id INT PRIMARY KEY, note STRING COMMENT 'free text');
DESCRIBE TABLE orders;
SHOW TABLES LIKE 'ord%';
ALTER TABLE orders ADD COLUMN amount NUMBER(10,2);
DROP TABLE IF EXISTS orders;
```
