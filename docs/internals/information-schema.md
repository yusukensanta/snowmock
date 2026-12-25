# `INFORMATION_SCHEMA` views (fidelity L2)

## How Snowflake does it

Every database has a read-only schema named `INFORMATION_SCHEMA`, which Snowflake creates with the database. Its views describe the database's objects, and a few describe the account. It is the SQL face of the metadata that the `SHOW` commands list: rows that a query can filter, join, group and sort.

- **Names.** A view is named `<database>.INFORMATION_SCHEMA.<view>`, or `INFORMATION_SCHEMA.<view>` for the current database, or by its name alone after `USE SCHEMA <database>.INFORMATION_SCHEMA`.
- **Contents.** A view shows all schemas of its database, not only the current one. Names are stored as the catalog has them, so an unquoted identifier appears in upper case, and comparisons are ordinary case-sensitive SQL (`SHOW … LIKE` is not).
- **`TABLES`** has a row for each table *and* each view, also the views of `INFORMATION_SCHEMA` itself; the documentation suggests `WHERE table_schema != 'INFORMATION_SCHEMA'` to leave them out. Dropped tables are not shown.
- **Privileges.** A view shows only the objects the current role may see.
- **Cost.** The metadata is in the cloud services layer, but the query runs on a warehouse. A query that is not selective enough fails with `Information schema query returned too much data`. Results are not guaranteed to be consistent with DDL that runs at the same time.
- **Columns.** Many columns come from the SQL standard and are documented as not applicable to Snowflake.

