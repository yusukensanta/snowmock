# Stages, PUT, GET, LIST, REMOVE and COPY INTO a table (fidelity L2)

## How Snowflake does it

- **Stages.** A stage is a place for files. An *internal* stage is a prefix in the account's own cloud bucket, and there are three kinds: a named stage (`CREATE STAGE s`, `@s`), one for each user (`@~`) and one for each table (`@%t`). An *external* stage points to a bucket of the customer's.
- **`PUT`.** The server doesn't receive the file. It answers with the stage's location in cloud storage, temporary credentials and an encryption key, and the driver uploads the file itself, by default gzip-compressed, with the storage service's protocol. The driver then makes the statement's result (source, target, sizes, status) on its own.
- **`GET`.** The same in the other direction: the server answers with the files to fetch and where they are, and the driver downloads them into a local directory.
- **`LIST`.** Returns each file's name, size, MD5 and time of the last change. The path after the stage is a prefix, and `PATTERN` is a regular expression.
- **`REMOVE`.** Deletes the files that the path and `PATTERN` select, and returns a row for each.
- **`COPY INTO <table>`.** A warehouse reads the staged files that the path, `FILES` or `PATTERN` select, parses them as the file format says, converts each field to its column's type and adds the rows as new micro-partitions.
  - The file format comes from the statement, or else from the stage, and can be a named `FILE FORMAT`.
  - Snowflake keeps a *load history* for each table. A file that was loaded is skipped the next time, unless its content changed or the statement says `FORCE = TRUE`.
  - With the default `ON_ERROR = ABORT_STATEMENT`, one bad record means that nothing is loaded.

References: [PUT](https://docs.snowflake.com/en/sql-reference/sql/put), [GET](https://docs.snowflake.com/en/sql-reference/sql/get), [LIST](https://docs.snowflake.com/en/sql-reference/sql/list), [REMOVE](https://docs.snowflake.com/en/sql-reference/sql/remove), [COPY INTO \<table\>](https://docs.snowflake.com/en/sql-reference/sql/copy-into-table), [CREATE FILE FORMAT](https://docs.snowflake.com/en/sql-reference/sql/create-file-format), [Choosing an internal stage](https://docs.snowflake.com/en/user-guide/data-load-local-file-system-create-stage), [Load metadata](https://docs.snowflake.com/en/user-guide/data-load-considerations-load#load-metadata).

## How snowmock does it

The path of a file, from the driver to a table:

1. **`snowmock-sql`** (`stage.rs`) reads the five statements with a scanner of its own, because a `file://` path and a location such as `@db.schema.s/path` are not SQL tokens. It only reads syntax: a location, and after it `KEY = value` options in the order written.
2. **`snowmock-service`** (`stage_exec.rs`) resolves the location against the session and the catalog. A named stage is the generic `STAGE` object ([generic objects](generic-objects.md)), and it must exist. Each stage has a key in the stage store:

   | Stage | Key |
   | --- | --- |
   | `@s` | `named/<database>/<schema>/<name>/<created_on>` |
   | `@~` | `user/<user>` |
   | `@%t` | `table/<database>/<schema>/<table>/<created_on>` |

   The time of creation is part of the key, so a stage that is dropped and created again starts empty, unless the clock didn't move in between (a test's virtual clock).
