# Stages, PUT, GET, LIST, REMOVE and COPY INTO (fidelity L2)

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
- **Queries over staged files.** A location can stand in a `FROM` like a table: `SELECT $1 FROM @s/path (FILE_FORMAT => 'f', PATTERN => '…') t`. A warehouse parses the files as for a `COPY`, each time the query runs. Such a table has no list of columns: a query names the fields it wants by number, and the `METADATA$` columns.
- **`COPY INTO <location>`.** The other direction: a warehouse computes the rows of a table or a query and writes them to files in a stage. Each thread of the warehouse writes files of its own, up to about `MAX_FILE_SIZE` each, and the numbers in a file's name (`data_0_0_0.csv.gz`) tell them apart. `PARTITION BY` gives each value of an expression a directory.

References: [PUT](https://docs.snowflake.com/en/sql-reference/sql/put), [GET](https://docs.snowflake.com/en/sql-reference/sql/get), [LIST](https://docs.snowflake.com/en/sql-reference/sql/list), [REMOVE](https://docs.snowflake.com/en/sql-reference/sql/remove), [COPY INTO \<table\>](https://docs.snowflake.com/en/sql-reference/sql/copy-into-table), [COPY INTO \<location\>](https://docs.snowflake.com/en/sql-reference/sql/copy-into-location), [CREATE FILE FORMAT](https://docs.snowflake.com/en/sql-reference/sql/create-file-format), [Choosing an internal stage](https://docs.snowflake.com/en/user-guide/data-load-local-file-system-create-stage), [Load metadata](https://docs.snowflake.com/en/user-guide/data-load-considerations-load#load-metadata), [Querying staged files](https://docs.snowflake.com/en/user-guide/querying-stage), [Metadata of staged files](https://docs.snowflake.com/en/user-guide/querying-metadata).

## How snowmock does it

The path of a file, from the driver to a table:

1. **`snowmock-sql`** (`stage.rs`) reads the six statements with a scanner of its own, because a `file://` path and a location such as `@db.schema.s/path` are not SQL tokens. It only reads syntax: a location, and after it `KEY = value` options in the order written.
2. **`snowmock-service`** (`stage_exec.rs`) resolves the location against the session and the catalog. A named stage is the generic `STAGE` object ([generic objects](generic-objects.md)), and it must exist. Each stage has a key in the stage store:

   | Stage | Key |
   | --- | --- |
   | `@s` | `named/<database>/<schema>/<name>/<created_on>` |
   | `@~` | `user/<user>` |
   | `@%t` | `table/<database>/<schema>/<table>/<created_on>` |

   The time of creation is part of the key, so a stage that is dropped and created again starts empty, unless the clock didn't move in between (a test's virtual clock).
