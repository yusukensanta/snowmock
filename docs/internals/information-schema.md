# `INFORMATION_SCHEMA` views (fidelity L2)

## How Snowflake does it

Every database has a read-only schema named `INFORMATION_SCHEMA`, which Snowflake creates with the database. Its views describe the database's objects, and a few describe the account. It is the SQL face of the metadata that the `SHOW` commands list: rows that a query can filter, join, group and sort.

- **Names.** A view is named `<database>.INFORMATION_SCHEMA.<view>`, or `INFORMATION_SCHEMA.<view>` for the current database, or by its name alone after `USE SCHEMA <database>.INFORMATION_SCHEMA`.
- **Contents.** A view shows all schemas of its database, not only the current one. Names are stored as the catalog has them, so an unquoted identifier appears in upper case, and comparisons are ordinary case-sensitive SQL (`SHOW … LIKE` is not).
- **`TABLES`** has a row for each table *and* each view, also the views of `INFORMATION_SCHEMA` itself; the documentation suggests `WHERE table_schema != 'INFORMATION_SCHEMA'` to leave them out. Dropped tables are not shown.
- **Two types for each column.** A query's result reports text as `VARCHAR(134217728)`, numbers as `NUMBER(38,0)` and times as `TIMESTAMP_LTZ(3)`, while `COLUMNS` and `DESCRIBE VIEW` say the same columns are declared `VARCHAR(16777216)`, `NUMBER(9,0)` and `TIMESTAMP_LTZ(9)`. Flags are `VARCHAR(3)` and not nullable in a result, and the columns of the SQL standard that are always NULL are `VARCHAR(0)`.
- **The last change.** `LAST_ALTERED` of a table moves with every DDL *and* DML statement, also a `DELETE` that finds no row; `LAST_DDL` and `LAST_DDL_BY` only with DDL. dbt reads `LAST_ALTERED` for source freshness.
- **`VIEW_DEFINITION`** is the `CREATE VIEW` statement as it was sent, without the view's `COMMENT = '…'` clause, for a secure view too (to its owner). `text` of `SHOW VIEWS` keeps the clause, rewritten as `comment = '…'` with the comment the view has now, and drops it after `UNSET COMMENT`; a view created without the clause gets none. The comment is escaped as a Java string is (`\n`, `\t`, `\"`, `\\`, and `\uXXXX` for other control characters and all characters outside ASCII), with `'` doubled (recorded 2026-12-30; up to v0.22.0 only `\` and `'` were). A rename writes the new name, without database and schema, into both, in quotes where it needs them, also for a reserved word.
- **Privileges.** A view shows only the objects the current role may see.
- **Cost.** The metadata is in the cloud services layer, but the query runs on a warehouse. A query that is not selective enough fails with `Information schema query returned too much data`. Results are not guaranteed to be consistent with DDL that runs at the same time.
- **Columns.** Many columns come from the SQL standard and are documented as not applicable to Snowflake.
- **Read only.** A statement that writes to a view, or creates an object in the schema, fails with `003001` (`42501`), insufficient privileges.
- **`DATABASES`** is one of the views about the account: it lists every database, whichever database's `INFORMATION_SCHEMA` is asked.

