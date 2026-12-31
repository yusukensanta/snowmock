# GET_DDL

## How Snowflake does it

`GET_DDL('<type>', '<name>'[, <full names>])` returns the statement that would make the object as it is now: not the one that made it. Types are resolved to their full forms, defaults are printed from the parsed expression, and some settings are left out ([GET_DDL](https://docs.snowflake.com/en/sql-reference/functions/get_ddl)). A view keeps the text of its query as written, and has the columns it was made with, also when the query no longer runs (recorded 2026-12-31, #1537).

## How snowmock does it

`snowmock-service` (`get_ddl.rs`) writes the text from the catalog; `snowmock-sql` (`ddl_text.rs`) has the forms of default expressions and finds a view's query in the stored statement. It covers `TABLE`, `VIEW` (either word finds a table or a view), `SCHEMA`, `DATABASE`, `SEQUENCE`, `FILE_FORMAT`, `FUNCTION`, `PROCEDURE`, `STREAM`, `TASK`, `PIPE`, `TAG` and `POLICY` (masking and row access policies). What isn't of a function, procedure, stream, task, pipe, tag or policy is recorded on 2026-12-26:

- A table has its columns (with `NOT NULL`, `DEFAULT` or `autoincrement`, `COMMENT`), then its unique keys, its primary key and its foreign keys (not one whose key or table is gone, recorded 2026-12-28). `CLUSTER BY` is as written, with its `LINEAR` when the statement had one (recorded 2026-12-27; a table of an earlier version is written without it), and a permanent table of a transient schema is `TRANSIENT`. The retention time, change tracking and the comments of keys are not written.
- A name is quoted when it isn't upper-case letters, digits, `_` and `$`, or is one of the words that Snowflake quotes.
- A sequence is written without its comment.
- A temporary file format is written as `CREATE OR REPLACE TEMPORARY FILE FORMAT` (recorded 2026-12-30).
- A schema is its tags, sequences, tables, views, file formats, functions, procedures, streams, pipes, tasks and policies, each by name (temporary tables first, overloads by their argument types, masking and row access policies together; tags and policies recorded 2026-12-30), without stages. A database is its schemas. The order is by name also where a foreign key points to a later table, or a task comes after a later one, so such a text fails when run, as Snowflake's order makes it.
- A file format has the options that differ from the default, in Snowflake's order, which is each type's own (`CSV`, `JSON`, `AVRO`, `ORC`, `PARQUET`, `XML`; all but `CSV` recorded in full on 2026-12-28). `TYPE` is left out when it is `CSV`, and `NULL_IF = ()` is written for `JSON`, `AVRO`, `ORC` and `PARQUET` also when the statement had none. A string is compared with the default as written (`DATE_FORMAT = 'auto'` is written, `'AUTO'` is not), only `NONE` in any case; `FILE_EXTENSION` is written whenever it was given.

A function or procedure is named with its argument types, `'f(int, varchar)'`. A name without them, types that no overload has, and a type with a length or precision are `002001`. Its text is written from the facts taken out of the `CREATE` statement (recorded 2026-12-27):

- The name and the argument names are always quoted, except for the name when full names are asked for. A type written without a length stays without one (`VARCHAR`, `BINARY`), and others are written in full (`INT` is `NUMBER(38,0)`).
- In order: `RETURNS`, `LANGUAGE`, `STRICT`, `IMMUTABLE`, `MEMOIZABLE` (with no line break after it), `RUNTIME_VERSION`, `ARTIFACT_REPOSITORY` (whenever there are `PACKAGES`), `PACKAGES`, `HANDLER`, `COMMENT`, and `EXECUTE AS` for a procedure, also when it is `OWNER`.
- `TEMPORARY`, `VOLATILE`, `CALLED ON NULL INPUT`, `NOT NULL` of the return type and `COPY GRANTS` are not written.
- The body is in single quotes, with quotes doubled and backslashes escaped.

snowmock keeps streams, tasks and pipes and runs none of them; their text is written from what it keeps (recorded 2026-12-27):

- A stream is `on table` or `on view` and `append_only = true` when it is. `APPEND_ONLY = FALSE`, `SHOW_INITIAL_ROWS`, the comment and `COPY GRANTS` are not written. The source is named without the database, or the database and schema, that are the stream's own (only the case of both is recorded).
- A task has `warehouse`, `schedule`, `config`, the other parameters by name, `COMMENT`, `allow_overlapping_execution=true` when it is set, `after` (full names, by name), `when` and `as`, the last two as written.
- A pipe has `auto_ingest`, `comment` and its `COPY` as written.

A tag has its `allowed_values`, each once and in the order written, and the comment it has now; a carriage return in them is escaped as `\r` (recorded 2026-12-30).

A masking policy or a row access policy has its arguments with their types in full, the type it returns, its body as written without the comments in front of it and behind it, the comment it has now, and `EXEMPT_OTHER_POLICIES=TRUE` when it is set (recorded 2026-12-30). The name of an argument is never quoted, so the text of a policy with an argument `"b c"` doesn't run on Snowflake either. `COMMENT = '…'` at the end of a statement is the policy's comment, unless the body is an expression only with it, as where an argument is named `comment`. `WITH TAG (…)` behind it isn't written, as on Snowflake. `DESCRIBE` of a policy has Snowflake's columns `name`, `signature` (base types), `return_type` and `body`.

`ALTER TAG … { ADD | DROP | SET } ALLOWED_VALUES`, `ALTER TAG … UNSET ALLOWED_VALUES` and `ALTER … POLICY … SET BODY ->` change the kept statement, as recorded on 2026-12-30: `ADD` puts what is new at the end, `SET` replaces them all, `DROP` of a value that isn't there does nothing, and a tag that lost its last value has `allowed_values` without one. Of a tag or policy that v0.22.0 or earlier made they still succeed without an effect.

A type that there is no text of is `002030`, a stage too (recorded 2026-12-27): a missing stage is `002003`, an existing one `002030`.

`CREATE SCHEMA` takes `TRANSIENT` and `COMMENT` so that the text of a schema can be run.

## Differences

- `PRIMARY` and `FOREIGN` are quoted as column names, which the parser here needs (Snowflake's form is not recorded).
- A value of a file format written as a word without quotes comes back in upper case (`compression = gzip` is `COMPRESSION = GZIP`, `type = json` is `TYPE = JSON`); Snowflake keeps the case.
- `GET_DDL` works as an item of a `SELECT` without a table, with constant arguments. It is not available in `SET`, a view or a query over a table.
- `'ROLE'` is `002030`, and `002043` on Snowflake.
- Warehouses and the other types are refused (`SNOWMOCK-0001`), and so is a schema or database that holds one (stages aside). So are a schema or database with a temporary file format, options that are not recorded, a quote inside an item of `NULL_IF`, and views other than plain and `SECURE` ones.
- A stream on anything but a table or view, one with `AT`, `BEFORE` or `INSERT_ONLY = TRUE`, a task or pipe with a parameter not named above, and any of the three with a modifier or a tag is refused. So is a pipe whose `COPY` has credentials, and any of the three made by an earlier version, which kept neither the text as written nor what its names meant.
- A tag is refused when it was made by v0.22.0 or earlier (which lost the escapes of its strings), when it has a clause besides `ALLOWED_VALUES` and `COMMENT` (`PROPAGATE`), and after an `ALTER` that snowmock accepts and doesn't apply (`SET MASKING POLICY`, `SET PROPAGATE`, and `UNSET PROPAGATE` where that stands behind the values), since its text could be the old one. `CREATE OR REPLACE TAG` makes it writable again. v0.22.0 doesn't know of this: when it opens the data directory and runs an `ALTER` of the allowed values, which it doesn't apply, the tag is still written with its old text. A schema or database that holds a tag or a policy that is refused is refused too.
- The same goes for a masking policy or a row access policy: one made by v0.22.0 or earlier is refused, and so is one after a `SET TAG` in v0.23.0 or earlier. `SET TAG` and `UNSET TAG` leave the text as it is, as on Snowflake (recorded 2026-12-30, #1426). `DESCRIBE` of such a policy, and of one whose statement can't be read, lists its properties and its definition instead of Snowflake's columns. Also refused are the other kinds of policy, and a name that a masking policy and a row access policy share, which Snowflake doesn't allow and snowmock does.
- Not recorded: `USER_TASK_MANAGED_INITIAL_WAREHOUSE_SIZE` (the role can't make serverless tasks), and `auto_ingest=true`.
- The text of a task follows `ALTER TASK ... { ADD AFTER | REMOVE AFTER | MODIFY AS | MODIFY WHEN | REMOVE WHEN }`, as recorded ([generic-objects](generic-objects.md)).
- A task whose body is a block is written without `$$`, as on Snowflake, and the text runs here as a statement of its own, in a scripting block and in a script file (#998, #1039).
- A function or procedure is refused when the text would leave something out: a language other than SQL, JavaScript and Python, a clause that snowmock keeps no facts of (`IMPORTS`, `SECRETS`, `EXTERNAL_ACCESS_INTEGRATIONS`, `LOG_LEVEL` and the like), an external or data metric function, or a property set later with `ALTER`. One made by an earlier version, whose text can't be read again, is refused too.
- A string without a length that is written as `VARCHAR(134217728)` in what is returned is written as `VARCHAR`.
- A default, of a column or an argument, is written in Snowflake's form for literals, calls of functions, operators, casts, `NOT`, the current date and time and `<sequence>.NEXTVAL`, and for the rewrites recorded on 2026-12-28 (`COALESCE` of up to 32 values, `NVL2` of a number, `TO_*`; `TO_DATE`, `TO_TIME` and `TO_TIMESTAMP` of a string only). Others stay as written, `CASE` among them, which Snowflake writes with functions of its own (`CASE_FLATTENED`). A new table keeps these forms, so `DESCRIBE`, `SHOW COLUMNS` and `INFORMATION_SCHEMA.COLUMNS` show them too, as `DESCRIBE` does on Snowflake.
- Not recorded: the text of a transient database or a database with a comment. A temporary view is written like any view; the text of a schema has it and then the permanent view that it hides, as on Snowflake (recorded 2026-12-27).

## Try it

```sql
CREATE TABLE t (id INT AUTOINCREMENT, name VARCHAR(10) DEFAULT 'x', PRIMARY KEY (id));
SELECT GET_DDL('TABLE', 't');
```
