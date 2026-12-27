# GET_DDL

## How Snowflake does it

`GET_DDL('<type>', '<name>'[, <full names>])` returns the statement that would make the object as it is now: not the one that made it. Types are resolved to their full forms, defaults are printed from the parsed expression, and some settings are left out ([GET_DDL](https://docs.snowflake.com/en/sql-reference/functions/get_ddl)). A view keeps the text of its query as written.

## How snowmock does it

`snowmock-service` (`get_ddl.rs`) writes the text from the catalog; `snowmock-sql` (`ddl_text.rs`) has the forms of default expressions and finds a view's query in the stored statement. It covers `TABLE`, `VIEW` (either word finds a table or a view), `SCHEMA`, `DATABASE`, `SEQUENCE` and `FILE_FORMAT`. All of it is recorded on 2026-12-26:

- A table has its columns (with `NOT NULL`, `DEFAULT` or `autoincrement`, `COMMENT`), then its unique keys, its primary key and its foreign keys. `CLUSTER BY` is as written, and a permanent table of a transient schema is `TRANSIENT`. The retention time, change tracking and the comments of keys are not written.
- A name is quoted when it isn't upper-case letters, digits, `_` and `$`, or is one of the words that Snowflake quotes.
- A sequence is written without its comment.
- A schema is its sequences, tables, views and file formats, each by name (temporary tables first), without stages. A database is its schemas. The order is by name also where a foreign key points to a later table, so such a text fails when run, as on Snowflake.
- A file format has the options that differ from the default, in Snowflake's order.

`CREATE SCHEMA` takes `TRANSIENT` and `COMMENT` so that the text of a schema can be run.

## Differences

- `PRIMARY` and `FOREIGN` are quoted as column names, which the parser here needs (Snowflake's form is not recorded).
- A tag, row access policy or aggregation policy that `CREATE TABLE` names is not kept by snowmock, so the text doesn't have it.
- A foreign key whose referenced key was dropped is still written, and the text then fails to run.
- `GET_DDL` works as an item of a `SELECT` without a table, with constant arguments. It is not available in `SET`, a view or a query over a table.
- Functions, procedures, streams, tasks, pipes, warehouses and the other types are refused (`SNOWMOCK-0001`), and so is a schema or database that holds one (stages aside). So are file formats other than `CSV` and `JSON`, temporary file formats, options that are not recorded, a quote inside an item of `NULL_IF`, and views other than plain and `SECURE` ones.
- A default is written in Snowflake's form for literals, calls of functions, operators, casts, `NOT`, the current date and time and `<sequence>.NEXTVAL`. Others stay as written: Snowflake rewrites some (`CASE`, `IFF`, `TO_*`) into forms of its own.
- Not recorded: the text of a transient database or a database with a comment, the error code of an unknown type. A temporary view is written like any view; the text of a schema has it and then the permanent view that it hides, as on Snowflake (recorded 2026-12-27).

## Try it

```sql
CREATE TABLE t (id INT AUTOINCREMENT, name VARCHAR(10) DEFAULT 'x', PRIMARY KEY (id));
SELECT GET_DDL('TABLE', 't');
```