3. **`PUT`** moves no bytes. Its answer says `command: UPLOAD`, the local path, the options, and a `stageInfo` that names snowmock itself as a Google Cloud Storage endpoint ([ADR 0011](../adr/0011-stage-uploads-as-gcs.md)): `locationType: GCS`, `endPoint: http://<host>/storage` and `location: <stage key>[/<path>]`.

   Python connectors before 5 and the JDBC driver put `https://` before that `endPoint`, so they get another answer (#480). `snowmock-server` (`client.rs`) knows them by the `User-Agent` of the request. Their answer has no token but a `presignedUrl`, the complete URL of one upload. The driver sends the `PUT` again for each file, with the file's name in the stage as the local path, and uploads the file to the URL of that answer. The answer to a `GET` has `presignedUrls`, one for each file.
4. **The driver** gzips the file and sends it to `PUT /storage/<stage key>/<path>/<file>`. Without `OVERWRITE = TRUE` it first asks with `HEAD` whether the file is there, and uploads with a header that makes the upload fail (412) if it is.
5. **`snowmock-server`** (`storage.rs`) has those two routes, and `GET` for downloads. They don't decompress the body, and they have no size limit.
6. **`snowmock-storage`** (`stage.rs`) keeps the bytes as they arrived under `stages/<key>` in the object store that also holds the partitions: files under `--data-dir`, otherwise memory. Next to each file, under `stage-meta/`, are its size, MD5, the time of the upload (from snowmock's clock) and the digest the driver sent.
7. **`LIST`** reads that metadata. A named stage's files are shown as `<stage name in lower case>/<path>`, the others as their path.
8. **`REMOVE`** deletes the selected files and their metadata, and returns `name` and `result` (`removed`) for each. A table's load history doesn't change.
9. **`GET`** selects files as `LIST` does and answers `command: DOWNLOAD` with their paths in the stage, the local directory and the same `stageInfo` as a `PUT`. The driver fetches each with `GET /storage/<stage key>/<path>`; for a large file it first asks for the size with `HEAD` and then fetches ranges (`Range: bytes=<first>-<last>`, answered with 206). When no file is selected there is nothing to transfer, and the answer is an ordinary result with the columns `file`, `size`, `status`, `message` and no rows.
10. **`COPY INTO <table>`**:
   - selects the files: those whose path starts with the location's path, or the `FILES`, or those that the `PATTERN` matches. A pattern has to match the file's whole path: `stages/<id>/<path>` for a named stage, as in Snowflake's bucket, and `<path>` for the others. A name in `FILES` is put right behind the location's path, so the location needs its `/`; with `FILES`, a `PATTERN` is ignored;
   - drops the ones the table's load history has, unless `FORCE = TRUE`. The history is in the catalog (`MetadataStore::loads`), and like the table's partitions it goes with a dropped or replaced table and follows a renamed one. It knows a file by its stage (not by the stage's name), its path, its MD5 and the time of its upload, so a file that is staged again is loaded again; `TRUNCATE TABLE` empties it;
   - reads every remaining file in **`snowmock-exec`** (`load.rs`): gzip if the file starts with gzip's magic bytes, then CSV or JSON by the file format's options. The values of a JSON file are its records, with white space, a comma or nothing between them; with `STRIP_OUTER_ARRAY` the elements of an array are. A Parquet file is decoded in `snowmock-storage`, which owns the Parquet library. Where a whole record, a path into one or a semi-structured column is wanted, `load/records.rs` makes `VARIANT` values of it, with only the keys that the statement reads when it reads `$1` only by paths (`$1:a.b`, `$1['a']`); otherwise each value of a column that is loaded becomes the text that a cast from a string reads (`2026-12-25`, `2026-12-25 06:07:08.123456000`, with ` +00:00` for a timestamp with a zone, `12.50`, `true`, hexadecimal for bytes);
   - maps the records to the target columns: a CSV record's fields in order; with a transformation (`FROM (SELECT $2, $1 FROM @s)`, `SELECT $1:"name" FROM @s` for Parquet), one field or element for each column; with `MATCH_BY_COLUMN_NAME` (Parquet, JSON, CSV with `PARSE_HEADER`), the element of the column's name. Without either, a JSON record goes whole into the one `VARIANT`, `OBJECT` or `ARRAY` column, and a Parquet record into the one `VARIANT` column. A field or element that a record doesn't have is NULL;
   - inserts all records with one bulk `INSERT` of text values, the same one a driver sends with array binds. So a field is converted by the cast an inserted string gets ([casts](casts.md)), a column that isn't named gets its default, and nothing is written if any record fails;
   - does that by a query instead when a value has to be computed: for JSON files, for Parquet records as values, for a CSV field that goes to a semi-structured column (`PARSE_JSON` of it), and for a transformation with expressions. The records become a table in memory that lives as long as the statement (`snowmock-exec`, `held.rs`), with a column `$1`, `$2`, … for each field that is read, and the `METADATA$` columns; the `COPY` is then an `INSERT … SELECT <items> FROM` that table, each item cast to its column's type;
   - records the files in the load history, removes them with `PURGE = TRUE`, and returns one row for each file.
11. **`COPY INTO <location>`** (`unload.rs` in each of the crates `sql`, `service`, `exec` and `storage`):
   - The statement's query is an ordinary query of the engine; a table is `SELECT *` from it. With `PARTITION BY`, the query goes into a `WITH`, and the partition is one more column over it: `WITH q AS (<query>) SELECT *, (<expr>) FROM q`.
   - Before the query runs, the stage is searched for files that are in the way, unless `OVERWRITE = TRUE` or the names have the query's id in them. With `SINGLE = TRUE` that is the one file of the name, otherwise every file whose path starts with the location's path (with `data` after a `/`).
   - `snowmock-exec` turns the rows into the bytes of one or more files. A CSV or JSON file is full once it has `MAX_FILE_SIZE` bytes, measured after compression as far as the compressor has given them out; a Parquet file is checked after every 4,096 rows.
   - The files get their names and go to the stage store together, after the last one is written. When one can't be stored, those before it are removed again (a file that `OVERWRITE` replaced is lost then). Bytes and metadata are written one after the other, so a disk that fills up in between can leave a file's new bytes with its old size and MD5, or unlisted. The files are in the same place as uploaded ones.

    | Statement | File |
    | --- | --- |
    | `@s/dir/` | `dir/data_0_0_0.csv.gz` |
    | `@s/dir/p` | `dir/p_0_0_0.csv.gz` |
    | `@s/dir/p.csv` with `SINGLE = TRUE` | `dir/p.csv` |
    | `@s/p` with `INCLUDE_QUERY_ID = TRUE` | `p/data_<query id>_0_0_0.csv.gz` |
    | `@s/p PARTITION BY (x)` | `p/<x>/data_<query id>_0_<n>_0.csv.gz`, `<n>` counting the partitions |

    The last number counts the files that `MAX_FILE_SIZE` makes. The end is `.csv` or `.json` or the `FILE_EXTENSION` in lower case, then `.gz`; for Parquet `.snappy.parquet` or `.parquet`.

**A query over staged files** (`SELECT $1 FROM @s`) takes the same way as an `INFORMATION_SCHEMA` view: its rows are computed for the statement, and the engine reads them as a table.

1. `snowmock-sql` (`stage/source.rs`) replaces each location that stands where a table can, with its arguments, by a quoted table name that holds their text. It does so before the parser reads the statement, because a path isn't made of SQL tokens: `@s/a--b` has no comment in it. A location in a string constant, a comment or a call is left alone. Because it is a table name, it works in every query, also in one inside an `INSERT`, `MERGE`, `UPDATE` or `DELETE`.
2. When the statement is prepared, `snowmock-sql` (`staged.rs`) finds out which source each `$n` and `METADATA$` name reads, by the rules under **Recorded** below, and writes out each `*`.
3. `snowmock-service` (`stage_exec/query.rs`) reads the files with the functions of `COPY`. It keeps the fields and `METADATA$` columns that the query names, and one row for each record in any case, in a table in memory that lives as long as the statement. `$n` is `VARCHAR` for CSV and `VARIANT` for JSON and Parquet.

A name can be given as `IDENTIFIER('db.schema.t')` or `IDENTIFIER(?)` in any statement, not only these: `snowmock-sql` (`identifier_fn.rs`) replaces the call by the quoted name before the statement is compiled, and reads the string as an object name, so nothing else can come out of a bind. A `?` can also stand for the value of an option (`ON_ERROR = ?`). This is what the Python connector's `write_pandas` sends: a temporary stage named by a bind, `PUT` of Parquet files (by 4.x with the location as a bind, `PUT 'file://...' ?`), and a `COPY` with `$1:"column"` for each column.

`SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => '@s/path', FILE_FORMAT => 'name'))` lists the columns of the Parquet files at a location: the name, the type the column is read as (`NUMBER(38, 0)` for integers, `REAL` for floating point, `NUMBER(p, s)` for decimals, `TEXT`, `BINARY` (bytes are `TEXT` unless the file format says `BINARY_AS_TEXT = FALSE`), `BOOLEAN`, `DATE`, `TIME`, `TIMESTAMP_NTZ`, and `TIMESTAMP_LTZ` for a timestamp with a zone), whether it can be NULL, the expression that reads it (`$1:name::TYPE`, the name unquoted), the files, and its position. `write_pandas` asks this when it creates the table itself (`auto_create_table`, `overwrite`), then creates the table with those types and casts to them in its `COPY`.

Parquet file format options that are read: `TYPE = PARQUET`, `BINARY_AS_TEXT`, `USE_LOGICAL_TYPE`, `USE_VECTORIZED_SCANNER`, and `COMPRESSION` (`AUTO`, `SNAPPY`, `NONE`; the file says itself how it is compressed). CSV file format options that are read: `TYPE = CSV`, `COMPRESSION` (`AUTO`, `GZIP`, `NONE`), `FIELD_DELIMITER` (one character), `SKIP_HEADER`, `FIELD_OPTIONALLY_ENCLOSED_BY`, `NULL_IF`, `EMPTY_FIELD_AS_NULL`, `SKIP_BLANK_LINES`, `TRIM_SPACE`, `PARSE_HEADER`, `ERROR_ON_COLUMN_COUNT_MISMATCH` and `ESCAPE_UNENCLOSED_FIELD` (`NONE` or the backslash). JSON file format options that are read: `TYPE = JSON`, `COMPRESSION`, `STRIP_OUTER_ARRAY`, `STRIP_NULL_VALUES` and `ALLOW_DUPLICATE`. Copy options: `FILES`, `PATTERN`, `FILE_FORMAT`, `FORCE`, `PURGE`, `MATCH_BY_COLUMN_NAME`, `ON_ERROR` and `VALIDATION_MODE`.

With `ON_ERROR` other than `ABORT_STATEMENT`, and with `VALIDATION_MODE`, each file is checked before anything is written (`stage_exec/on_error.rs`). `load::csv_all` and `load::json_all` go on after a record that they can't read. Texts that go to their columns as they are, from CSV files and columns of Parquet files, are converted by `snowmock_exec::refused` with the code that stores them. For JSON files, Parquet records as values and computed values `Engine::refused_values` plans the `INSERT` once and computes its expressions. Both take a column's rows at once and find those that fail by halves, so that a good file costs one more conversion. The records that are left are then inserted as without errors.

Options of `COPY INTO <location>`: `FILE_FORMAT`, `HEADER`, `SINGLE`, `OVERWRITE`, `DETAILED_OUTPUT`, `MAX_FILE_SIZE` and `INCLUDE_QUERY_ID`. In the file format, for CSV the options that are read when loading, and `ESCAPE`, any character for `ESCAPE_UNENCLOSED_FIELD`, and `FILE_EXTENSION`; for JSON `COMPRESSION` and `FILE_EXTENSION`; for Parquet `COMPRESSION` (`AUTO`, `SNAPPY`, `NONE`) and `SNAPPY_COMPRESSION`. `COMPRESSION` is `AUTO` (gzip), `GZIP` or `NONE` for CSV and JSON. An option that only loading has a use for, such as `SKIP_HEADER`, changes nothing.

## Differences

- **The `PUT` and `GET` answers are snowmock's own.** It always says GCS, whatever cloud a real account is on, with a fixed token and no encryption key, and it has only the fields that the Python connector reads. Only that connector (5.4.0 and 4.8.1) and the JDBC driver (4.4.2 in CI, 3.28.0 by hand) are tested.
- **`PUT` of a file that is already staged, with JDBC or a Python connector before 5.** Without `OVERWRITE = TRUE` the staged file stays, but the driver reports `UPLOADED`, not `SKIPPED`: with a `presignedUrl` it doesn't ask whether the file is there. The Python cursor's own `_force_put_overwrite` argument has no effect, because the statement doesn't show it.
- **Uploads by the 4.x connector's own `_upload`**, which `write_pandas` uses. It doesn't send the `PUT` again for each file, so every file goes to the URL of the first answer. `write_pandas` works, because it makes one `PUT` for each chunk, but not with `bulk_upload_chunks=True`, whose `PUT` has a pattern: it fails with a 404 that names the reason, where one URL would keep one chunk of many. A file that `_upload` compresses itself is staged without `.gz` at the end of its name. Both work with 5.4.0.
- **`PUT` statements that JDBC or a Python connector before 5 can't send again for each file.** They replace the local path in the statement's text by the file's name in the stage, and that goes wrong for some statements that work with Python 5.4.0:
  - After a `--` comment the Python connector doesn't send the `PUT` again. A pattern fails with the 404 above, and a file that it compresses is staged without `.gz` at the end of its name.
  - A local path that is also in the stage's path is replaced there too: `PUT file://sales.csv @s/sales.csv` stages `sales.csv.gz/sales.csv.gz`.
  - A pattern without quotes that matches a name with a space, a name with a `'`, and a location given as a bind (`PUT file:///x/a.csv ?`) make the second statement fail. So does JDBC's `uploadStream` with a space in the name. JDBC reports the syntax error; the Python connector ignores it, tries a wrong address for about half a minute and reports a connection error.
  - A file whose own name has a `*` or a `?` fails with the 404 above, whose reason JDBC doesn't show. A relative pattern with only `[...]`, after a `--` comment or in `_upload`, isn't recognised as one and stages one file of many.
- **Backslashes in a quoted local path** are kept as written. The JDBC driver reads `\\` as one and refuses an answer that has two, so `PUT 'file://C:\\temp\\x.csv' @s` fails with it; single ones work.
- **A `PUT` with its location as a bind** works from every client. Only the Python connector 4.x is known to send one, marked as internal; whether Snowflake takes one from a user isn't recorded.
- **Staged files are not encrypted**, so `LIST` shows the size and MD5 of the file as it was sent. On Snowflake they are those of the encrypted file: the size is rounded up to 16 bytes.
- **Uploads are not authenticated,** like everything in snowmock, and a file is held in memory while it is uploaded and while it is loaded.
- **Only internal stages.** A stage with a `URL` is refused. Directory tables are not supported (`SNOWMOCK-0001`, #408). Array binds still never go through a `SYSTEM$BIND` stage (#91).
- **Transformations.** An item can be any expression over `$1`, `$2`, …, `METADATA$FILENAME`, `METADATA$FILE_ROW_NUMBER`, `METADATA$FILE_LAST_MODIFIED` and `METADATA$START_SCAN_TIME`; `METADATA$FILE_CONTENT_KEY` doesn't exist here. Snowflake allows only some functions for CSV files: `UPPER($1)` and `$1 + 1` fail there with `002300` (recorded 2026-12-25), and work here. `SELECT DISTINCT` is refused here; Snowflake accepts it and changes nothing. With a transformation the number of fields in a CSV record is not checked.
- **Queries over staged files.** These are refused (`SNOWMOCK-0001`): a `PATTERN` or `FILE_FORMAT` that is a variable, a bind or a number, or is given twice (`PATTERN => 5` returned rows on Snowflake, by a rule that isn't clear; `'a' || 'b'` is `002018`); `NATURAL JOIN` with a location; a `*` with `EXCLUDE`, `RENAME` or the like, or beside a join with `USING`; a location as the direct source of a `MERGE`, `UPDATE` or `DELETE` (`MERGE INTO t USING @s`, which Snowflake runs; `USING (SELECT $1 AS a FROM @s) x` works, but its columns have to be read by name there, not as `x.$1`); a field of an outer source whose name an inner source has too; and `$1` without a table's name beside a source whose columns snowmock can't list, such as `(SELECT * …)`. `$n` reads the n-th column of an ordinary table only in a query that also reads staged files, and `ORDER BY $n` fails when the column it means has the same name as another one of the result. All selected files are read, also for a `LIMIT 1`. An error position after a location counts three characters more than were written. The message for a missing stage or file format leaves out the sentence about the role's privileges. `JOIN … USING ($1)` is a syntax error here (`001003`), and `002004` on Snowflake.
- **JSON errors.** The place of text that isn't JSON is Snowflake's, but the file's name is its path in the stage, where Snowflake puts `stages/<id>/` before it. With `ABORT_STATEMENT`, an error in the value of an expression over a CSV file has no place here. JSON in a CSV field that is an array and goes to an `OBJECT` column fails here with `100071`; Snowflake stored it (recorded 2026-12-25).
- **Parquet records as values.** `$1`, a path into it, and what a `VARIANT`, `OBJECT` or `ARRAY` column gets follow the recorded rules below, with these differences:
  - A date, a timestamp and bytes are strings, because a `VARIANT` can't hold them here (#426): `TYPEOF` says `VARCHAR`. A timestamp's text has all its digits (`2026-12-25 06:07:08.123456`), where Snowflake prints it with the session's output format.
  - Refused (`SNOWMOCK-0001`): a timestamp in UTC with `USE_LOGICAL_TYPE = TRUE`, which is a `TIMESTAMP_LTZ`; `USE_VECTORIZED_SCANNER = TRUE` for `$1`, for a path deeper than a column and for a nested column, because it gives other values (a key for each NULL, a map as an object of its keys); and a whole record into an `OBJECT` or `ARRAY` column, which is an internal error on Snowflake.
- **Parquet columns as text.** A `$1:<name>` that goes to a column which isn't semi-structured, without a cast or with one to the column's type, and `MATCH_BY_COLUMN_NAME` for such a column, don't make a value first. This is what `write_pandas` sends.
  - A timestamp arrives as the time it is, as with `USE_LOGICAL_TYPE = TRUE`. By default Snowflake loads the file's number for one that isn't in UTC, so `ts_us` came out as a date in the year 56983988 (recorded 2026-12-25). `USE_LOGICAL_TYPE = FALSE` is refused here.
  - A nested column can't go to such a column (`$1:list` into a `VARCHAR`); `TO_JSON($1:list)` can.
  - A file with two columns that match one target column (`id` and `ID` without regard to case) is refused, and so is a value that doesn't fit the text form, such as a timestamp beyond the year 2262. Avro, ORC and XML files are refused.
- **Recorded on 2026-12-25 and not done yet:**
  - `FORMAT_NAME` together with other options is refused. On Snowflake the options that are written win over the named format's, in either order; an option that the type doesn't have is `002135` (`42601`).
  - A file that is one line feed has no record there and one here. A blank first line is `100080` there when the table has more columns, placed on line 2, and `100068` here. Any other blank line is the same record in both.
  - `PATTERN` and `FILE_FORMAT` of a staged location, and `IDENTIFIER`, take a session variable there, and the first two also a `?`.
- **Parquet timestamps in typed columns.** snowmock keeps the instant of a timestamp in UTC, and gives a `TIMESTAMP_NTZ` its time in UTC. On Snowflake (recorded 2026-12-25) `06:07:08Z` becomes `06:07:08` in the session's zone by default, for a `TIMESTAMP_LTZ` and a `TIMESTAMP_TZ` alike; with `USE_LOGICAL_TYPE = TRUE` it is the instant, and a `TIMESTAMP_NTZ` gets its time in the session's zone. It stays like this here because the data frames of `write_pandas` would come back changed.
- **`INFER_SCHEMA` has two forms.** Only `SELECT * FROM TABLE(INFER_SCHEMA(LOCATION => …, FILE_FORMAT => …))` with two strings or binds is known, and the same with `COLUMN_NAME, TYPE` for the `*`, which `write_pandas` of the Python connector 4.x sends, for Parquet files whose columns of one name have one type. Another column list, a `WHERE`, the other arguments (`FILES`, `IGNORE_CASE`, `MAX_FILE_COUNT`, …), CSV and JSON files, and its use in `CREATE TABLE … USING TEMPLATE` are not supported. A column of only NULLs has no type in the file and is refused. Recorded on 2026-12-25 and different here: bytes are listed as `BINARY` by default (here `TEXT`), a timestamp in UTC as `TIMESTAMP_NTZ` (here `TIMESTAMP_LTZ`), and a time or timestamp with only the newer logical type as `NUMBER(38, 0)` (here `TIME` or `TIMESTAMP_NTZ`).
- **A temporary stage outlives its session.** `TEMPORARY` is stored and has no effect ([generic objects](generic-objects.md)), so the stages that `write_pandas` creates stay, empty after its `PURGE = TRUE`.
- **An unload has one thread.** Where Snowflake's file names count threads (`_03_6_0` with `PARTITION BY`), the first number is always 0 and the second is 0 or the partition's number, so that a `GET` of several partitions into one directory doesn't overwrite a file; Snowflake can give files of two partitions one name (recorded). And all rows of a partition are in one file until it is full. So the files are split elsewhere than on Snowflake, and with gzip or Parquet, whose output is not Snowflake's byte for byte, `output_bytes` can differ. The query's result is held in memory. With `PARTITION BY`, an `ORDER BY` in the query is not kept. A query that the engine can't run fails here as anywhere, and one without a table always goes to the engine, so `COPY INTO @s FROM (SELECT CURRENT_USER())` is `002140`.
- **Unloading refuses** (`SNOWMOCK-0001`) the compressions other than gzip and Snappy, `VALIDATION_MODE`, a `RECORD_DELIMITER` other than a line feed, delimiters of several characters, formats for dates, times and binary values, and a path with an empty, `.` or `..` part, which Snowflake writes as it is (`@s//w`, or a partition value that ends with `/`). A `DATE_OUTPUT_FORMAT`, `TIME_OUTPUT_FORMAT` or `TIMESTAMP_…_OUTPUT_FORMAT` that the session has set changes CSV files on Snowflake (recorded); here the statement is refused when it has a column that this concerns. `PARTITION BY` over a query that has two columns of one name fails; Snowflake runs it.
- **A file and a directory of one name** can't both be in a stage with `--data-dir`: after `COPY INTO @s/x … SINGLE = TRUE`, `COPY INTO @s/x/` fails with an internal error (#455). On Snowflake, and here in memory, both are there.
- **A file format with two values for one option**, or with both `COMPRESSION` and `SNAPPY_COMPRESSION`, is refused in an unload; what Snowflake does isn't recorded.
- **`PARTITION BY (NULL)`** without a type fails on Snowflake (`002329`, `Partitioning expression needs to be a string, found data type 'NULL'`); here it is a partition like any NULL.
- **A header that can't be read**, because an enclosure in it doesn't end, ends a statement with `ABORT_STATEMENT` (`100014`). Snowflake gives a row `LOAD_FAILED` with an empty `first_error` then too (recorded 2026-12-25).
- **`PARSE_HEADER` in `INFER_SCHEMA`** isn't supported, as no CSV file is.
- **`VALIDATION_MODE` is for CSV files only** (`SNOWMOCK-0001` for JSON and Parquet files), and `ON_ERROR` other than `ABORT_STATEMENT` is refused with an aggregate or a window function in the transformation.
  - A transformation is computed twice, once to look for errors, so that a sequence or `RANDOM()` in it gives other values than those that were checked.
  - The error of a text that isn't JSON in an expression (`PARSE_JSON($2)`) says what is wrong with it and where; Snowflake's repeats the text (`Error parsing JSON: zz`).
  - A value of a Parquet file is shown with quotes in an error unless it looks like a number.
  - With `RETURN_<n>_ROWS` the first `n` rows have to be good, in the order of the files' names. Snowflake takes the files in any order.
  - A missing file is named by its stage in `VALIDATION_MODE`; Snowflake gives its address in the bucket.
  - A value of a CSV file that isn't an object and goes to an `OBJECT` column still ends the statement, unless the transformation has a computed item: then it is a bad value.
  - A `NOT NULL` column that the statement doesn't name and whose default is NULL still ends the statement, with `100072` and no place.
- **A JSON or `VARIANT` value that snowmock can't convert ends the statement** with `SNOWMOCK-0001` whatever `ON_ERROR` is, such as the number 99999999999999999 for a `TIMESTAMP_NTZ` column, which Snowflake loads (recorded 2026-12-25): it is no error of the file. So do bytes of a Parquet file that aren't UTF-8 where text is asked for (`100146`); what Snowflake does with `ON_ERROR = CONTINUE` then isn't recorded.
- **Only CSV, JSON and Parquet.** Any other file type, copy option (`SIZE_LIMIT`, `ENFORCE_LENGTH`, …) or file format option that is not listed above, or not at its default, fails with `SNOWMOCK-0001` instead of being ignored.
- **String constants** in these statements have Snowflake's escape sequences (recorded), so a backslash before any other character is dropped: `PATTERN = '.*\.csv'` is the pattern `.*.csv`.
- **Which error comes first.** Errors have Snowflake's code, message, file, line, character and column. Snowflake stops at the first bad record; snowmock reads all files before it converts any value, so a record that can't be split is reported before a value that doesn't convert, wherever they are. A value is found again by its text, so for an unusual conversion error the place can be missing.
- **The load history never expires.** Snowflake keeps it for 64 days (#408). `TRUNCATE TABLE` empties it, as on Snowflake, so the same files load again afterwards; a `DELETE` of every row doesn't.
- **Dropped stages.** Files of a dropped stage are never deleted, and `UNDROP STAGE` brings an internal stage back with them. On Snowflake it failed with `090025` (`02000`), `Stage SH2 did not exist or was purged.` (#408)
- **A stage's `COPY_OPTIONS` are not applied.** A `COPY` from a stage that has them is refused. A named file format keeps its values without quotes, so a one-character option whose value is the string `'NONE'` reads as none.
- **Nothing is serialised.** Two uploads of one file at once can both succeed, and two `COPY` statements at once can both load the same file.
- **A `GET` that finds no file** returns an empty result. What Snowflake answers then is not recorded.
- **Statement type ids** of `GET`, `PUT`, `LIST`, `REMOVE`, `COPY INTO <table>` and `COPY INTO <location>` (`0x7101`, `0x7102`, `0x7103`, `0x7104`, `0x3600`, `0x3700`) are the JDBC driver's, not recorded.

## Recorded on Snowflake

Run on 2026-12-25 against Snowflake 10.44 (AWS), with files written by `COPY INTO @stage FROM (SELECT …)`, as nothing could be `PUT`. snowmock answers the same unless **Differences** says otherwise. The tests in `stage_exec.rs` that say "recorded" hold the exact texts.

- **`LIST`**: `name` is the stage's name in lower case and the path, also for `"My Stage"` (`my stage/x.csv`), and the path alone for `@~` and `@%t`. `size` is `NUMBER(38,0)`, the rest are texts; `last_modified` is `Fri, 25 Dec 2026 18:32:08 GMT`; rows are ordered by name. The location is a prefix: `@s/di` finds `dir/b.csv` and `dir2/c.csv.gz`.
- **`PATTERN`** has to match all of `stages/<id>/dir/b.csv` for a named stage. `dir/b[.]csv`, `s/dir/b[.]csv` and, with `@s/dir/`, `b[.]csv` find nothing; `.*/dir/b[.]csv` and `[^/]*/[^/]*/dir/b[.]csv` do. For `@%t` and `@~`, `in/t[.]csv` matches. `COPY` behaves the same. An invalid pattern is `002042` (`42601`).
- **`REMOVE`** returns `name` and `result` (`removed`), and no rows when nothing matches.
- **`COPY` result**: the ten columns, `LOADED`, `error_limit` 1 and `errors_seen` 0, then NULLs; one column `status` when there is nothing to do.
- **Load history**: skipped after a first load and after `DELETE`; loaded again after `TRUNCATE TABLE`, `CREATE OR REPLACE TABLE`, and after the file was removed and written again with the same content. It survives `ALTER TABLE … RENAME` and `ALTER STAGE … RENAME`.
- **Renaming** a stage or a table keeps the files of the stage or the table's stage.
- **`FILES`**: `@s/dir` with `b.csv` looks for `dirb.csv` (`091016`). A `PATTERN` beside it is ignored. A file named twice is loaded once; its second row is `LOAD_SKIPPED` with `File was loaded before.`
- **Errors**: a wrong number of fields, see below; `100080` is placed on the next line unless the file ends; `100065` or, in the last column, `100066` after an enclosure; an open enclosure `100014`; NULL in a `NOT NULL` column `100072`; a string that is too long `100074` (`54000`); a file that isn't gzip `100079`; a missing table `001757` (`42601`).
- **`ON_ERROR`** (2026-12-25; `scripts/record/cases/round2/50_copy_on_error.sql` has the same files and statements in a form that can be run again).
  - A file fails when it has as many errors as its `error_limit`: the number of its records with `CONTINUE`, 1 with `SKIP_FILE`, `n` with `SKIP_FILE_n`, and with `'SKIP_FILE_n%'` that part of its records, rounded down and at least 1. `SKIP_FILE_0` fails every file, also a good one. A record with several bad fields is one error.
  - The status is `LOADED`, `PARTIALLY_LOADED` or, when it has errors and no row is loaded, `LOAD_FAILED`. `rows_parsed` is always the whole file's.
  - `LOADED` and `PARTIALLY_LOADED` files are in the load history, `LOAD_FAILED` ones aren't: the next `COPY` tries them again. `PURGE` deletes the same files.
  - A file in `FILES` that was loaded before gets a row `LOAD_SKIPPED`, whatever `ON_ERROR` is. One that isn't staged is a row `LOAD_FAILED`, and with `ABORT_STATEMENT` the error `091016`.
  - A `NOT NULL` column without a default that the statement doesn't name makes every record an error, whose column is the first one that is named.
  - Another value is `001008`, also `'SKIP_FILE_101%'`; `SKIP_FILE_10%` without quotes is a syntax error.
  - *JSON and Parquet files*: a value that doesn't convert is `Failed to cast variant value "x" to FIXED`, with the record's number as the line and no character or column. A file that is no Parquet file has failed, with no rows parsed.
  - *Broken JSON* (`json_recorded.rs` has the files that this comes from) is one error, with its place and the column's bare name, or `$1` with a transformation. Snowflake then leaves out everything up to where the brackets that the broken value has opened are closed, and says nothing about other errors in there: with `{"a":1,"a":2}` the next value comes behind the `}`, and when a bracket stays open the rest of the file is lost. A closing bracket closes back to its nearest opening one, or everything if it has none. A colon outside of everything counts as an opening `{`. After a character that is in no token (`&`), and after a sign without a number, the next token is lost too.
- **Values of a JSON file** (2026-12-25): a comma without a value before it is a `null` (`1,,2` is three records, `,` one). With `STRIP_OUTER_ARRAY` the elements of an array need no commas, and its `]` can be missing. What comes right behind the `]` is one error (`garbage after outer ]`, or `misplaced [`, `{` or comma), also for another array; what follows is read as at the start of the file.
- **A wrong number of fields** is `100080` in every record when the *first* record of the file has one. When the first is right, a record with fewer is `100068` at its end, and one with more `100016` (`Field delimiter ',' found while expecting record delimiter '\n'`) at the delimiter. With a column list, as with a transformation, any number is right: a field that is missing is NULL.
- **`PARSE_HEADER = TRUE`** (2026-12-25, `stage_exec/header.rs`) is for `MATCH_BY_COLUMN_NAME` only (`002005`), and not beside `SKIP_HEADER` (`002350`) or `VALIDATION_MODE` (`002353`).
  - A column takes the field of its very name, or else, with `CASE_INSENSITIVE`, one that differs in case. One without a field is NULL, whatever its default is. `a,A` is a header, `a,a` and an empty name aren't (`100332`). Spaces belong to a name unless `TRIM_SPACE` is on.
  - With `ERROR_ON_COLUMN_COUNT_MISMATCH`, the default, the header must have as many names as the table has columns (`100080` in each record otherwise), and each record as many fields as the header (`100068`, `100016`). Without it, a record with another number than the header's is `100332`.
  - With `ON_ERROR` other than `ABORT_STATEMENT`, a wrong header fails its file alone.
- **`TRIM_SPACE = TRUE`** (2026-12-25) takes spaces and tabs from both ends of a field, but not those in the enclosing character. `NULL_IF` and `EMPTY_FIELD_AS_NULL` see what is left, and so does `SKIP_BLANK_LINES`: a line of spaces is blank.
- **`VALIDATION_MODE`** (2026-12-25) loads nothing. `RETURN_ERRORS` has a row for each bad value, but not for a string that is too long beside another bad value, and leaves out files that were loaded before; `RETURN_ALL_ERRORS` includes them. `BYTE_OFFSET` is that of the error's place, and `REJECTED_RECORD` has its line end. `RETURN_<n>_ROWS` gives rows of the table's columns, or the first error, without the advice about `ON_ERROR`. With a transformation it is `002352`, and with a column list `002302`. A missing file is a row with the code 100112, or that error with `RETURN_<n>_ROWS`.
- **CSV values**: with the default format `a\,b` is `a,b`, `x\\y` is `x\y`, `\N` is NULL, and a backslash before anything else is kept (`C:\tm`). In the enclosing character, an empty field is an empty string, and a `NULL_IF` string is NULL. `NULL_IF` is compared with the text that the escapes stand for, so `\\N` is NULL too, and a backslash before a line feed makes it part of the value. `SKIP_BLANK_LINES = TRUE` counts a blank line in `rows_parsed`.
- **File formats**: the statement's `FILE_FORMAT` replaces the stage's; a stage's `SKIP_HEADER = 1` doesn't apply then.
- **Transformations**: an error in an enclosure names the field (`"T"["$2":2]`), not the target column; the last field is the highest `$n` in the statement. `$5` of a record with two fields is NULL. A cast to another type than the column's is allowed.
- **`MATCH_BY_COLUMN_NAME`** beside a column list or a transformation is `002171` (`0A000`), also when a column doesn't exist or no file matches; for CSV files without `PARSE_HEADER = TRUE` it is `002170`, unless there is a transformation. The value `NONE` is allowed everywhere (2026-12-25).
- **Numbers in a transformation**: one that is out of range for its column is `100046` (`22003`), without a place; a text is `100039`, with one (2026-12-25).
- **Parquet**: `MATCH_BY_COLUMN_NAME` ignores file columns the table lacks and leaves table columns the file lacks NULL. `$1:name` doesn't find `Name`. Without a mapping, a table with several columns is `002019` (`0A000`), and a file that isn't Parquet is `100152`.
- **Expressions** (2026-12-25): text for a `VARIANT`, `OBJECT` or `ARRAY` column is read as JSON, whether it is a field, a constant or `$1:a::VARCHAR` of a JSON file; `$1::VARIANT` and `TO_VARIANT($1)` keep it a string. An aggregate loads one row, while `rows_loaded` counts the file's records. The highest field is `$4096`; `$4097` is `001431`. `TOP` is `002355`, and `LIMIT` a syntax error.
- **Parquet records as values** (2026-12-25; files that pyarrow wrote in a Python procedure, because `COPY INTO @s` writes an `OBJECT` or `ARRAY` as a string and a structured type as bytes):
  - A record is an object with its keys sorted. NULL leaves its key out. An object without keys is JSON `null` as the value of a key (also an empty map) and as the whole record, and `{}` in an array. NULL in an array is `null`.
  - A map is `{"key_value":[{"key":"k","value":1}]}`.
  - Integers and decimals are exact, without trailing zeros; `FLOAT` and `DOUBLE` are doubles, a 32-bit one with its widened digits (`1.000000014901161e-01`). A date is a `DATE`. Bytes are text; with `BINARY_AS_TEXT = FALSE` they are a `BINARY`, shown in upper-case hexadecimal, and bytes that aren't UTF-8 are `100146` (`22000`) otherwise.
  - A `TIME` or `TIMESTAMP` that has only the newer logical type (not in UTC, or in nanoseconds) is the file's integer by default, and a `TIME` or `TIMESTAMP_NTZ` with `USE_LOGICAL_TYPE = TRUE`. A timestamp in UTC is a `TIMESTAMP_NTZ` by default, and a `TIMESTAMP_LTZ` with it.
  - A column that can't be read, such as bytes that aren't UTF-8, fails every statement that reads a value of the file, also of another column. (Here only the columns that are read by a path count.)
  - With `USE_VECTORIZED_SCANNER = TRUE`, `MATCH_BY_COLUMN_NAME` gives a `VARIANT` column JSON `null` for NULL; `$1:<name>` gives NULL.
  - `USE_VECTORIZED_SCANNER = TRUE` implies the logical types and `BINARY_AS_TEXT = FALSE`, has a key with `null` for each NULL, and gives a map as `{"k":1}`.
  - `$2` is `002019`. A `COPY` of whole records into an `OBJECT` or `ARRAY` column is an internal error. `INFER_SCHEMA` lists a nested column as `VARIANT`.
- **JSON** (2026-12-25): a file `{…}{…} 3 "s" null` has five records, also with commas between them. Without a mapping, a table with several columns is `002019`, and so is `$2`. `MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE` prefers the attribute `ID` over `id` for a column `ID`; an attribute the record lacks is NULL, not the column's `DEFAULT`; a record that is no object gives a row of NULLs; JSON `null` stays JSON `null` in a `VARIANT` column. A string that is too long (`100074`), a value that can't be cast (`100071`) and NULL in a `NOT NULL` column (`100072`) are reported without the file. `WHERE` in a transformation is `002098`.
- **Queries over staged files** (2026-12-25; the tests in `stage_exec/tests/query.rs` have the statements):
  - There is one row for each record, also for `SELECT 1`, and none when no file matches. A field beyond the record's is NULL, up to `$4096`; `$4097` is `001431` (`42601`), and a number beyond 32 bits `000904`. The result's column is `$1`, also for `t.$1`; `$01` reads the same field and is named `$01`; over a subquery with a column named `$01` it is that one.
  - `$n` works on any source, also a table or a subquery: it is the column *named* `$n`, or else the n-th. So `$2` of `(SELECT $2, $1 FROM @s)` is its first column. When two sources of a `FROM` have one, it is ambiguous (`002028`); a source with fewer columns doesn't count.
  - A location without an alias is named `STAGE` (`STAGE.$1`), so two of them are a duplicate alias (`002027`).
  - `*` and `t.*` show nothing of a location (`001080` when nothing is left), with one exception: a `$n` that is the input of a `LATERAL FLATTEN` in the same `FROM`, or that its path starts with, is shown.
  - A location ends at white space, `(`, `)`, `,` or `;`. `@s/a.csv--x` and `@s/a.csv/*x*/` are paths, and `@s//a.csv` finds nothing.
  - `METADATA$FILENAME` is the path in the stage and `METADATA$FILE_CONTENT_KEY` the MD5 that `LIST` shows (both `VARCHAR`); `METADATA$FILE_ROW_NUMBER` is `NUMBER(18,0)`, `METADATA$FILE_LAST_MODIFIED` `TIMESTAMP_NTZ(3)` and `METADATA$START_SCAN_TIME` `TIMESTAMP_LTZ(9)`.
  - An argument other than `FILE_FORMAT` and `PATTERN` is `000002` (`0A000`); options in parentheses as `FILE_FORMAT` are `002018` for one and `001003` for several; an invalid pattern is `091003` (`22000`).
  - `COPY INTO @x FROM (SELECT $2, $1::INT + 1, METADATA$FILENAME FROM @s)` works, also with an alias, a file format and `WHERE`; `HEADER = TRUE` writes `$1,$2`. `SELECT *` is `001080` there too, and `COPY INTO @x FROM @s` is `001003`.
  - A file that can't be read gives the error of a `COPY` without its last sentence, and with `TRANSIENT_STAGE_TABLE` as the table.
  - A file format with `PARSE_HEADER = TRUE` is `002005`, also when no file is there. `TRIM_SPACE` and `SKIP_BLANK_LINES` do what they do in a `COPY`; a blank line that is skipped keeps its row number.
- **Empty files** (2026-12-25): an empty file, plain or gzip, CSV or JSON, is `LOADED` with 0 rows, and is in the load history. A transformation gives NULL for a field that a record lacks and ignores the ones beyond, also with `ERROR_ON_COLUMN_COUNT_MISMATCH = TRUE`.
- **Parquet into typed columns** (2026-12-25): `NaN` into a `NUMBER` is `100046` (`22003`), `Number out of representable range: type FIXED, value NaN`; a `FLOAT` keeps it, and `inf`. Bytes need a cast in a transformation (`$1:b::BINARY`, otherwise `002023`): text is read as hexadecimal, and with `BINARY_AS_TEXT = FALSE` the bytes are taken as they are. `MATCH_BY_COLUMN_NAME` does the same without a cast.
- **`IDENTIFIER`** (2026-12-25): a bind that isn't a name is `001003`, and so is `IDENTIFIER('a' || 'b')`; `IDENTIFIER($v)` works.
- **`INFER_SCHEMA` of data frames** (2026-12-25): what pandas writes as `datetime64[ns]` is `NUMBER(38, 0)`, with and without a zone, and `Decimal('12.50')` is `NUMBER(4, 2)`, because pandas chooses that precision. `FILENAMES` has the files in an order that changes from row to row.
- **`INFER_SCHEMA`**: types such as `NUMBER(10, 0)`, `REAL`, `TEXT`, `TIMESTAMP_NTZ`; `EXPRESSION` is `$1:my col::NUMBER(10, 0)`, unquoted; `FILENAMES` are paths in the stage; `ORDER_ID` starts at 0. Over files with different columns it lists all, and a column that a file lacks is nullable.
- **Unloading** (2026-12-25). The tests in `stage_exec/unload.rs` and `unload.rs` of `snowmock-exec` hold the exact names, texts and errors.
  - The result is `rows_unloaded`, `input_bytes` (before compression) and `output_bytes`, all `NUMBER(31,0)`, or with `DETAILED_OUTPUT = TRUE` a row for each file with `FILE_NAME` (below the location's directory), `FILE_SIZE` and `ROW_COUNT`, both `NUMBER(18,0)`, and `PARTITION_NAME` before them with `PARTITION BY`. Without rows there is no file.
  - *Existing files*: `@s/ab` is blocked (`001030`) by `abx.csv`, whatever the format of either; `OVERWRITE = TRUE` replaces the files it writes and leaves the others, also those of an earlier unload with more files.
  - *`MAX_FILE_SIZE`*: anything below 1 MiB counts as 1 MiB, and more than 5 GiB is `001031`. A CSV file ends with the row that fills it. Parquet files of a query with 100-character strings ended after 12,288 rows.
  - *CSV*: a number and a boolean are never in the enclosing character; NULL isn't either, and its text is escaped like a value's. `ESCAPE` counts outside the enclosing character too, before `ESCAPE_UNENCLOSED_FIELD`. NULL with `NULL_IF = ('')` is refused like an empty string (`100093`), and is an empty field with `NULL_IF = ()`. A `FLOAT` is the text of a cast in the same session: 10 to 15 digits in a task (`0.1`, `0.3333333333`, `1e+15`; `as_text.rs` has the rule), 17 in a session of the SQL API (`0.10000000000000001`). snowmock always writes the first. The names in a header are not escaped.
  - *JSON*: with `HEADER = TRUE` the first line is the column's name as a JSON string.
  - *Parquet*: `NUMBER(p, s)`, `REAL`, `TEXT`, `BOOLEAN`, `DATE`, `TIME`, `TIMESTAMP_NTZ` and `BINARY` keep their type (as `INFER_SCHEMA` shows it), and a `NOT NULL` column stays one. Times and timestamps have milliseconds, whatever their scale. Semi-structured values are text. A `TIMESTAMP_LTZ` or `TIMESTAMP_TZ` is `100171`, if there are rows. Without `HEADER` the columns are `_COL_0`, `_COL_1`, ….
  - *What doesn't come back* when the files are loaded again, on Snowflake as here: a string that is a `NULL_IF` string (`\N`) is NULL, in the enclosing character too; a carriage return at the end of a line, outside the enclosing character, is dropped; the empty line that a JSON file has for NULL is no record. The text of a `TIME` has no fraction, that of a timestamp has milliseconds, and a `FLOAT` has 10 to 15 digits in a CSV file and 16 in a JSON file.
  - *Partitions*: the directory is the value's text as in a CSV file, with nothing escaped. In a CSV unload with an enclosing character it is what stands between the quotes (`a""b/`, or `a\"b/` with `ESCAPE`). A `VARIANT` is JSON text, so a string in one has its quotes (`"US"/`) and JSON null is `null`. For NULL it is the first `NULL_IF` string in a CSV unload, and `__NULL__` when there is none and for JSON and Parquet; for an empty string it is `__NULL__`. `PARTITION BY` comes before all options.

## Not verified against Snowflake

The list below is what to run there (#407). Each item says what snowmock does today, so that a recording shows at once whether it differs. Setup for all of them: `CREATE STAGE s; CREATE TABLE t (id NUMBER, name VARCHAR);` and a file `a.csv` with `1,one` and `2,two`.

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


`GET` and `REMOVE`:

- [ ] `GET @s/nothing file:///tmp/out` when no file matches: an error, or a result without rows? snowmock: columns `file`, `size`, `status`, `message` and no rows.
- [ ] `GET @s file:///tmp/out` with `dir/a.csv.gz` staged: is the local file `out/a.csv.gz` or `out/dir/a.csv.gz`? With snowmock the connector writes `out/a.csv.gz`. And two staged files of one name in different directories.
- [ ] `GET @s/dir file:///tmp/out PATTERN = '.*[.]gz'`: the string the pattern must match (snowmock: as for `LIST`). The default `PARALLEL` (snowmock: 10) and its range (snowmock: 1 to 99).
- [ ] After `COPY`, a `PUT` of the same file with `OVERWRITE = TRUE`: is it loaded again? snowmock: yes, as recorded for a file that `COPY INTO @s` writes again.

`COPY INTO <table>` with a transformation, Parquet and `IDENTIFIER`:

- [ ] After `write_pandas`, in the same session and in a new one: `SHOW STAGES`. snowmock: the temporary stage is listed in both.

`COPY INTO <table>`:

- [ ] A describe-only request for a `COPY` (`cursor.describe`). snowmock: a `status` column and no load.

`COPY INTO <location>`:

- [ ] `statementTypeId` of `COPY INTO @s FROM t`. snowmock: `0x3700`.

## Try it

```python
cur.execute("CREATE STAGE s")
cur.execute("CREATE TABLE people (id NUMBER, name VARCHAR)")
cur.execute("PUT file:///tmp/people.csv @s")     # ('people.csv', 'people.csv.gz', 14, 34, 'NONE', 'GZIP', 'UPLOADED', '')
cur.execute("LIST @s")                            # ('s/people.csv.gz', 34, '4926…', 'Fri, 25 Dec 2026 07:12:39 GMT')
cur.execute("COPY INTO people FROM @s")           # ('s/people.csv.gz', 'LOADED', 2, 2, 1, 0, None, None, None, None)
cur.execute("COPY INTO people FROM @s")           # ('Copy executed with 0 files processed.',)
cur.execute("SELECT $1, $2 FROM @s")              # [('1', 'one'), ('2', 'two')]
cur.execute("GET @s file:///tmp/out")             # ('people.csv.gz', 34, 'DOWNLOADED', '')
cur.execute("COPY INTO @s/out/ FROM people")      # (2, 14, 34)
cur.execute("REMOVE @s")                          # ('s/out/data_0_0_0.csv.gz', 'removed'), ('s/people.csv.gz', 'removed')
```
