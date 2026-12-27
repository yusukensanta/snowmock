# The REST API for `snow object create` (fidelity L2)

## How Snowflake does it

Besides SQL, Snowflake has a REST API below `/api/v2`, with JSON definitions of objects: see the [API reference](https://docs.snowflake.com/en/developer-guide/snowflake-rest-api/reference/). The Snowflake CLI uses it for one command, `snow object create`. Nothing here is recorded from Snowflake: the requests were read in Snowflake CLI 3.36.0, and the names of the fields and the shapes of the answers in the official Python client `snowflake.core` 1.15.0.

The command takes the session token of the connector. To find where objects of a type are made, it asks with `GET` for the collection of the account, then for the database, the collection in it and the collection in the schema, and uses the first that isn't `404`. It then sends the definition with `POST`, with `createMode` for `--replace` and `--if-not-exists`, and prints the `status` of the answer.

## How snowmock does it

`snowmock-server` (`rest.rs`) turns a `POST` into one `CREATE` statement and runs it in the session of the token, so names, checks, grants and errors are those of the SQL. The `status` is the statement's. Errors are `message`, `code`, `error_code` and `request_id`, with the HTTP status 409 for an object that exists, 404 for one that doesn't, 403 for a lack of privileges, 401 for the token and 400 otherwise.

| Type | Fields |
|---|---|
| `database` | `name`, `kind`, `comment`, `data_retention_time_in_days` |
| `schema` | those of a database, `managed_access` |
| `table` | `name`, `kind`, `columns`, `constraints` (`PRIMARY KEY`, `UNIQUE`), `cluster_by` (column names), `comment`, `data_retention_time_in_days` |
| a column | `name`, `datatype`, `nullable`, `default`, `autoincrement`, `autoincrement_start`, `autoincrement_increment`, `constraints`, `comment` |
| `view` | `name`, `columns` (`name`, `comment`), `query`, `secure`, `comment` |
| `warehouse` | `name`, `warehouse_size`, `warehouse_type`, `scaling_policy`, `auto_suspend`, `auto_resume`, `initially_suspended`, `min_cluster_count`, `max_cluster_count`, `comment` |
| `role`, `stage` (internal) | `name`, `comment` |

A name is an identifier as SQL writes it: `orders`, or `"Order lines"` in quotes. `default` and `query` are SQL text.

A `GET` of a collection runs `SHOW` and answers with the names.

## Differences

- **Only what `snow object create` needs.** A `GET` of a collection gives only the `name` of each object and takes no filters. There is no `GET` of one object but a database, and no `PUT` or `DELETE`.
- **Other types** of the CLI (`task`, `stream`, `user`, `procedure`, …) are `404`, which the CLI reports as not supported; use `snow sql`.
- **Other fields** are refused with `400` and `SNOWMOCK-0001`, which the server's log names. A view's column can't have a `datatype`, and there are no foreign keys or checks.
- **A request is a statement of the session.** It shows in `LAST_QUERY_ID`, and creating a database or schema makes it the current one, as `CREATE` does.
- **A missing schema** makes the CLI say that the type isn't supported: its probe for the collection is `404`.
- **Messages and status codes** are not recorded from Snowflake.

## Try it

```sh
snow object create database name=shop
snow object create table --json '{"name": "t", "columns": [{"name": "id", "datatype": "int"}]}' --database shop --schema public
```