3. **`PUT`** moves no bytes. Its answer says `command: UPLOAD`, the local path, the options, and a `stageInfo` that names snowmock itself as a Google Cloud Storage endpoint ([ADR 0011](../adr/0011-stage-uploads-as-gcs.md)): `locationType: GCS`, `endPoint: http://<host>/storage` and `location: <stage key>[/<path>]`.
4. **The driver** gzips the file and sends it to `PUT /storage/<stage key>/<path>/<file>`. Without `OVERWRITE = TRUE` it first asks with `HEAD` whether the file is there, and uploads with a header that makes the upload fail (412) if it is.
5. **`snowmock-server`** (`storage.rs`) has those two routes, and `GET` for downloads. They don't decompress the body, and they have no size limit.
6. **`snowmock-storage`** (`stage.rs`) keeps the bytes as they arrived under `stages/<key>` in the object store that also holds the partitions: files under `--data-dir`, otherwise memory. Next to each file, under `stage-meta/`, are its size, MD5, the time of the upload (from snowmock's clock) and the digest the driver sent.
7. **`LIST`** reads that metadata. A named stage's files are shown as `<stage name in lower case>/<path>`, the others as their path.
8. **`REMOVE`** deletes the selected files and their metadata, and returns `name` and `result` (`removed`) for each. A table's load history doesn't change.
9. **`GET`** selects files as `LIST` does and answers `command: DOWNLOAD` with their paths in the stage, the local directory and the same `stageInfo` as a `PUT`. The driver fetches each with `GET /storage/<stage key>/<path>`; for a large file it first asks for the size with `HEAD` and then fetches ranges (`Range: bytes=<first>-<last>`, answered with 206). When no file is selected there is nothing to transfer, and the answer is an ordinary result with the columns `file`, `size`, `status`, `message` and no rows.
10. **`COPY INTO <table>`**:
   - selects the files: those whose path starts with the location's path, or the `FILES`, or those whose path after the location's path matches the whole `PATTERN`;
   - drops the ones the table's load history has with the same MD5, unless `FORCE = TRUE`. The history is in the catalog (`MetadataStore::loads`), and like the table's partitions it goes with a dropped or replaced table and follows a renamed one. `TRUNCATE TABLE` empties it;
   - reads every remaining file in **`snowmock-exec`** (`load.rs`): gzip if the file starts with gzip's magic bytes, then CSV by the file format's options. A Parquet file is decoded in `snowmock-storage`, which owns the Parquet library, and each value becomes the text that a cast from a string reads (`2026-12-25`, `2026-12-25 06:07:08.123456000`, with ` +00:00` for a timestamp with a zone, `12.50`, `true`, hexadecimal for bytes);
   - maps the records to the target columns: a CSV record's fields in order; with a transformation (`FROM (SELECT $2, $1 FROM @s)`, `SELECT $1:"name" FROM @s` for Parquet), one field or element for each column; with `MATCH_BY_COLUMN_NAME` (Parquet), the element of the column's name. A field or element that a record doesn't have is NULL;
   - inserts all records with one bulk `INSERT` of text values, the same one a driver sends with array binds. So a field is converted by the cast an inserted string gets ([casts](casts.md)), a column that isn't named gets its default, and nothing is written if any record fails;
   - records the files in the load history, removes them with `PURGE = TRUE`, and returns one row for each file.

A name can be given as `IDENTIFIER('db.schema.t')` or `IDENTIFIER(?)` in any statement, not only these: `snowmock-sql` (`identifier_fn.rs`) replaces the call by the quoted name before the statement is compiled, and reads the string as an object name, so nothing else can come out of a bind. A `?` can also stand for the value of an option (`ON_ERROR = ?`). This is what the Python connector's `write_pandas` sends: a temporary stage named by a bind, `PUT` of Parquet files, and a `COPY` with `$1:"column"` for each column.

`SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s/path', FILE_FORMAT => 'name'))` lists the columns of the Parquet files at a location: the name, the type the column is read as (`NUMBER(38, 0)` for integers, `REAL` for floating point, `NUMBER(p, s)` for decimals, `TEXT`, `BINARY` (bytes are `TEXT` unless the file format says `BINARY_AS_TEXT = FALSE`), `BOOLEAN`, `DATE`, `TIME`, `TIMESTAMP_NTZ`, and `TIMESTAMP_LTZ` for a timestamp with a zone), whether it can be NULL, the expression that reads it (`$1:"name"::TYPE`), the files, and its position. `write_pandas` asks this when it creates the table itself (`auto_create_table`, `overwrite`), then creates the table with those types and casts to them in its `COPY`.

Parquet file format options that are read: `TYPE = PARQUET`, `BINARY_AS_TEXT`, and `COMPRESSION` (`AUTO`, `SNAPPY`, `NONE`; the file says itself how it is compressed). CSV file format options that are read: `TYPE = CSV`, `COMPRESSION` (`AUTO`, `GZIP`, `NONE`), `FIELD_DELIMITER` (one character), `SKIP_HEADER`, `FIELD_OPTIONALLY_ENCLOSED_BY`, `NULL_IF`, `EMPTY_FIELD_AS_NULL`, `ERROR_ON_COLUMN_COUNT_MISMATCH` and `ESCAPE_UNENCLOSED_FIELD` (`NONE` or the backslash). Copy options: `FILES`, `PATTERN`, `FILE_FORMAT`, `FORCE`, `PURGE`, `MATCH_BY_COLUMN_NAME` (for Parquet) and `ON_ERROR = ABORT_STATEMENT`.

## Differences

- **The `PUT` and `GET` answers are snowmock's own.** It always says GCS, whatever cloud a real account is on, with a fixed token and no encryption key, and it has only the fields that the Python connector 5.4.0 reads. Only that connector is tested. Staged files are not encrypted, so `LIST` shows the size and MD5 of the gzip file the driver made.
- **Uploads are not authenticated,** like everything in snowmock, and a file is held in memory while it is uploaded and while it is loaded.
- **Only internal stages.** A stage with a `URL` is refused. `COPY INTO <location>`, queries over staged files (`SELECT $1 FROM @s`), and directory tables are not supported (`SNOWMOCK-0001`, #408). Array binds still never go through a `SYSTEM$BIND` stage (#91).
- **A transformation is only a choice of fields.** Each item is `$<n>` (CSV) or `$1:<name>` (Parquet), with an alias or not. A cast is accepted when it is to the target column's own type, where it changes nothing, and refused otherwise. Expressions, functions, `WHERE` and paths of several elements are refused. With a transformation the number of fields in a CSV record is not checked.
- **Parquet needs a mapping.** A Parquet file is loaded by a transformation or by `MATCH_BY_COLUMN_NAME`. Loading whole records into one `VARIANT` column is refused, and so are nested columns (lists, structs, maps), `USE_LOGICAL_TYPE = FALSE` and a `$1` without an element. A file with two columns that match one target column (`id` and `ID` without regard to case) is refused, and so is a value that doesn't fit the text form, such as a timestamp beyond the year 2262. JSON, Avro, ORC and XML files are refused.
- **`INFER_SCHEMA` has one form.** Only `SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => …, FILE_FORMAT => …))` with two strings or binds is known, for Parquet files that all have the same columns. A column list, a `WHERE`, the other arguments (`FILES`, `IGNORE_CASE`, `MAX_FILE_COUNT`, …), CSV and JSON files, and its use in `CREATE TABLE … USING TEMPLATE` are not supported. A column of only NULLs has no type in the file and is refused. The type names are from memory of Snowflake's output, not recorded.
- **A temporary stage outlives its session.** `TEMPORARY` is stored and has no effect ([generic objects](generic-objects.md)), so the stages that `write_pandas` creates stay, empty after its `PURGE = TRUE`.
- **Only CSV and Parquet, and only `ON_ERROR = ABORT_STATEMENT`.** Any other file type, `ON_ERROR` value, copy option (`VALIDATION_MODE`, `SIZE_LIMIT`, …) or file format option that is not listed above, or not at its default, fails with `SNOWMOCK-0001` instead of being ignored.
- **What the documentation leaves open is refused,** not guessed: a backslash in an unenclosed field while `ESCAPE_UNENCLOSED_FIELD` is the backslash, an enclosed field that is one of the `NULL_IF` strings, and a backslash escape in a string constant of these statements that isn't one of Snowflake's (`PATTERN = '.*\.csv'`; write `'.*[.]csv'`).
- **Conversion errors are the `INSERT`'s.** They have Snowflake's code for the cast (`100038`, …) and don't name the file, line and column, as a `COPY` on Snowflake does.
- **The load history never expires.** Snowflake keeps it for 64 days (#408). `TRUNCATE TABLE` empties it, as on Snowflake, so the same files load again afterwards; a `DELETE` of every row doesn't.
- **Files are found by the stage's name.** After `ALTER STAGE … RENAME TO` or `ALTER TABLE … RENAME TO` the stage is empty, and the old files stay in storage. Files of a dropped stage are never deleted (#408).
- **A stage's `COPY_OPTIONS` are not applied.** A `COPY` from a stage that has them is refused. A named file format keeps its values without quotes, so a one-character option whose value is the string `'NONE'` reads as none.
- **Nothing is serialised.** Two uploads of one file at once can both succeed, and two `COPY` statements at once can both load the same file.
- **A `GET` that finds no file** returns an empty result. What Snowflake answers then is not recorded.
- **Statement type ids** of `GET`, `PUT`, `LIST`, `REMOVE` and `COPY` (`0x7101`, `0x7102`, `0x7103`, `0x7104`, `0x3600`) are the JDBC driver's, not recorded.

## Not verified against Snowflake

Nothing in this note has been recorded from a real account yet. The list below is what to run there (#407). Each item says what snowmock does today, so that a recording shows at once whether it differs. Setup for all of them: `CREATE STAGE s; CREATE TABLE t (id NUMBER, name VARCHAR);` and a file `a.csv` with `1,one` and `2,two`.

Protocol (record the raw response, for example with the connector's debug log):

- [ ] The whole `data` of the answer to `PUT file:///tmp/a.csv @s`: every field, `stageInfo`, `encryptionMaterial`, and whether `src_locations` keeps `file://`, quotes or a Windows path. snowmock sends only what the connector needs.
- [ ] `statementTypeId` of `GET`, `PUT`, `LIST`, `REMOVE` and `COPY INTO t`. snowmock: `0x7101`, `0x7102`, `0x7103`, `0x7104`, `0x3600`.
- [ ] The whole `data` of the answer to `GET @s file:///tmp/out`: every field, the form of `src_locations` (snowmock: paths below the stage, such as `dir/a.csv.gz`) and `presignedUrls`.
- [ ] `cursor.rowcount` after `COPY INTO t FROM @s` and after `PUT`. With snowmock the connector reports 1 and -1.

`PUT`:

- [ ] `PUT file:///tmp/a.csv @no_such_stage`. snowmock: `002003` (`02000`), `Stage 'DB.SCHEMA.NO_SUCH_STAGE' does not exist or not authorized.`
- [ ] `PUT … @s PARALLEL = 0`, `OVERWRITE = maybe`, `SOURCE_COMPRESSION = rar`, `COLOR = red`. snowmock: `001008` for a bad value (a guess), `SNOWMOCK-0001` for an unknown option.
- [ ] `PUT … @s/dir` and `PUT … @s/dir/`: is the file `dir/a.csv.gz` both times? snowmock: yes.

`LIST`:

- [ ] The four values of `LIST @s` for one file: the form of `name` (snowmock: `s/a.csv.gz`, the stage's name in lower case), also for `CREATE STAGE "My Stage"`, `@~` and `@%t` (snowmock: the path alone); `size` and `md5` compared with the local gzip file (snowmock: equal, as nothing is encrypted); the format of `last_modified` (snowmock: `Fri, 25 Dec 2026 06:00:00 GMT`, the day with two digits).
- [ ] With `dir/b.csv.gz` and `dir2/c.csv.gz` staged: `LIST @s/dir`, `LIST @s/dir/`, `LIST @s/di`. snowmock: the path is a prefix of the file's path, so the first and third list both files.
- [ ] `LIST @s PATTERN = '.*b.*'`, `PATTERN = 'b[.]csv[.]gz'`, `LIST @s/dir/ PATTERN = 'b[.]csv[.]gz'`, `PATTERN = 's/dir/b[.]csv[.]gz'`: which string must the pattern match, and all of it? snowmock: all of what follows the location's path, so only the first and third find the file.
- [ ] `LIST @s PATTERN = '.*\.gz'`: is the backslash dropped from the string constant? snowmock refuses the statement.
- [ ] `LIST @s PATTERN = '('`. snowmock: `100048` (a guess).
- [ ] The order of the rows. snowmock: by name.

`GET` and `REMOVE`:

- [ ] `GET @s/nothing file:///tmp/out` when no file matches: an error, or a result without rows? snowmock: columns `file`, `size`, `status`, `message` and no rows.
- [ ] `GET @s file:///tmp/out` with `dir/a.csv.gz` staged: is the local file `out/a.csv.gz` or `out/dir/a.csv.gz`? With snowmock the connector writes `out/a.csv.gz`. And two staged files of one name in different directories.
- [ ] `GET @s/dir file:///tmp/out PATTERN = '.*[.]gz'`: the string the pattern must match (snowmock: as for `LIST`). The default `PARALLEL` (snowmock: 10) and its range (snowmock: 1 to 99).
- [ ] The columns and values of `REMOVE @s` (snowmock: `name` = `s/a.csv.gz`, `result` = `removed`), of a `REMOVE` that matches nothing (snowmock: no rows), and `REMOVE @no_such_stage` (snowmock: `002003`).
- [ ] After `COPY`, `REMOVE` and a `PUT` of the same file again: is it loaded again? snowmock: no, the load history is the table's.

`COPY INTO <table>` with a transformation, Parquet and `IDENTIFIER`:

- [ ] `COPY INTO t FROM (SELECT $2, $1 FROM @s)` for a CSV record with one field or with three: NULL for the missing field, and no error for the extra one? snowmock: yes to both, whatever `ERROR_ON_COLUMN_COUNT_MISMATCH` says.
- [ ] `COPY INTO t FROM (SELECT $1:"id", $1:"Name" FROM @s) FILE_FORMAT = (TYPE = PARQUET)`: an element the file doesn't have, and `$1:name` against a file column `Name`. snowmock: NULL for both, the name is matched with its case.
- [ ] A cast in a transformation to another type than the column's (`$1:"id"::VARCHAR` into a `NUMBER` column). snowmock refuses it.
- [ ] How Parquet values arrive in typed columns: `int64`, `double` (and NaN), `decimal(10,2)`, `date`, `timestamp[us]` with and without a zone into `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ` and `TIMESTAMP_TZ`, `binary` with `BINARY_AS_TEXT` true and false, and with `USE_LOGICAL_TYPE = FALSE`. snowmock: as the cast from the text forms above; a timestamp with a zone is its UTC instant; `USE_LOGICAL_TYPE = FALSE` is refused.
- [ ] `COPY INTO t FROM @s FILE_FORMAT = (TYPE = PARQUET) MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE` (and `CASE_SENSITIVE`) with a file column the table lacks and a table column the file lacks. snowmock: the first is not loaded, the second is NULL.
- [ ] The same without `MATCH_BY_COLUMN_NAME` into a table with several columns: the error. snowmock: `SNOWMOCK-0001`.
- [ ] A file that is not Parquet under `TYPE = PARQUET`: the error. snowmock: `SNOWMOCK-0001`.
- [ ] `IDENTIFIER(?)` with a bind that is not a name (`'t where 1 = 1'`), `IDENTIFIER($v)` with a session variable, and `IDENTIFIER('a' || 'b')`. snowmock: `001003` for the first and third, `SNOWMOCK-0001` for the second. A describe-only request for a statement with `IDENTIFIER(?)` and no binds fails with `002049`.
- [ ] The six columns of `SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s', FILE_FORMAT => 'pq'))` for a pandas frame with `int64`, `float64`, `str`, `bool`, `date`, `datetime64[ns]` with and without a zone, and `Decimal` columns: the text of `TYPE` and `EXPRESSION`, `NULLABLE`, the form of `FILENAMES` for two files, and where `ORDER_ID` starts. snowmock: `NUMBER(38, 0)`, `REAL`, `TEXT`, `BOOLEAN`, `DATE`, `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ`, `NUMBER(p, s)`; `$1:"name"::TYPE`; the file's own nullability; `s/a.parquet, s/b.parquet`; 0.
- [ ] `INFER_SCHEMA` over two files whose columns differ, and over no files. snowmock refuses the first and returns no rows for the second.
- [ ] After `write_pandas`, in the same session and in a new one: `SHOW STAGES`. snowmock: the temporary stage is listed in both.

`COPY INTO <table>`:

- [ ] Columns, types and values of `COPY INTO t FROM @s`. snowmock: `file` = `s/a.csv.gz`, `status` = `LOADED`, `rows_parsed`, `rows_loaded`, `error_limit` = 1, `errors_seen` = 0 and four NULLs.
- [ ] The same statement again. snowmock: one column `status`, `Copy executed with 0 files processed.`
- [ ] Load history: after `PUT … OVERWRITE = TRUE` of the same content, and of other content under the same name (snowmock: skipped, loaded); after `CREATE OR REPLACE TABLE t` and after `TRUNCATE TABLE t` (snowmock: loaded again); after `DELETE FROM t` (snowmock: skipped); with `FORCE = TRUE`.
- [ ] A record with too few fields. snowmock: `100080` (`22000`), `Number of columns in file (1) does not match that of the corresponding table (2), use file format option error_on_column_count_mismatch=false to ignore this error`, then `File 's/a.csv.gz', line 2, character 1`. The real message has more lines.
- [ ] A field that doesn't convert (`x,one` into `id`). snowmock: the `INSERT`'s `100038`, without file, line and column.
- [ ] With `FIELD_OPTIONALLY_ENCLOSED_BY = '"'`: `"a"b` (snowmock: `100065`, a guess), an enclosure that never ends (`100066`, a guess), `""` (snowmock: an empty string, not NULL), and `"NULL"` with `NULL_IF = ('NULL')` (snowmock refuses).
- [ ] Unenclosed fields `a\,b`, `a\nb`, `C:\tmp` and `\N` with the default format (snowmock refuses all but `\N`, which is NULL), and with `ESCAPE_UNENCLOSED_FIELD = NONE` (snowmock: loaded as they are).
- [ ] An empty line in the middle of a file, and an empty file. snowmock: a record of one empty field (so `100080` for a table with two columns); `LOADED` with 0 rows.
- [ ] How strings convert: `2026-12-25`, `25-Dec-2026`, `true`, `1`, ` 1 `, `1e3`, `1,000` into `DATE`, `BOOLEAN` and `NUMBER` columns, compared with `INSERT INTO t VALUES ('…')`. snowmock: the same as the `INSERT`.
- [ ] `COPY INTO t FROM @s/dir FILES = ('b.csv.gz')` without the `/` after `dir`. snowmock reads `dir/b.csv.gz`. And a file in `FILES` that isn't staged: snowmock fails with `091016` (a guess).
- [ ] `FILES` together with `PATTERN`, and `FORMAT_NAME` together with other format options. snowmock refuses both.
- [ ] A stage with `FILE_FORMAT = (SKIP_HEADER = 1)` and a `COPY` with `FILE_FORMAT = (FIELD_DELIMITER = '|')`: is the header still skipped? snowmock: no, the statement's format replaces the stage's.
- [ ] `COPY INTO t (id) FROM @s` into a table whose other column has a `DEFAULT`. snowmock: the default.
- [ ] A file that isn't gzip under `COMPRESSION = GZIP`. snowmock: `100134` (a guess).
- [ ] A describe-only request for a `COPY` (`cursor.describe`). snowmock: a `status` column and no load.

Stages:

- [ ] `ALTER STAGE s RENAME TO s2`, then `LIST @s2`; `DROP STAGE s`, `UNDROP STAGE s`, `LIST @s`; `ALTER TABLE t RENAME TO t2`, then `LIST @%t2`. snowmock: empty, the files, empty.

## Try it

```python
cur.execute("CREATE STAGE s")
cur.execute("CREATE TABLE people (id NUMBER, name VARCHAR)")
cur.execute("PUT file:///tmp/people.csv @s")     # ('people.csv', 'people.csv.gz', 14, 34, 'NONE', 'GZIP', 'UPLOADED', '')
cur.execute("LIST @s")                            # ('s/people.csv.gz', 34, '4926…', 'Fri, 25 Dec 2026 07:12:39 GMT')
cur.execute("COPY INTO people FROM @s")           # ('s/people.csv.gz', 'LOADED', 2, 2, 1, 0, None, None, None, None)
cur.execute("COPY INTO people FROM @s")           # ('Copy executed with 0 files processed.',)
cur.execute("GET @s file:///tmp/out")             # ('people.csv.gz', 34, 'DOWNLOADED', '')
cur.execute("REMOVE @s")                          # ('s/people.csv.gz', 'removed')
```