References: [Snowflake Information Schema](https://docs.snowflake.com/en/sql-reference/info-schema), [TABLES](https://docs.snowflake.com/en/sql-reference/info-schema/tables), [COLUMNS](https://docs.snowflake.com/en/sql-reference/info-schema/columns), [SCHEMATA](https://docs.snowflake.com/en/sql-reference/info-schema/schemata), [VIEWS](https://docs.snowflake.com/en/sql-reference/info-schema/views).

## How snowmock does it

Four views can be queried: `TABLES`, `COLUMNS`, `SCHEMATA` and `VIEWS`. No object is stored for them. Their rows are computed from the catalog for each statement that reads one ([ADR 0012](../adr/0012-information-schema-as-held-rows.md)).

1. **Finding a view (`snowmock-service`, `info_schema.rs`).** A query's table names are resolved against the session as before. A name whose schema is `INFORMATION_SCHEMA` is looked up among the views, not among the tables: the database must exist, a view that snowmock answers gets its rows, any other view of Snowflake's fails with `SNOWMOCK-0001`, and any other name with `002003`. `USE SCHEMA <database>.INFORMATION_SCHEMA` makes the schema current, so a view's name alone works too.
2. **Computing the rows (`snowmock-catalog`, `information_schema.rs`).** This module has each view's column list, in the order of Snowflake's reference page, and builds the rows from the `MetadataStore`, the same source `SHOW` reads (`show.rs`). A row starts as all NULL and is filled by column name.
3. **Handing them to the engine (`snowmock-exec`, `held.rs`; `snowmock-storage`, `held.rs`).** `Engine::hold` turns the rows into one Arrow batch, and the partition store keeps it in memory under a path of its own (`held/<uuid>`). The table that the engine is given names that path as its only partition. The engine reads it with the scan it uses for every table, so `WHERE`, joins, `ORDER BY`, `INSERT … SELECT` and a describe-only request work without code of their own. Nothing is written to the object store, and the batch is dropped when the statement ends.

What the columns hold:

| View | Filled | Always NULL |
| --- | --- | --- |
| `SCHEMATA` | `CATALOG_NAME`, `SCHEMA_NAME`, `SCHEMA_OWNER`, `IS_TRANSIENT`, `CREATED`, `COMMENT` | `IS_MANAGED_ACCESS`, `RETENTION_TIME`, `LAST_ALTERED`, and the four documented as not applicable (`DEFAULT_CHARACTER_SET_CATALOG`, `DEFAULT_CHARACTER_SET_SCHEMA`, `DEFAULT_CHARACTER_SET_NAME`, `SQL_PATH`) |
| `TABLES` | `TABLE_CATALOG`, `TABLE_SCHEMA`, `TABLE_NAME`, `TABLE_OWNER`, `TABLE_TYPE`, `IS_TRANSIENT`, `ROW_COUNT`, `BYTES`, `CREATED`, `COMMENT`, `IS_TEMPORARY`, `IS_ICEBERG`, `IS_DYNAMIC`, `IS_HYBRID` | `CLUSTERING_KEY`, `RETENTION_TIME`, `LAST_ALTERED`, `LAST_DDL`, `LAST_DDL_BY`, `AUTO_CLUSTERING_ON`, `IS_IMMUTABLE`, `ERROR_LOGGING`, `IS_CLUSTER_BY_AUTO`, and the eight documented as not applicable (`SELF_REFERENCING_COLUMN_NAME` to `COMMIT_ACTION`) |
| `VIEWS` | `TABLE_CATALOG`, `TABLE_SCHEMA`, `TABLE_NAME`, `TABLE_OWNER`, `IS_SECURE`, `CREATED`, `COMMENT` | `VIEW_DEFINITION`, `LAST_ALTERED`, `LAST_DDL`, `LAST_DDL_BY`, and the three documented as not applicable (`CHECK_OPTION`, `IS_UPDATABLE`, `INSERTABLE_INTO`) |
| `COLUMNS` | `TABLE_CATALOG`, `TABLE_SCHEMA`, `TABLE_NAME`, `COLUMN_NAME`, `ORDINAL_POSITION`, `COLUMN_DEFAULT`, `IS_NULLABLE`, `DATA_TYPE`, `CHARACTER_MAXIMUM_LENGTH` (text), `NUMERIC_PRECISION`, `NUMERIC_PRECISION_RADIX` and `NUMERIC_SCALE` (`NUMBER`), `IS_IDENTITY`, and for an identity column `IDENTITY_GENERATION`, `IDENTITY_START`, `IDENTITY_INCREMENT`, `IDENTITY_CYCLE` and `IDENTITY_ORDERED` ([sequences](sequences.md)), `COMMENT`, `KIND` | `CHARACTER_OCTET_LENGTH`, `SCHEMA_EVOLUTION_RECORD`, `DATA_TYPE_ALIAS`, `EXPRESSION`, and the 23 documented as not applicable (`DATETIME_PRECISION` to `IS_SELF_REFERENCING`, `IDENTITY_MAXIMUM`, `IDENTITY_MINIMUM`) |

- A flag is the text `YES` or `NO`. `TABLE_TYPE` is `BASE TABLE`, `TEMPORARY TABLE` or `VIEW`. `IS_ICEBERG`, `IS_DYNAMIC` and `IS_HYBRID` are `NO` for every row, because those tables are other object types here ([generic objects](generic-objects.md)). `KIND` is `COLUMN` for every row.
- `ROW_COUNT` and `BYTES` are sums over the partitions of the table's current version, as in `SHOW TABLES`, and NULL for a view.
- `DATA_TYPE` is the type's name without length or precision, with `TEXT` for every string type and `NUMBER` for every exact number.
- `SCHEMATA` has a row for `INFORMATION_SCHEMA`, the one `SHOW SCHEMAS` lists: no owner, and created with the database.
- A column is NULL when snowmock doesn't keep the fact (the time of the last change, the type name a column was declared with, the text of a `CREATE VIEW` statement as a whole) or doesn't model the feature (retention, clustering).

## Differences

- **Four views only.** The other views of Snowflake's list (`DATABASES`, `SEQUENCES`, `STAGES`, `FUNCTIONS`, …) fail with `SNOWMOCK-0001`. The table functions of the schema (`TABLE(INFORMATION_SCHEMA.QUERY_HISTORY())`, …) are not supported.
- **The views don't list themselves.** `TABLES`, `VIEWS` and `COLUMNS` have no rows for the views of `INFORMATION_SCHEMA`. On Snowflake they do, so a query without `table_schema != 'INFORMATION_SCHEMA'` returns more rows there.
- **`COLUMNS` has no rows for the columns of views**, only of tables. A view's columns aren't in the catalog.
- **Columns that are always NULL** are in the table above. Among them are ones Snowflake fills: `LAST_ALTERED` (dbt reads it for source freshness), `VIEW_DEFINITION`, `RETENTION_TIME`, `IS_MANAGED_ACCESS`, `CHARACTER_OCTET_LENGTH` and `DATA_TYPE_ALIAS`.
- **Column types are the documentation's words.** `NUMBER` columns are `NUMBER(38,0)`, text columns `VARCHAR(16777216)`, timestamps `TIMESTAMP_LTZ(9)`, and every column is nullable. What a driver is told on Snowflake (precision, scale, length, nullability) is not recorded.
- **`BYTES`** is the size of snowmock's Parquet files, as in `SHOW TABLES`.
- **Materialized views, and the specialised tables** that snowmock stores as generic objects (dynamic, Iceberg, external, event, hybrid), are in no view.
- **No privileges.** Every object of the database is shown ([catalog](catalog.md)).
- **No limit on the size of a result,** so no `Information schema query returned too much data`, and no warehouse is needed.
- **Rows come in the order of schema and name.** Snowflake promises no order.
- **`INFORMATION_SCHEMA` is not an object of the catalog.** `SHOW TABLES IN SCHEMA INFORMATION_SCHEMA`, `SHOW VIEWS IN SCHEMA INFORMATION_SCHEMA` and `DESCRIBE VIEW INFORMATION_SCHEMA.TABLES` fail with `002003`, as for a schema that doesn't exist. `CREATE SCHEMA INFORMATION_SCHEMA` fails with `002002` (already exists), or succeeds without doing anything with `IF NOT EXISTS`, and `OR REPLACE` is `SNOWMOCK-0001`; `DROP SCHEMA INFORMATION_SCHEMA` says that it doesn't exist (`002003`). A statement that writes to a view (`INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE INFORMATION_SCHEMA.x`) fails with `002003`; Snowflake's error for these is not recorded.
- **A view inside a stored view** is not found (`002003`) until views are read through this path too.
- **A login that names `INFORMATION_SCHEMA` as its schema** gets no current schema.

## Not verified against Snowflake

Nothing in this note has been recorded from a real account. The column names and their order are from the reference pages; everything else in the list below is what to run there. `scripts/record/cases/round2/40_information_schema.sql` has these statements as cases. Setup: `CREATE TABLE t (id NUMBER(10,2) NOT NULL DEFAULT 0, name VARCHAR(20) COMMENT 'who', note STRING, f FLOAT, b BINARY, at TIMESTAMP_NTZ); CREATE TRANSIENT TABLE tr (x INT); CREATE TEMPORARY TABLE tmp (x INT); CREATE VIEW v AS SELECT id FROM t; CREATE SECURE VIEW sv AS SELECT id FROM t;`

- [ ] The result columns of `SELECT * FROM INFORMATION_SCHEMA.TABLES` (and `COLUMNS`, `SCHEMATA`, `VIEWS`): each column's type, precision, scale, length and nullability as the driver reports them. snowmock: `NUMBER(38,0)`, `VARCHAR(16777216)`, `TIMESTAMP_LTZ(9)`, `BOOLEAN`, all nullable.
- [ ] `SELECT table_name, table_type, is_transient, is_temporary, row_count, bytes, retention_time, auto_clustering_on, clustering_key, is_iceberg, is_dynamic, is_immutable, is_hybrid, error_logging, is_cluster_by_auto FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = CURRENT_SCHEMA()`. snowmock: `BASE TABLE` for `t` and `tr`, `TEMPORARY TABLE` for `tmp`, `VIEW` for both views; flags `YES`/`NO`; a view's `ROW_COUNT` and `BYTES` NULL; the rest NULL.
- [ ] `SELECT last_altered, last_ddl, last_ddl_by, created FROM INFORMATION_SCHEMA.TABLES WHERE table_name = 'T'`. snowmock: NULL but `CREATED`.
- [ ] `SELECT column_name, ordinal_position, column_default, is_nullable, data_type, character_maximum_length, character_octet_length, numeric_precision, numeric_precision_radix, numeric_scale, datetime_precision, is_identity, data_type_alias, kind FROM INFORMATION_SCHEMA.COLUMNS WHERE table_name = 'T' ORDER BY ordinal_position`. snowmock: `DATA_TYPE` `NUMBER`, `TEXT`, `TEXT`, `FLOAT`, `BINARY`, `TIMESTAMP_NTZ`; the length only for text; precision, radix 10 and scale only for `NUMBER`; `COLUMN_DEFAULT` `0` as written; `IS_IDENTITY` `NO`; `KIND` `COLUMN`; the rest NULL.
- [ ] `SELECT table_name, COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS WHERE table_name IN ('V', 'SV') GROUP BY 1`: are a view's columns listed? snowmock: no rows.
- [ ] `SELECT table_name, view_definition, is_secure FROM INFORMATION_SCHEMA.VIEWS WHERE table_schema = CURRENT_SCHEMA()`: the form of `VIEW_DEFINITION` (the whole statement or the query), and for a secure view. snowmock: NULL, `NO` and `YES`.
- [ ] `SELECT schema_name, schema_owner, is_transient, is_managed_access, retention_time, created, last_altered, comment FROM INFORMATION_SCHEMA.SCHEMATA`: the row of `INFORMATION_SCHEMA` itself. snowmock: owner NULL, `NO`, NULL, NULL, the database's creation time, NULL, and `Views describing the contents of schemas in this database`.
- [ ] `SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = 'INFORMATION_SCHEMA'` and the same for `VIEWS` and `COLUMNS`. snowmock: 0.
- [ ] `SELECT * FROM INFORMATION_SCHEMA.NO_SUCH_VIEW` and `SELECT * FROM NO_SUCH_DB.INFORMATION_SCHEMA.TABLES`. snowmock: `002003` (`42S02`), `Object '…' does not exist or not authorized.`, both times.
- [ ] `INSERT INTO INFORMATION_SCHEMA.TABLES (table_name) VALUES ('X')`, `DELETE FROM INFORMATION_SCHEMA.TABLES`, `CREATE TABLE INFORMATION_SCHEMA.mine (a INT)`, `CREATE SCHEMA INFORMATION_SCHEMA`, `DROP SCHEMA INFORMATION_SCHEMA`. snowmock: `002003` for the first three, `002002` for the fourth, `002003` for the last.
- [ ] `USE SCHEMA INFORMATION_SCHEMA`, then `SELECT COUNT(*) FROM TABLES` and `SELECT CURRENT_SCHEMA()`. snowmock: works, `INFORMATION_SCHEMA`.
- [ ] `SHOW TABLES IN SCHEMA INFORMATION_SCHEMA`, `SHOW VIEWS IN SCHEMA INFORMATION_SCHEMA`, `DESCRIBE VIEW INFORMATION_SCHEMA.TABLES`. snowmock: `002003` for all three.
- [ ] `SELECT table_name FROM INFORMATION_SCHEMA.TABLES WHERE table_name = 't'` (lower case). snowmock: no rows.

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
SELECT * FROM information_schema.sequences;           -- SNOWMOCK-0001
```