References: [Snowflake Information Schema](https://docs.snowflake.com/en/sql-reference/info-schema), [TABLES](https://docs.snowflake.com/en/sql-reference/info-schema/tables), [COLUMNS](https://docs.snowflake.com/en/sql-reference/info-schema/columns), [SCHEMATA](https://docs.snowflake.com/en/sql-reference/info-schema/schemata), [VIEWS](https://docs.snowflake.com/en/sql-reference/info-schema/views), [DATABASES](https://docs.snowflake.com/en/sql-reference/info-schema/databases), [SEQUENCES](https://docs.snowflake.com/en/sql-reference/info-schema/sequences), [STAGES](https://docs.snowflake.com/en/sql-reference/info-schema/stages), [FILE_FORMATS](https://docs.snowflake.com/en/sql-reference/info-schema/file_formats), [FUNCTIONS](https://docs.snowflake.com/en/sql-reference/info-schema/functions).

## How snowmock does it

Fifteen views can be queried: `APPLICABLE_ROLES`, `ENABLED_ROLES`, `TABLES`, `COLUMNS`, `SCHEMATA`, `VIEWS`, `DATABASES`, `SEQUENCES`, `STAGES`, `FILE_FORMATS`, `FUNCTIONS`, `PROCEDURES`, `TABLE_CONSTRAINTS`, `REFERENTIAL_CONSTRAINTS` and `INFORMATION_SCHEMA_CATALOG_NAME`. No object is stored for them. Their rows are computed from the catalog for each statement that reads one ([ADR 0012](../adr/0012-information-schema-as-held-rows.md)).

1. **Finding a view (`snowmock-service`, `info_schema.rs`).** A query's table names are resolved against the session as before. A name whose schema is `INFORMATION_SCHEMA`, also one inside a stored view, is looked up among the views, not among the tables: the database must exist, a view that snowmock answers gets its rows, any other view of Snowflake's fails with `SNOWMOCK-0001`, and any other name with `002003`. `USE SCHEMA <database>.INFORMATION_SCHEMA` makes the schema current, so a view's name alone works too.
2. **Computing the rows (`snowmock-catalog`, `information_schema.rs`).** `columns.rs` next to it has each view's columns as recorded: order, both types, nullability. The rows of `APPLICABLE_ROLES` and `ENABLED_ROLES` depend on the session and are made in `info_schema.rs`. For the others the module builds the rows from the `MetadataStore`, the same source `SHOW` reads (`show.rs`). A row starts as all NULL and is filled by column name.
3. **Handing them to the engine (`snowmock-exec`, `held.rs`; `snowmock-storage`, `held.rs`).** `Engine::hold` turns the rows into one Arrow batch, and the partition store keeps it in memory under a path of its own (`held/<uuid>`). The table that the engine is given names that path as its only partition. The engine reads it with the scan it uses for every table, so `WHERE`, joins, `ORDER BY`, `INSERT … SELECT` and a describe-only request work without code of their own. Nothing is written to the object store, and the batch is dropped when the statement ends.

What the columns hold:

| View | Always NULL here, though Snowflake can have a value |
| --- | --- |
| `DATABASES`, `SCHEMATA`, `SEQUENCES` | nothing |
| `VIEWS` | nothing |
| `COLUMNS` | `COLLATION_NAME`, `DTD_IDENTIFIER`, `SCHEMA_EVOLUTION_RECORD`, `EXPRESSION` |
| `STAGES` | `STAGE_REGION`, `ENDPOINT` |
| `FILE_FORMATS` | nothing |
| `FUNCTIONS` | the columns of external functions (`API_INTEGRATION` to `COMPRESSION`), `IMPORTS`, `TARGET_PATH`, `INSTALLED_PACKAGES`, `EXTERNAL_ACCESS_INTEGRATIONS`, `SECRETS`, `ARTIFACT_REPOSITORY` |
| `PROCEDURES` | `INSTALLED_PACKAGES`, `EXTERNAL_ACCESS_INTEGRATIONS`, `SECRETS`, `ARTIFACT_REPOSITORY` |
| `INFORMATION_SCHEMA_CATALOG_NAME` | nothing |

The columns that Snowflake documents as not applicable are NULL on both sides, or have the constant that was recorded (`IS_INSERTABLE_INTO` and `IS_TYPED` `YES`, `CHECK_OPTION` `NONE`, …).

- `TABLE_TYPE` is `BASE TABLE` (transient tables too), `LOCAL TEMPORARY` or `VIEW`. `IS_TRANSIENT` is NULL for a view and a temporary table. `RETENTION_TIME` is 1, 0 for a temporary table and NULL for a view.
- `ROW_COUNT` and `BYTES` are sums over the partitions of the table's current version, as in `SHOW TABLES`, and NULL for a view.
- `LAST_ALTERED`, `LAST_DDL` and `LAST_DDL_BY` are kept with the table (`Table::changed`): DDL sets all three, and each statement that writes calls `MetadataStore::touch_table`. A table from a data directory of an older version shows its creation time until its next DDL, and a view from one has no `VIEW_DEFINITION`.
- `DATA_TYPE` is the type's name without length or precision, with `TEXT` for every string type and `NUMBER` for every exact number. `DATA_TYPE_ALIAS` is the type as the statement named it, in upper case. `CHARACTER_OCTET_LENGTH` is four times the length, at most 134217728.
- `DATABASES` and the two role views read the account, the other views the database they are asked in.
- `SEQUENCES` shows a sequence as [sequences](sequences.md) keeps it. `NUMERIC_PRECISION` is 38, although `NEXTVAL` is `NUMBER(19,0)`. `NEXT_VALUE` is after the block of values that is set aside.
- A stage, a file format and a function are [generic objects](generic-objects.md), stored as written. The options that a file format doesn't set have the defaults of its type; `NULL_IF` is a JSON array.
- What `FUNCTIONS` says about a function (argument names, return type, language, body, volatility, handler, …) is taken out of the text of its `CREATE FUNCTION` when it is read (`snowmock-sql`, `generic.rs`) and kept in properties of its own (`snowmock-catalog`, `routine.rs`). A return type of `VARCHAR` without a length is `VARCHAR(134217728)`.
- `SCHEMATA` has a row for `INFORMATION_SCHEMA` without owner or times. `TABLES`, `VIEWS` and `COLUMNS` have rows for the views of the schema that snowmock answers, also without owner or times.
- `IS_SECURE` follows `ALTER VIEW … SET SECURE` and `UNSET SECURE`, for functions too. `VIEW_DEFINITION` stays as it was. `CREATE VIEW` notes where the name and the `COMMENT` clause stand in its statement (`generic.rs`), and `view_text` in `typed.rs` writes both texts from that.
- `SHOW VIEWS` has Snowflake's columns, and lists the views of `INFORMATION_SCHEMA` as Snowflake does (created in 1970, no owner). `DESCRIBE VIEW INFORMATION_SCHEMA.<view>` shows the declared columns.

## Differences

- **Fifteen views only.** The other views of Snowflake's list (`OBJECT_PRIVILEGES`, `PIPES`, `LOAD_HISTORY`, …) fail with `SNOWMOCK-0001`. The table functions of the schema (`TABLE(INFORMATION_SCHEMA.QUERY_HISTORY())`, …) are not supported.
- **Roles.** `ENABLED_ROLES` has the session's role, `PUBLIC` and what they have by grants, and `APPLICABLE_ROLES` a row for each grant that gives the user a role; the owner of a system role is NULL (recorded 2026-12-25). On the account where it was recorded the user had `PUBLIC` twice; here it is there once. A session can have a role here that its user was never granted; it is in `ENABLED_ROLES` then and not in `APPLICABLE_ROLES`. When the session's role is dropped, or another session renames it, `ENABLED_ROLES` keeps the old name, with NULL as its owner.
- **Only these views are listed** in `TABLES`, `VIEWS`, `COLUMNS` and `SHOW VIEWS`; Snowflake listed 65 on 2026-12-25. Snowflake has a `COMMENT` for each view and each of its columns; here it is NULL.
- **Views without columns.** `COLUMNS` has the columns that a view got when it was created. A view whose query snowmock couldn't plan then, or one made before the columns were kept, has none ([views and CTAS](views-and-ctas.md)).
- **Columns that are always NULL** are in the table above.
- **The text of a view** (`VIEW_DEFINITION` and `text` of `SHOW VIEWS`): a view from v0.14.13 or earlier keeps its statement unchanged.
- **File formats show an unquoted value in upper case** (`compression = gzip` is `GZIP`); Snowflake shows it as written. `SKIP_HEADER` is NULL when the stored value is no whole number; a file format's options are not checked when it is created ([generic objects](generic-objects.md)).
- **`LAST_ALTERED` is when the statement started.** Rows of a long `INSERT` are visible only later than that, so a freshness check that ran in between sees no newer time for them. It never goes back. Right after a `CREATE` it is the same as `CREATED`; on Snowflake it is some 100 ms later. A rolled-back statement leaves its time behind; Snowflake's behaviour is not recorded.
- **`SHOW SCHEMAS`** gives `INFORMATION_SCHEMA` the database's creation time. Snowflake gives the current time.
- **Error text.** Snowflake adds a sentence that names the primary role and the privilege it needs to "does not exist or not authorized"; snowmock doesn't.
- **`BYTES`** is the size of snowmock's Parquet files, as in `SHOW TABLES`.
- **Materialized views, dynamic tables and event tables** are in `TABLES` (recorded 2026-12-27; up to v0.16.0 they were in no view). snowmock only stores them, so `ROW_COUNT` and `BYTES` are `NULL`, and `COLUMNS` doesn't list their columns, where Snowflake does; a query of one still fails. External, Iceberg and hybrid tables are in no view: the recording account can't make them.
- **No privileges.** Every object of the database is shown ([catalog](catalog.md)).
- **No limit on the size of a result,** so no `Information schema query returned too much data`, and no warehouse is needed.
- **Rows come in the order of schema and name**, or of the role. `APPLICABLE_ROLES` has the grants to the user first, then those to roles. Snowflake promises no order.
- **`INFORMATION_SCHEMA` is not an object of the catalog.** `CREATE SCHEMA INFORMATION_SCHEMA` fails with `002002` as on Snowflake; with `IF NOT EXISTS` it succeeds without doing anything, and `OR REPLACE` is `SNOWMOCK-0001`. `DROP SCHEMA INFORMATION_SCHEMA` says that it doesn't exist (`002003`); Snowflake's answer is not recorded.
- **A login that names `INFORMATION_SCHEMA` as its schema** gets no current schema.

## Recorded, and not

Recorded on a real account on 2026-12-25, with the statements of `scripts/record/cases/round2/40_information_schema.sql`: the columns of the views with their types and nullability in a result (SQL API) and as declared; the rows for permanent, transient and temporary tables, views, secure views, sequences, stages, file formats of every type and functions in SQL, JavaScript and Python; the rows of the schema's own views; what moves `LAST_ALTERED` and `LAST_DDL`; the errors above; `SHOW TABLES`, `SHOW VIEWS`, `DESCRIBE VIEW` for the schema.

Not verified against Snowflake:

- [ ] Whether `ENABLED_ROLES` has the roles that `USE SECONDARY ROLES ALL` adds. snowmock: no, and it leaves out a listed role too.
- [ ] `GRANT OWNERSHIP ON TABLE t …`, then `LAST_ALTERED`, `LAST_DDL` and `LAST_DDL_BY`. snowmock: as before; only `TABLE_OWNER` changes. The same for views and sequences.
- [ ] `USE SCHEMA INFORMATION_SCHEMA`, then `SELECT COUNT(*) FROM TABLES` and `SELECT CURRENT_SCHEMA()`. snowmock: works, `INFORMATION_SCHEMA`.
- [ ] `DROP SCHEMA INFORMATION_SCHEMA`. snowmock: `002003`.
- [ ] What a driver (not the SQL API) is told about the columns. snowmock: the same types.
- [ ] `ROW_TIMESTAMP_ON` and `IS_INTERACTIVE` of an ordinary table, recorded for a temporary one only. snowmock: `NO`.
- [ ] `DATA_TYPE_ALIAS` of a type written with spaces, `number( 10 , 2 )`. snowmock: `NUMBER(10,2)`.

## Try it

```sql
CREATE DATABASE shop;
CREATE TABLE orders (id INT NOT NULL, note VARCHAR(20) DEFAULT 'none');
INSERT INTO orders (id) VALUES (1), (2);
SELECT table_name, table_type, row_count
  FROM information_schema.tables
 WHERE table_schema = 'PUBLIC';                       -- ORDERS, BASE TABLE, 2
SELECT c.column_name, c.data_type, c.is_nullable, c.column_default
  FROM shop.information_schema.tables t
  JOIN shop.information_schema.columns c
    ON c.table_schema = t.table_schema AND c.table_name = t.table_name
 ORDER BY c.ordinal_position;                         -- ID NUMBER NO NULL / NOTE TEXT YES 'none'
CREATE SEQUENCE order_ids START = 100;
SELECT sequence_name, next_value FROM information_schema.sequences;  -- ORDER_IDS, 100
SELECT * FROM information_schema.pipes;               -- SNOWMOCK-0001
```
