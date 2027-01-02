<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo.svg" alt="snowmock" height="52">
  </picture>
</h1>

[![CI](https://github.com/yusukensanta/snowmock/actions/workflows/ci.yml/badge.svg)](https://github.com/yusukensanta/snowmock/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yusukensanta/snowmock)](https://github.com/yusukensanta/snowmock/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

English | [日本語](README.ja.md)

> snowmock is an independent, unofficial project. It is not a Snowflake product, and it is not affiliated with, sponsored by or endorsed by Snowflake Inc.

snowmock is a local emulator of [Snowflake](https://www.snowflake.com), written in Rust. It speaks the Snowflake driver protocol, so the official drivers connect to it without changes. You need no account and spend no credits.

> [!WARNING]
> **snowmock is an early release (0.x) and covers a small part of Snowflake.** Tables, views, DML, stages and loading, semi-structured data, scripting and many `SELECT` queries work. Time Travel works in queries and in clones of tables and schemas, and transactions are not isolated from other sessions. Check [what works](#what-works) before you build on it.

## Quick start

Start the server:

```sh
docker run --rm -p 127.0.0.1:8080:8080 ghcr.io/yusukensanta/snowmock:latest
```

Connect with the official Python connector (`pip install snowflake-connector-python`):

```python
import snowflake.connector

conn = snowflake.connector.connect(
    account="snowmock",
    user="me",
    password="anything",  # every password is accepted
    host="127.0.0.1",
    port=8080,
    protocol="http",
)
cur = conn.cursor()
cur.execute("CREATE DATABASE demo")
cur.execute("USE SCHEMA demo.public")
cur.execute("CREATE TABLE orders (id INT, customer VARCHAR, amount NUMBER(10,2))")
cur.execute("INSERT INTO orders VALUES (1, 'Ada', 19.99), (2, 'Ada', 5.00), (3, 'Lin', 42.50)")
cur.execute("SELECT customer, SUM(amount) FROM orders GROUP BY customer ORDER BY customer")
print(cur.fetchall())
# [('Ada', Decimal('24.99')), ('Lin', Decimal('42.50'))]
conn.close()
```

<details>
<summary>Node.js</summary>

Install the driver with `npm install snowflake-sdk`, then save this as `demo.mjs`:

```js
import snowflake from "snowflake-sdk";

const connection = snowflake.createConnection({
  account: "snowmock",
  username: "me",
  password: "anything",
  host: "127.0.0.1",
  port: 8080,
  protocol: "http",
});
await connection.connectAsync();
connection.execute({
  sqlText: "SELECT 1 + 1 AS answer",
  complete: (err, _statement, rows) => {
    console.log(err ?? rows); // [ { ANSWER: 2 } ]
    connection.destroy(() => {});
  },
});
```

</details>

<details>
<summary>Terraform</summary>

```hcl
terraform {
  required_providers {
    snowflake = {
      source = "snowflakedb/snowflake"
    }
  }
}

provider "snowflake" {
  organization_name = "SNOWMOCK"
  account_name      = "LOCAL"
  user              = "me"
  password          = "anything"
  role              = "SYSADMIN"
  host              = "127.0.0.1"
  port              = 8080
  protocol          = "http"
}

resource "snowflake_warehouse" "etl" {
  name           = "ETL"
  warehouse_size = "XSMALL"
}
```

Warehouses, account roles, users, and grants of roles, privileges and ownership are tested with apply, plan and destroy. Other resources may not work.

</details>

## Load a file

[`clients/python/examples`](clients/python/examples) loads a [CSV](clients/python/examples/load_csv.py), a [JSON](clients/python/examples/load_json.py) and a [Parquet](clients/python/examples/load_parquet.py) file with `PUT`, `COPY INTO` and `SELECT`. CI runs all three. With the server running, from a clone of this repository:

```sh
pip install "snowflake-connector-python[pandas]"
python clients/python/examples/load_csv.py
# [('Ada', Decimal('24.99')), ('Lin', Decimal('42.50'))]
```

## Snowflake CLI

`snow` connects like any other client. In `config.toml` (which `snow` wants readable by you only, `chmod 600`):

```toml
[connections.snowmock]
account = "snowmock"
user = "tester"
host = "127.0.0.1"
port = 8080          # the port snowmock listens on
protocol = "http"
```

snowmock accepts any password; give one in `SNOWFLAKE_CONNECTIONS_SNOWMOCK_PASSWORD`, then:

```sh
snow sql -c snowmock -q "create database d; create schema d.s; create stage d.s.files"
snow stage copy -c snowmock people.csv @d.s.files
snow object list table -c snowmock --database d --schema s
```

`snow stage execute` runs files of plain SQL statements (no `-D` variables, which need templates). `snow object create` uses the REST API under `/api/v2`, of which snowmock serves what that command needs, for databases, schemas, tables, views, warehouses, roles, internal stages and tasks. The Python package `snowflake.core` can list, read, create and drop databases, warehouses, schemas, tables, views, stages, tasks, functions and procedures through it, and suspend, resume and use a warehouse ([REST API](docs/internals/rest-api.md)). Not working yet: `snow sql --format json` or `json_ext` of a `BINARY` value, on which `snow` fails because snowmock answers in the JSON result format (#880).

## What works

| Area | State |
| --- | --- |
| Python connector (5.4.0, and file transfers with 4.8.1), Node.js driver | Tested in CI |
| JDBC driver (4.4.2) | Tested in CI with queries, transactions and file transfers |
| Terraform provider | Tested in CI with warehouses, account roles, users and grants |
| Go driver (2.4.1) | Tested in CI with queries, errors and file transfers |
| dbt (dbt-core 1.12.8, dbt-snowflake 1.12.6) | Tested in CI with seeds, views, tables, incremental models (microbatch too), snapshots, data and unit tests, `docs generate`, `clone`, `--empty` and `--sample`. `dynamic_table` and Python models are not supported |
| Snowflake CLI (`snow` 3.36.0) | Tested in CI with `connection`, `sql`, `stage` and `object list`, `describe`, `drop` and `create` ([above](#snowflake-cli)) |
| SQLAlchemy (snowflake-sqlalchemy 2.1.0, with pandas and Alembic) | Tested in CI with Core and ORM statements, reflection, `MergeInto`, `CopyIntoStorage`, `read_sql`/`to_sql` and a migration |
| Snowpark for Python (1.60.0) | Tested in CI with DataFrame operations, `save_as_table`, `merge`, `update`, `delete`, `cache_result`, asynchronous queries, reading a stage with a schema, or Parquet, CSV and JSON files with an inferred one, and closing a session. Python UDFs and stored procedures are refused; `to_pandas` differs without Arrow results (#880); the schema of Parquet or CSV files whose columns differ isn't inferred, so they give one column, with only a warning in the log ([note](docs/internals/stages.md)); other gaps are in #870 |
| Other clients | Not tested |
| Databases, schemas, tables, views, `CREATE TABLE … AS SELECT`, `LIKE` and `CLONE`, `SHOW`, `DESCRIBE`, `INFORMATION_SCHEMA` | Works, with gaps ([views](docs/internals/views-and-ctas.md), [information schema](docs/internals/information-schema.md)) |
| Queries (joins, CTEs, window functions, `QUALIFY`, `PIVOT`, `CONNECT BY`), `INSERT`, `UPDATE`, `DELETE`, `MERGE` | Works, with gaps ([merge](docs/internals/merge.md), [joins](docs/internals/joins.md)) |
| Number types, casts, arithmetic, sequences, `AUTOINCREMENT` | Compared with a real account; [differences](docs/compatibility.md) are listed |
| `VARIANT`, `OBJECT`, `ARRAY`, `FLATTEN`, `SPLIT_TO_TABLE` | Works, with gaps; bind JSON as text, `PARSE_JSON(?)` ([note](docs/internals/semi-structured.md)) |
| Internal stages: `PUT`, `GET`, `COPY INTO` in both directions, `write_pandas` | CSV, JSON and Parquet ([note](docs/internals/stages.md)) |
| SQL functions and procedures, Snowflake Scripting blocks | Work ([scripting](docs/internals/scripting.md)); JavaScript, Python and other languages are stored and can't be called |
| Transactions | `BEGIN`, `COMMIT`, `ROLLBACK` for one session; other sessions see uncommitted changes |
| Cancelling and time limits | A driver's cancel, `SYSTEM$CANCEL_QUERY` and `STATEMENT_TIMEOUT_IN_SECONDS` end a statement, but not while it is being planned or once it has started to change something ([note](docs/internals/cancel.md)) |
| Warehouses, roles, users, grants | Stored and shown; nothing runs on a warehouse and no permission is checked |
| Streams | A `SELECT` reads an append-only stream on a table, and a statement that writes consumes it; of the others only the definition is kept ([note](docs/internals/micro-partitions.md#the-log-of-added-rows)) |
| Tasks, dynamic tables, materialized views, policies | `CREATE` succeeds, but they have no effect and can't be read or run |
| External stages (`URL`) | Definitions only: nothing reaches cloud storage, so their files can't be listed, loaded or queried ([decision](docs/adr/0017-external-stages-are-definitions.md)) |
| Time Travel (`AT`, `BEFORE`) | In queries, by time, offset or statement, within the retention period, and in the `CLONE` of a table or a schema; not yet of a database or with a stream. `UNDROP` of a table, schema or database works within that period too |
| Geospatial types and functions (other than `HAVERSINE`) | Not yet |

### When something isn't supported

Most of what snowmock lacks fails with an error instead of answering wrongly. A driver shows its own SQL error: error number `000013` (SQLSTATE `0A000`) with a message that ends in `is not supported by snowmock yet`; the notes and the server's sources call this `SNOWMOCK-0001`. A function that snowmock doesn't have can also be `Unknown function` (`002139`), and an object of a stored-only type `does not exist` (`002003`). Please [report](https://github.com/yusukensanta/snowmock/issues/new/choose) what you needed, with the statement.

[docs/coverage.md](docs/coverage.md) lists the state of every command and function, and [docs/compatibility.md](docs/compatibility.md) has more known differences. If you find one that isn't listed, please [open an issue](https://github.com/yusukensanta/snowmock/issues/new/choose).

## Install

**Container image.** `ghcr.io/yusukensanta/snowmock` is published for x86-64 and ARM64. In CI, use a version tag from the [releases page](https://github.com/yusukensanta/snowmock/releases) without its `v`, so a new release can't change your results.

| Tag | Contents |
| --- | --- |
| `latest` | The server only |
| `dev` | Also Node.js, Python, the Snowflake CLI and Terraform |
| `record` | Also Node.js and mitmproxy, for recording driver traffic |
| `ci` | Also Node.js and Python |

**Binary.** Download one for your platform from the [releases page](https://github.com/yusukensanta/snowmock/releases) and run it with `./snowmock`. It accepts connections from this machine only; `--host 0.0.0.0` opens it to other machines (versions up to v0.18.0 did that by default).

**From source.** With [Rust](https://rustup.rs) installed:

```sh
git clone https://github.com/yusukensanta/snowmock
cd snowmock
cargo run --release -- --log-format pretty
```

## Configuration

Each option can be a flag or an environment variable.

| Flag | Variable | Default | Meaning |
| --- | --- | --- | --- |
| `--host` | `SNOWMOCK_HOST` | `127.0.0.1` (`0.0.0.0` in the container images) | Address to listen on |
| `--port` | `SNOWMOCK_PORT` | `8080` | Port to listen on |
| `--data-dir` | `SNOWMOCK_DATA_DIR` | none | Where to keep data; without it, everything is in memory and lost on exit. Open a directory with one server at a time: two that write to it at once can lose an `ALTER TABLE` or give the same identity value twice ([#1799](https://github.com/yusukensanta/snowmock/issues/1799)) |
| `--log` | `SNOWMOCK_LOG` | `info` | Log filter, such as `info,snowmock_sql=debug`. `sqlparser` and `datafusion`, whose debug lines repeat statements with their secrets, stay at `warn` or below unless named |
| `--log-format` | `SNOWMOCK_LOG_FORMAT` | `json` | `json` or `pretty` |
| `--answer-within` | `SNOWMOCK_ANSWER_WITHIN` | `45` | Seconds after which a statement that still runs is answered as in progress, as Snowflake does; the driver then asks for its result |
| `--shutdown-wait` | `SNOWMOCK_SHUTDOWN_WAIT` | `8` | Seconds that open statements have to end on Ctrl-C or SIGTERM. Then the server stops without them. An `INSERT`, `UPDATE`, `DELETE`, `MERGE` or `COPY INTO` on one table that is cut off changed nothing, but a script, an `INSERT` into several tables, `COPY INTO` a stage, the removal of files by `REMOVE` or `PURGE = TRUE`, or a `CLONE` of a database can be half done. Stay below the time after which your container runtime kills the server (10 s for `docker stop`) |
| `--max-staged-file-size` | `SNOWMOCK_MAX_STAGED_FILE_SIZE` | `1073741824` | Bytes that one compressed CSV or JSON file, or one Parquet file, in a stage may give when it is read; a larger one fails the statement that reads it |
| `--healthcheck` | | | Asks a running server's `/healthz` on `--port` and exits, for container health checks |

To keep data between container runs, mount a volume on `/data`:

```sh
docker run --rm -p 127.0.0.1:8080:8080 -v snowmock-data:/data -e SNOWMOCK_DATA_DIR=/data \
  ghcr.io/yusukensanta/snowmock:latest
```

To have the files in a directory of yours, mount that and run the server as your user:

```sh
mkdir -p snowmock-data
docker run --rm -p 127.0.0.1:8080:8080 --user "$(id -u):$(id -g)" \
  -v "$PWD/snowmock-data:/data" -e SNOWMOCK_DATA_DIR=/data \
  ghcr.io/yusukensanta/snowmock:latest
```

`GET /healthz` answers once the server is ready.

## Security

snowmock is for testing and learning. It accepts any password and doesn't check permissions, so anyone who can reach the port can read and change all data. The binary listens on `127.0.0.1` unless `--host` says otherwise (versions up to v0.18.0 listened on all network interfaces). The container images listen on all interfaces inside the container, so publish the port on `127.0.0.1` as shown above. Don't load sensitive data. To report a vulnerability, see [SECURITY.md](SECURITY.md).

## How it works

snowmock is also a way to learn how Snowflake works inside. It follows Snowflake's three layers:

- **Cloud services** parse SQL and keep the catalog, in memory or in SQLite.
- **Compute** runs queries with [Apache DataFusion](https://datafusion.apache.org).
- **Storage** writes tables as immutable Parquet files, modelled on Snowflake's micro-partitions. Column statistics let a query skip files it doesn't need.

The [design document](docs/design.md) describes the goals, the crates and the state of each milestone. The [internals notes](docs/internals) explain each area and compare it with Snowflake. The [decision records](docs/adr) explain why it is built this way.

## Roadmap

Next come fixes for wrong results and wider SQL support, then the rest of Time Travel and transaction isolation, access control, warehouses and scheduling, and monitoring. The [design document](docs/design.md#milestones) has the details. Until 1.0, any release may change behaviour.

[`registry/features.yaml`](registry/features.yaml) tracks each Snowflake command and function with a level, from L0 (not supported) to L3 (verified against Snowflake). Nothing has reached L3 yet. Some functions at L0 do run, and the registry records how they compared with Snowflake.

## Contributing

Bug reports that compare snowmock with Snowflake are especially useful. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup and workflow.

## License

[Apache-2.0](LICENSE). "Snowflake" is a trademark of Snowflake Inc.
