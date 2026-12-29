# The REST API

## How Snowflake does it

Besides SQL, Snowflake has a REST API below `/api/v2`, with JSON definitions of objects: see the [API reference](https://docs.snowflake.com/en/developer-guide/snowflake-rest-api/reference/) and the [OpenAPI specifications](https://github.com/snowflakedb/snowflake-rest-api-specs). Its clients here are the Python package [`snowflake.core`](https://pypi.org/project/snowflake.core/) (which Snowpark's `session.catalog` uses in part) and `snow object create` of the Snowflake CLI. They send the session token of the connector.

SQL reaches the same objects: `SHOW AS RESOURCE <objects>` is a `SHOW` whose one column, `As Resource`, holds each object as the API's JSON. What it answers for databases and schemas was recorded on 2026-12-28 and 2026-12-29 (`crates/service/tests/recorded_resources/`): the fields and their order, that the `database_name` of a schema is never in quotes, and that a name is in quotes only when it has not the shape of an identifier, with a quote inside it not doubled. A lower-case name needs no quotes.

The REST calls themselves are not recorded. The requests were read in what `snowflake.core` 1.15.0 and Snowflake CLI 3.36.0 send.

`snow object create` finds where objects of a type are made by asking with `GET` for the collection of the account, then for the database, the collection in it and the collection in the schema, and uses the first that isn't `404`. It then sends the definition with `POST`, with `createMode` for `--replace` and `--if-not-exists`, and prints the `status` of the answer.

`snowflake.core` asks `SELECT SYSTEM$CLIENT_VERSION_INFO()` before its first request, to warn about an old version of itself.

## How snowmock does it

A request is one statement in the session of its token, so names, checks, grants and errors are those of the SQL. `snowmock-server` writes the statement (`rest.rs`, `rest_containers.rs`); the service builds the JSON of an object from the rows of the `SHOW` (`as_resource.rs`).

| Request | Statement |
|---|---|
| `GET /api/v2/databases`, with `like`, `startsWith`, `showLimit`, `fromName` | `SHOW AS RESOURCE DATABASES …` |
| `GET /api/v2/databases/{database}/schemas`, with the same parameters | `SHOW AS RESOURCE SCHEMAS … IN DATABASE …` |
| `GET` of one database or schema | the same, for that name |
| `POST /api/v2/…`, with `createMode`, `kind` | `CREATE …` |
| `DELETE` of one database or schema, with `ifExists`, `restrict` | `DROP DATABASE` or `SCHEMA` `[IF EXISTS] … [RESTRICT]` |
| `GET` of another collection | `SHOW …`, answered with the names alone |

A `POST` answers with the `status` of the statement, as does a `DELETE`. Errors are `message`, `code`, `error_code` and `request_id`, with the HTTP status 409 for an object that exists, 404 for one that doesn't, 403 for a lack of privileges, 401 for the token and 400 otherwise.

These definitions can be made:

| Type | Fields |
|---|---|
| `database`, `schema` | `name`, `kind`, `comment`; `managed_access` of a schema only as `false` |
| `table` | `name`, `kind`, `columns`, `constraints` (`PRIMARY KEY`, `UNIQUE`), `cluster_by` (column names), `comment` |
| a column | `name`, `datatype`, `nullable`, `default`, `autoincrement`, `autoincrement_start`, `autoincrement_increment`, `constraints`, `comment` |
| `view` | `name`, `columns` (`name`, `comment`), `query`, `secure`, `comment` |
| `warehouse` | `name`, `warehouse_size`, `warehouse_type`, `scaling_policy`, `auto_suspend`, `auto_resume`, `initially_suspended`, `min_cluster_count`, `max_cluster_count`, `comment` |
| `role`, `stage` (internal) | `name`, `comment` |

A name is an identifier as SQL writes it: `orders`, or `"Order lines"` in quotes. `default` and `query` are SQL text.

`SYSTEM$CLIENT_VERSION_INFO()` answers `[]`: it names no client, so no version is too old.

## Differences

- **Only databases and schemas are read and dropped.** Of the other types there is the `GET` of a collection, which gives only the `name` of each object and takes no parameters, and the `POST`. There is no `PUT` (`create_or_alter`), and no other action such as `:clone` or `:undrop`.
- **`SHOW AS RESOURCE`** takes only `DATABASES` and `SCHEMAS`; `HISTORY` is refused.
- **Managed access** of a schema is not kept: `managed_access` is `false`, and `options` never says `MANAGED ACCESS`.
- **Fields of a database or schema** that snowmock keeps nothing for are left out (`pipe_execution_paused` is one only a schema has): `pipe_execution_paused`, `default_ddl_collation`, `log_level`, `max_data_extension_time_in_days`, `suspend_task_after_num_failures`, `trace_level`, `user_task_managed_initial_warehouse_size`, `user_task_timeout_ms`, `serverless_task_min_statement_size`, `serverless_task_max_statement_size`, `external_volume`, `catalog`, `iceberg_version_default`, `time_travel_timestamp_source`, `iceberg_merge_on_read_behavior`, `storage_serialization_policy`, `catalog_sync`, `enable_data_compaction`, `replace_invalid_characters`, `iceberg_query_freshness_policy`, `iceberg_query_refresh_seconds`, `classification_profile`, `catalog_sync_namespace_mode` and `catalog_sync_namespace_flatten_delimiter`.
- **From the OpenAPI specification, not recorded:** the HTTP status codes, the body of an error, the headers that page a long list (snowmock sends the whole list), the `202` answer of a slow request (snowmock answers when the statement ends), and what `createMode` and `ifExists` answer.
- **Other types** of the CLI (`task`, `stream`, `user`, `procedure`, …) are `404`, which the CLI reports as not supported; use `snow sql`.
- **Other fields** of a definition are refused with `400` and `SNOWMOCK-0001`, which the server's log names. Among them are data retention and managed access. A view's column can't have a `datatype`, and there are no foreign keys or checks.
- **A request is a statement of the session.** It shows in `LAST_QUERY_ID`, and creating a database or schema makes it the current one, as `CREATE` does.
- **A missing schema** makes the CLI say that the type isn't supported: its probe for the collection is `404`.

## Try it

```python
from snowflake.core import Root
from snowflake.core.database import Database

root = Root(connection)  # a snowflake.connector connection to snowmock
root.databases.create(Database(name="shop"))
print([d.name for d in root.databases.iter(like="shop%")])
root.databases["shop"].drop()
```

```sh
snow object create database name=shop
```

`snowflake.core` uses `HTTP_PROXY` and `HTTPS_PROXY` also for this machine; unset them where they are set.
