# The REST API

## How Snowflake does it

Besides SQL, Snowflake has a REST API below `/api/v2`, with JSON definitions of objects: see the [API reference](https://docs.snowflake.com/en/developer-guide/snowflake-rest-api/reference/) and the [OpenAPI specifications](https://github.com/snowflakedb/snowflake-rest-api-specs). Its clients here are the Python package [`snowflake.core`](https://pypi.org/project/snowflake.core/) (which Snowpark's `session.catalog` uses in part) and `snow object create` of the Snowflake CLI. They send the session token of the connector.

SQL reaches the same objects: `SHOW AS RESOURCE <objects>` is a `SHOW` whose one column, `As Resource`, holds each object as the API's JSON. What it answers for databases, schemas, tables, views and stages was recorded on 2026-12-28 and 2026-12-29, for a warehouse, tasks, functions and procedures on 2026-12-30 (`crates/service/tests/recorded_resources/`): the fields and their order, that the `database_name` of a schema and the `name` of a table or a view are never in quotes, and that the name of a database, a schema or a stage is in quotes only when it has not the shape of an identifier, with a quote inside it not doubled. A lower-case name needs no quotes.

The REST calls themselves are not recorded. The requests were read in what `snowflake.core` 1.15.0 and Snowflake CLI 3.36.0 send.

`snow object create` finds where objects of a type are made by asking with `GET` for the collection of the account, then for the database, the collection in it and the collection in the schema, and uses the first that isn't `404`. It then sends the definition with `POST`, with `createMode` for `--replace` and `--if-not-exists`, and prints the `status` of the answer.

`snowflake.core` asks `SELECT SYSTEM$CLIENT_VERSION_INFO()` before its first request, to warn about an old version of itself.

## How snowmock does it

A request is one statement in the session of its token, so names, checks, grants and errors are those of the SQL. `snowmock-server` writes the statement (`rest.rs`, `rest_containers.rs`); the service builds the JSON of an object from the rows of the `SHOW` (`as_resource.rs`), for a table also from the columns and constraints of the catalog (`as_resource_table.rs`), for a view from its stored columns and definition (`as_resource_view.rs`), for a stage from its row and the options its statement said, with their defaults (`as_resource_stage.rs`), for a warehouse from its row and its parameters (`as_resource_warehouse.rs`), and for a task from what its statement said and the other tasks of its schema (`as_resource_task.rs`), and for a function or procedure from the facts of its statement (`as_resource_routine.rs`).

| Request | Statement |
|---|---|
| `GET /api/v2/databases`, with `like`, `startsWith`, `showLimit`, `fromName` | `SHOW AS RESOURCE DATABASES …` |
| `GET /api/v2/databases/{database}/schemas`, with the same parameters | `SHOW AS RESOURCE SCHEMAS … IN DATABASE …` |
| `GET /api/v2/databases/{database}/schemas/{schema}/tables`, with the same parameters | `SHOW AS RESOURCE TABLES … IN SCHEMA …` |
| `GET /api/v2/databases/{database}/schemas/{schema}/views`, with the same parameters | `SHOW AS RESOURCE VIEWS … IN SCHEMA …` |
| `GET /api/v2/databases/{database}/schemas/{schema}/stages`, with the same parameters | `SHOW AS RESOURCE STAGES … IN SCHEMA …` |
| `GET /api/v2/databases/{database}/schemas/{schema}/tasks`, with the same parameters | `SHOW AS RESOURCE TASKS … IN SCHEMA …` |
| `GET /api/v2/databases/{database}/schemas/{schema}/procedures`, `…/user-defined-functions`, with the same parameters | `SHOW AS RESOURCE PROCEDURES … IN SCHEMA …`, `… USER FUNCTIONS …` |
| `GET` or `DELETE` of `…/procedures/{name(types)}`, `…/user-defined-functions/{name(types)}` | the one with these argument types; `DROP PROCEDURE` or `DROP FUNCTION` |
| `GET /api/v2/warehouses`, with the same parameters | `SHOW AS RESOURCE WAREHOUSES …` |
| `GET` of one database, warehouse, schema, table, view, stage or task | the same, for that name |
| `POST /api/v2/…`, with `createMode`, `kind` | `CREATE …` |
| `DELETE` of one database, warehouse, schema, table, view, stage or task, with `ifExists`, `restrict` (not of a warehouse or task) | `DROP` of it, `[IF EXISTS] … [RESTRICT]` |
| `POST /api/v2/warehouses/{name}:suspend` or `:resume`, with `ifExists` | `ALTER WAREHOUSE [IF EXISTS] … SUSPEND` or `RESUME` |
| `POST /api/v2/warehouses/{name}:use` | `USE WAREHOUSE …` |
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
| `role` | `name`, `comment` |
| `task` | `name`, `definition`, `warehouse`, `schedule`, `comment`, `predecessors`, `finalize`, `condition`, `config`, `session_parameters`, `user_task_timeout_ms`, `suspend_task_after_num_failures`, `task_auto_retry_attempts`, `allow_overlapping_execution`, `error_integration`, `user_task_managed_initial_warehouse_size` |
| `stage` | `name`, `kind`, `url` (without credentials), `directory_table` (`enable`, `auto_refresh`, `refresh_on_create`), `comment` |

A name is an identifier as SQL writes it: `orders`, or `"Order lines"` in quotes. A task's `predecessors` and `finalize` name tasks of the schema in the path. `default`, `query`, and a task's `condition` and `definition` are SQL text.

`SYSTEM$CLIENT_VERSION_INFO()` answers `[]`: it names no client, so no version is too old.

## Differences

- **Only databases, warehouses, schemas, tables, views, stages, tasks, functions and procedures are read and dropped.** Of the other types there is the `GET` of a collection, which gives only the `name` of each object and takes no parameters, and the `POST`. There is no `PUT` (`create_or_alter`), and of actions only a warehouse's `:suspend`, `:resume` and `:use`; none such as `:clone`, `:undrop`, `:abort` or a task's `:execute`, `:suspend` and `:resume`: snowmock runs no task and keeps no state for one, so these are `404` with `SNOWMOCK-0001` and not a success that changes nothing.
- **`SHOW AS RESOURCE`** takes only `DATABASES`, `SCHEMAS`, `TABLES`, `VIEWS`, `STAGES`, `TASKS`, `WAREHOUSES`, `PROCEDURES` and `USER FUNCTIONS`; `HISTORY` is refused. The `deep=true` of the tables, for what depends on them, is refused too.
- **A table's** `max_data_extension_time_in_days`, `default_ddl_collation` and `data_metric_schedule` are left out. A column's `collate` is `null`, a key's `deferrability` is `NOT DEFERRABLE` whatever was declared, `row_timestamp`, `error_logging` and `search_optimization` are `false`, and `table_type` is `NORMAL`. What Snowflake gives as `referenced_table_name` for a table of another schema, and in which order it lists several keys of one kind, isn't recorded.
- **A view's** `data_metric_schedule` is left out and `change_tracking` is `false`. A column that is a whole number the query writes, as in `SELECT 1`, is `NUMBER(38,0)` where Snowflake has the width of the number. A view of `INFORMATION_SCHEMA` has no comments. A view with a clause before `AS` that snowmock can't read, such as `CHANGE_TRACKING`, is listed with `select_query` `null`. What Snowflake gives for a temporary view isn't recorded.
- **A stage's** `credentials`, `encryption` and `endpoint`, and the `notification_integration` and `aws_sns_topic` of its `directory_table`, are `null`: no value of a key is kept, and what Snowflake answers with these isn't recorded. `directory_table`, `file_format` or `copy_options` is left out when the text the stage keeps can't be read, or has a value of another type than its property (`SKIP_HEADER = 'abc'`), and `file_format` of an unknown `TYPE` too. `region` and `cloud` are those of [`SHOW STAGES`](stages.md#differences). Of a named file format only the name is given, as Snowflake does, as the statement wrote it, except that a name without quotes or parentheses is in upper case. `snowflake.core` 1.15.0 has no `file_format` or `copy_options` of a stage, so it doesn't show them.
- **A warehouse's** `warehouse_credit_limit` and `target_statement_size`, which are deprecated, are left out. `is_default` is `false`, and the counters are those of `SHOW WAREHOUSES`: no statement runs on one. Only a warehouse with a plain name was recorded; another is listed in quotes, as a database is.
- **A task's** `id` and `execute_as_user` are left out, and it is always `suspended`, as no task runs. `rootOnly=true` is refused. A `schedule` that isn't `<n>` hours, minutes or seconds, or a cron expression, is `null`. What Snowflake answers for `target_completion_interval`, the integrations and the serverless sizes isn't recorded; snowmock gives what the statement said. `SHOW TASKS` itself says nothing of the policy of a task that may overlap, where this has `ALLOW_CHILD_OVERLAP`.
- **A warehouse's actions** do what their statements do ([warehouses, roles and users](warehouses-roles-users.md#differences)): suspending a suspended warehouse or resuming a started one succeeds, and `:use` doesn't check that the warehouse exists.
- **A function or procedure** can't be made with a `POST`, called or executed (`404`), and its `log_level` and `trace_level` are left out. As recorded, no body is listed and every procedure is `is_builtin`. Of a language other than SQL, `language_config` has what the statement said (`runtime_version`, `packages`, `handler`), where Snowflake also lists artifact repositories, imports, integrations and secrets (seen for a Python function on 2026-12-30; Java and Scala were not). `execute_as` is left out for `RESTRICTED CALLER`, which the API has no value for. External and data metric functions are not listed. Nor is one that a client could not read: of Java, Python or Scala without `HANDLER` or `RUNTIME_VERSION` (which Java may leave out), or one that v0.14.13 or earlier stored, which has no argument names. Each listing logs a warning with the name of each one it leaves out, and reading one by its name is `SNOWMOCK-0001`, not `404`; `SHOW FUNCTIONS` and `SHOW PROCEDURES` list it, and `DELETE` drops it. `database_name` and `owner` are as they are, and `snowflake.core` refuses a listing where one is not a plain identifier; what Snowflake answers then isn't recorded.
- **`copyGrants`** of a `POST` is refused unless `false`.
- **Managed access** of a schema is not kept: `managed_access` is `false`, and `options` never says `MANAGED ACCESS`.
- **Fields of a database or schema** that snowmock keeps nothing for are left out (`pipe_execution_paused` is one only a schema has): `pipe_execution_paused`, `default_ddl_collation`, `log_level`, `max_data_extension_time_in_days`, `suspend_task_after_num_failures`, `trace_level`, `user_task_managed_initial_warehouse_size`, `user_task_timeout_ms`, `serverless_task_min_statement_size`, `serverless_task_max_statement_size`, `external_volume`, `catalog`, `iceberg_version_default`, `time_travel_timestamp_source`, `iceberg_merge_on_read_behavior`, `storage_serialization_policy`, `catalog_sync`, `enable_data_compaction`, `replace_invalid_characters`, `iceberg_query_freshness_policy`, `iceberg_query_refresh_seconds`, `classification_profile`, `catalog_sync_namespace_mode` and `catalog_sync_namespace_flatten_delimiter`.
- **From the OpenAPI specification, not recorded:** the HTTP status codes, the body of an error, the headers that page a long list (snowmock sends the whole list), the `202` answer of a slow request (snowmock answers when the statement ends), and what `createMode` and `ifExists` answer.
- **Other types** of the CLI (`stream`, `user`, `procedure`, …) are `404`, which the CLI reports as not supported; use `snow sql`.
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
