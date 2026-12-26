# snowmock

[![CI](https://github.com/yusukensanta/snowmock/actions/workflows/ci.yml/badge.svg)](https://github.com/yusukensanta/snowmock/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yusukensanta/snowmock)](https://github.com/yusukensanta/snowmock/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

snowmock is a local emulator of [Snowflake](https://www.snowflake.com), written in Rust. It speaks the Snowflake driver protocol, so the official drivers connect to it without changes. You need no account and spend no credits.

> [!WARNING]
> **snowmock is an early release (0.x) and covers a small part of Snowflake.** Tables, views, `INSERT`, `UPDATE`, `DELETE`, `MERGE`, semi-structured data and many `SELECT` queries work. Time Travel and cloning don't work yet, and transactions are not isolated from other sessions. Check [what works](#what-works) before you build on it.

snowmock is an independent project. It is not affiliated with or endorsed by Snowflake Inc.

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

## What works

| Area | State |
| --- | --- |
| Python connector (5.4.0, and file transfers with 4.8.1), Node.js driver | Tested in CI |
| JDBC driver (4.4.2) | Tested in CI with queries, transactions and file transfers |
| Terraform provider | Tested in CI with warehouses, account roles, users and grants |
| Go driver (2.4.1) | Tested in CI with queries, errors and file transfers |
| dbt (dbt-core 1.12.8, dbt-snowflake 1.12.6) | Tested in CI with seeds, views, tables, incremental models (microbatch too), snapshots, data and unit tests, `docs generate` and `clone` |
| SQLAlchemy (snowflake-sqlalchemy 2.1.0, with pandas and Alembic) | Tested in CI with Core and ORM statements, reflection, `MergeInto`, `CopyIntoStorage`, `read_sql`/`to_sql` and a migration |
| Snowflake CLI, other clients | Not tested |
| Databases, schemas and tables, `SHOW`, `DESCRIBE` | Works, with gaps |
| Sequences (`seq.NEXTVAL`) and `AUTOINCREMENT` / `IDENTITY` columns | Works; values are contiguous, which Snowflake doesn't promise; see the [sequences note](docs/internals/sequences.md) |
| `INFORMATION_SCHEMA.TABLES`, `COLUMNS`, `SCHEMATA`, `VIEWS`, `DATABASES`, `SEQUENCES`, `STAGES`, `FILE_FORMATS`, `FUNCTIONS`, `PROCEDURES`, `TABLE_CONSTRAINTS`, `REFERENTIAL_CONSTRAINTS`, `APPLICABLE_ROLES`, `ENABLED_ROLES` and `INFORMATION_SCHEMA_CATALOG_NAME` | Can be queried in every database; other views are not yet there; see the [information schema note](docs/internals/information-schema.md) |
| `INSERT` and `SELECT`: joins, CTEs, window functions, `QUALIFY` | Works, with gaps |
| Number types, casts and arithmetic | Compared with a real Snowflake account; [known differences](docs/compatibility.md) are listed |
| Warehouses, roles and users | Stored, but nothing runs on a warehouse and permissions are not checked |
| `GRANT`, `REVOKE`, `GRANT OWNERSHIP` and `SHOW GRANTS` | Stored and shown for roles, but nothing is checked: any role can do anything; see the [grants note](docs/internals/grants.md) |
| `PUT`, `GET`, `LIST`, `REMOVE`, `COPY INTO <table>` and `COPY INTO <location>` with the Python connector; `PUT` and `GET` also with the JDBC, Go and Node.js drivers | Works for CSV, JSON and Parquet files in internal stages, and for `write_pandas`; staged files can also be queried (`SELECT $1 FROM @s`); see the [stages note](docs/internals/stages.md) |
| Views, `CREATE TABLE … AS SELECT`, `CREATE TABLE … LIKE` | Works, with gaps: a view's query is checked when it is read; see the [views note](docs/internals/views-and-ctas.md) |
| Streams, tasks, functions, procedures and policies | `CREATE` succeeds, but they have no effect and can't be queried or run |
| `UPDATE`, `DELETE` and `TRUNCATE TABLE` | Works, also `UPDATE … FROM` and `DELETE … USING` with several tables or subqueries; see the [merge note](docs/internals/merge.md) |
| `MERGE` with `UPDATE`, `DELETE` and `INSERT` clauses | Works, also with `ALL BY NAME` and for dbt's incremental models; see the [merge note](docs/internals/merge.md) |
| Transactions | `BEGIN`, `COMMIT` and `ROLLBACK` work for one session; other sessions see uncommitted changes |
| Time Travel, cloning | Not yet |
| `VARIANT`, `OBJECT`, `ARRAY`, `FLATTEN` | Works, with gaps: no `SPLIT_TO_TABLE` and no `VARIANT` bind variables; see the [semi-structured note](docs/internals/semi-structured.md) |
| Many functions, including `DATEADD`, `DATEDIFF` and `LISTAGG` | Not yet |

Most unsupported statements and functions fail with an error. Some SQL is accepted but behaves differently from Snowflake:

- A transaction is not isolated: other sessions see its changes before it commits.

[docs/coverage.md](docs/coverage.md) lists the state of every command and function, and [docs/compatibility.md](docs/compatibility.md) has more known differences. If you find one that isn't listed, please [open an issue](https://github.com/yusukensanta/snowmock/issues/new/choose).

## Install

**Container image.** `ghcr.io/yusukensanta/snowmock` is published for x86-64 and ARM64. Use a version tag such as `0.14.10` in CI, so a new release can't change your results.

| Tag | Contents |
| --- | --- |
| `latest` | The server only |
| `dev` | Also Node.js, Python, the Snowflake CLI and Terraform |
| `record` | Also Node.js and mitmproxy, for recording driver traffic |
| `ci` | Also Node.js and Python |

**Binary.** Download one for your platform from the [releases page](https://github.com/yusukensanta/snowmock/releases) and run it with `./snowmock --host 127.0.0.1`. Without `--host` it accepts connections from other machines.

**From source.** With [Rust](https://rustup.rs) installed:

```sh
git clone https://github.com/yusukensanta/snowmock
cd snowmock
cargo run --release -- --host 127.0.0.1 --log-format pretty
```

## Configuration

Each option can be a flag or an environment variable.

| Flag | Variable | Default | Meaning |
| --- | --- | --- | --- |
| `--host` | `SNOWMOCK_HOST` | `0.0.0.0` | Address to listen on |
| `--port` | `SNOWMOCK_PORT` | `8080` | Port to listen on |
| `--data-dir` | `SNOWMOCK_DATA_DIR` | none | Where to keep data; without it, everything is in memory and lost on exit |
| `--log` | `SNOWMOCK_LOG` | `info` | Log filter, such as `info,snowmock_sql=debug` |
| `--log-format` | `SNOWMOCK_LOG_FORMAT` | `json` | `json` or `pretty` |

To keep data between container runs, mount a directory that your user can write to:

```sh
mkdir -p snowmock-data
docker run --rm -p 127.0.0.1:8080:8080 --user "$(id -u):$(id -g)" \
  -v "$PWD/snowmock-data:/data" -e SNOWMOCK_DATA_DIR=/data \
  ghcr.io/yusukensanta/snowmock:latest
```

`GET /healthz` answers once the server is ready.

## Security

snowmock is for testing and learning. It accepts any password and doesn't check permissions, so anyone who can reach the port can read and change all data. It listens on all network interfaces by default, so start it with `--host 127.0.0.1`, or publish the container's port on `127.0.0.1` as shown above. Don't load sensitive data. To report a vulnerability, see [SECURITY.md](SECURITY.md).

## How it works

snowmock is also a way to learn how Snowflake works inside. It follows Snowflake's three layers:

- **Cloud services** parse SQL and keep the catalog, in memory or in SQLite.
- **Compute** runs queries with [Apache DataFusion](https://datafusion.apache.org).
- **Storage** writes tables as immutable Parquet files, modelled on Snowflake's micro-partitions. Column statistics let a query skip files it doesn't need.

The [design document](docs/design.md) describes the goals, the crates and the state of each milestone. The [internals notes](docs/internals) explain each area and compare it with Snowflake. The [decision records](docs/adr) explain why it is built this way.

## Roadmap

Next come fixes for wrong results and wider SQL support, then Time Travel and transaction isolation, access control, warehouses and scheduling, and monitoring. The [design document](docs/design.md#milestones) has the details. Until 1.0, any release may change behaviour.

[`registry/features.yaml`](registry/features.yaml) tracks each Snowflake command and function with a level, from L0 (not supported) to L3 (verified against Snowflake). Nothing has reached L3 yet. Some functions at L0 do run, and the registry records how they compared with Snowflake.

## Contributing

Bug reports that compare snowmock with Snowflake are especially useful. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup and workflow.

## License

[Apache-2.0](LICENSE). "Snowflake" is a trademark of Snowflake Inc.
