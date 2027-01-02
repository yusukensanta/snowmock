# snowmock design

This document describes what snowmock is meant to become, how it is divided, and how far each part is. It was written on 2026-12-24 from the milestones, the epics and the decision records, because no earlier design document was kept. Where the plan and the code disagreed, the text says which one won.

Related pages:

- [coverage.md](coverage.md): the state of every Snowflake command and function, and the pass rate of the conformance cases, generated.
- [compatibility.md](compatibility.md): known differences from Snowflake.
- [internals/](internals): how each area works, and how Snowflake does it.
- [adr/](adr): why it is built this way.

## Goals

1. **Unmodified Snowflake clients run without an account.** This covers the drivers, the Snowflake CLI and Terraform.
2. **The code shows how Snowflake works inside.** snowmock builds the real mechanisms, such as immutable partitions, pruning and table versions, instead of imitating their results.
3. **Fidelity is measured.** Every command and function has a level, and a level needs proof.

### Rules that follow from the goals

- **An error is better than a wrong answer.** SQL that snowmock doesn't support must fail and say so. Accepting it and returning something else is a bug, and is fixed before new features are added.
- **Behaviour is recorded, not guessed.** Where Snowflake's behaviour is unclear, run it on a real account and note the statement and the date.
- **Time is virtual.** All code reads a clock that tests can move ([ADR 0005](adr/0005-virtual-clock.md)).

### Not goals

- Matching Snowflake's performance or scale.
- Security. Anyone who can reach the process can read its data ([SECURITY.md](../SECURITY.md)).
- Copying Snowflake's file format ([ADR 0003](adr/0003-micro-partitions-as-parquet.md)).

## Architecture

snowmock follows Snowflake's three layers. Each crate has a rank in [`layers.toml`](../layers.toml) and may depend only on crates with a lower rank. `cargo xtask check-layers` enforces this.

| Layer | Crate | Job | State |
| --- | --- | --- | --- |
| Interface | `server` | HTTP endpoints | In use |
| | `protocol` | The drivers' wire format | In use |
| | `node` | Runs snowmock inside a Node.js process | Empty (M8) |
| Cloud services | `service` | Sessions and the life of a query | In use |
| | `sql` | Parses Snowflake SQL and prepares it for the engine | In use |
| | `catalog` | Metadata of all objects, in memory or SQLite, and the rows of `SHOW` and of `INFORMATION_SCHEMA` views | In use |
| | `optimizer` | Answers from metadata alone, result cache | Empty (M2) |
| | `txn` | Transactions over table versions | Empty (M4) |
| | `governance` | Roles, privileges and policies | In use: the privileges of each object type; no checks yet |
| | `telemetry` | Event log, `ACCOUNT_USAGE`, metrics | Empty (M7) |
| Compute | `exec` | Runs queries with DataFusion, and holds the SQL functions | In use |
| | `warehouse` | Warehouse state, queues and credits | Empty (M6) |
| | `scheduler` | Tasks, dynamic tables, alerts and Snowpipe | Empty (M6) |
| Storage | `storage` | Immutable Parquet partitions with statistics | In use |
| Foundation | `core` | Clock, errors, identifiers and types | In use |

Three parts of the first plan have changed:

- **SQL functions stay in `exec`.** The plan had a `functions` crate for them ([ADR 0010](adr/0010-functions-in-exec.md)).
- **`INFORMATION_SCHEMA` views of catalog objects are in `catalog`, not `telemetry`,** and reach the engine as rows held in memory ([ADR 0012](adr/0012-information-schema-as-held-rows.md)). `telemetry` keeps what needs a history.
- **Pruning is in `exec`, not `optimizer`,** because it needs typed filters ([ADR 0008](adr/0008-pruning-in-the-engine.md)).

### How a query runs

1. `server` decodes the driver's request, and `service` finds the session.
2. `sql` parses the statement and puts names in canonical form, and `service` resolves them against the session.
3. Statements about metadata, such as `CREATE` and `SHOW`, are answered by `service` from `catalog`.
4. For a query, `service` hands `exec` the current version of each table: its list of partitions and their statistics.
5. `exec` plans the query with DataFusion, skips partitions whose statistics can't match, and reads the rest through `storage`.
6. `protocol` encodes the rows the way the driver expects.

### How tables are stored

A table version is a list of immutable partitions. An `INSERT` adds partitions and creates a new version. The features of M4 build on this one idea:

| Feature | How it uses versions |
| --- | --- |
| `UPDATE`, `DELETE`, `MERGE` | Replace the partitions that hold changed rows |
| Time Travel, `UNDROP` | Read or restore an older version |
| `CLONE` | A new table that points to the same partitions |
| Streams | Compare two versions |
| Transactions | Read one set of versions, and publish new ones together at `COMMIT` |

Partitions are split by rows, 100,000 by default. [ADR 0003](adr/0003-micro-partitions-as-parquet.md) planned a target of 16 MB; row counts are what the code does today.

## Fidelity levels

| Level | Meaning | Proof |
| --- | --- | --- |
| L0 | Not supported | none |
| L1 | Accepted and stored, without effect | names its crate |
| L2 | Behaviour emulated | an internals note |
| L3 | Verified against Snowflake | conformance cases |

Many functions come from DataFusion and run although nobody has raised their level. Where these were compared with Snowflake, the registry records the result in `measured`:

- `same`: every compared call agreed.
- `partial`: some calls agreed and others fail in snowmock.
- `differs`: at least one call returns something else than Snowflake. This is a bug.

A few calls per function don't prove that it is right, so `measured` doesn't raise a level. Known wrong results in functions at L2 are tracked as issues.

## Milestones

The state was checked on 2026-12-26 on `main`, after version 0.14.13. ✅ is done, 🟡 is partly done and ⬜ is missing. Objects that are only stored count as partly done.

### M0 Foundations 🟡

- ✅ Workspace, layering, CI, container images, releases, release watcher, registry
- ✅ Coverage page ([coverage.md](coverage.md))
- ⬜ Remaining repository settings (#13)

Done when v0.1.0 is published and the coverage page is live. Both are met.

### M1 Protocol and catalog 🟡

- ✅ Login, sessions, queries and binds for the Node.js and Python drivers
- ✅ Databases, schemas and tables with `SHOW` and `DESCRIBE`
- ✅ Storing the definitions of most other object types
- ⬜ Recorded driver traffic to test against (#15, #36)

Done when the Node.js suite passes and 50% of commands are at L1 or higher. Both are met (530 of 782 commands).

### M2 Storage and execution (#21) 🟡

- ✅ Parquet partitions, statistics, table versions and pruning
- ✅ `INSERT` and `SELECT`
- ✅ `INSERT OVERWRITE`
- ✅ Sequences and `AUTOINCREMENT` / `IDENTITY` columns ([sequences](internals/sequences.md))
- ✅ Views in queries, `CREATE TABLE … AS SELECT` and `LIKE` ([views and CTAS](internals/views-and-ctas.md))
- 🟡 Materialized views: only their definition is stored
- 🟡 `PUT`, `GET`, `LIST`, `REMOVE`, `COPY INTO <table>` and `COPY INTO <location>` for CSV, JSON and Parquet files in internal stages, with `write_pandas`, and queries over staged files ([stages](internals/stages.md))
- 🟡 `EXPLAIN`, with a plan of snowmock's own ([EXPLAIN](internals/explain.md))
- ⬜ Answers from metadata alone, `GET_QUERY_OPERATOR_STATS`

Done when a query profile shows pruned partitions.

### M3 SQL breadth (#22) 🟡

- ✅ Identifiers, `::`, `IFF`, `QUALIFY`, conditional functions, number types and arithmetic
- 🟡 Functions: many string, numeric and window functions work, and a few have other result types or lack argument forms (#384)
- 🟡 Snowflake's error codes
- ✅ `DATEADD` and `DATEDIFF` ([date arithmetic](internals/date-arithmetic.md))
- 🟡 `TO_NUMBER`, `LISTAGG` and many other common functions work; [coverage.md](coverage.md) lists those that don't, such as the geospatial ones
- ✅ Format strings in `TO_CHAR`, `TO_DATE` and `TO_TIMESTAMP` (#355)
- 🟡 `VARIANT`, `OBJECT` and `ARRAY` columns, `PARSE_JSON`, casts, path access, the constructors, `ARRAY_AGG` and `FLATTEN` ([semi-structured](internals/semi-structured.md), [ADR 0012](adr/0012-semi-structured-values-as-json-text.md)); compared, ordered and grouped as recorded on Snowflake (#425), with about 50 array and object functions; dates, times, timestamps and binary keep their type in a value (#426)
- ✅ `PIVOT`, `UNPIVOT`, `TOP`, `LIKE ANY` and `LIKE ALL`
- 🟡 `TABLE(…)` functions: `FLATTEN`, `SPLIT_TO_TABLE`, `GENERATOR`, `RESULT_SCAN` and functions written in SQL; those of `INFORMATION_SCHEMA` are missing
- 🟡 Functions written in SQL can be called ([SQL functions](internals/sql-functions.md)). Those in other languages are stored, and can't be called
- 🟡 Snowflake Scripting: `EXECUTE IMMEDIATE`, blocks, and procedures and functions whose body is a block ([scripting](internals/scripting.md)); procedures in other languages and `EXECUTE IMMEDIATE FROM` are missing ([ADR 0015](adr/0015-snowflake-scripting.md))
- ✅ Conformance: the runner and the core cases ([ADR 0021](adr/0021-conformance-cases.md)); the pass rate of each area is in [coverage.md](coverage.md#conformance-cases)

Done when 60% of the core conformance cases pass. That is met: 92% did on 2027-01-02.

### M4 Versions and transactions (#23) 🟡

- ✅ `UPDATE`, `DELETE` and `TRUNCATE TABLE` over one table: a statement writes the whole table as a new version
- ✅ `MERGE` with `UPDATE`, `DELETE` and `INSERT` clauses and `ALL BY NAME` ([merge](internals/merge.md))
- ✅ `UPDATE … FROM` and `DELETE … USING`, with several sources and joins
- ⬜ Replacing only the partitions that hold changed rows
- 🟡 `CLONE` of tables, schemas and databases ([catalog](internals/catalog.md#create-table--clone)), with Time Travel for tables and schemas, without pipes, dynamic tables and the other object types
- ✅ `UNDROP TABLE`, `SCHEMA` and `DATABASE` ([catalog](internals/catalog.md#undrop-table)), without a retention period
- 🟡 Time Travel and retention periods ([ADR 0022](adr/0022-time-travel-from-a-log-of-changes.md)): queries and clones of a table or a schema read old versions; clones of a database and streams don't yet, and `UNDROP` has no period
- 🟡 Reading streams, the append-only stream on a table first ([ADR 0020](adr/0020-append-only-streams-from-a-log.md)): a `SELECT` reads it, and a statement that writes consumes it. `SHOW STREAMS` and `DESCRIBE STREAM` have Snowflake's columns. The standard stream is left
- 🟡 Transactions: `BEGIN`, `COMMIT`, `ROLLBACK` and autocommit off undo a session's changes ([transactions](internals/transactions.md)); isolation between sessions is missing
- ✅ Client suites: Python, Node.js, Go, JDBC, dbt and Terraform run in CI
- ⬜ Model tests for storage

Done when the storage model tests and the Python and Go suites pass.

### M5 Governance and Terraform (#24) 🟡

- 🟡 Roles, policies and tags are stored, and have no effect
- 🟡 Terraform works for warehouses, account roles, users, and grants of roles, privileges and ownership
- 🟡 Grants are stored and shown (`GRANT`, `REVOKE`, `GRANT OWNERSHIP`, `SHOW GRANTS`), and nothing is checked ([grants](internals/grants.md))
- ⬜ Privilege checks, masking, row access, tag-based policies, access history

Done when all Terraform samples apply and the next plan shows no changes.

### M6 Compute and scheduler (#25) 🟡

- 🟡 Warehouses, tasks, dynamic tables, alerts and pipes are stored, and don't run
- ⬜ Warehouse states, queues, clusters and credits
- ⬜ A scheduler on the virtual clock, and `SYSTEM$SNOWMOCK_ADVANCE_TIME`

Done when the scheduler tests pass on the virtual clock.

### M7 Monitoring (#26) 🟡

- 🟡 `INFORMATION_SCHEMA`: `TABLES`, `COLUMNS`, `SCHEMATA`, `VIEWS`, `DATABASES`, `SEQUENCES`, `STAGES`, `FILE_FORMATS`, `FUNCTIONS`, `PROCEDURES`, `TABLE_CONSTRAINTS`, `REFERENTIAL_CONSTRAINTS`, `APPLICABLE_ROLES`, `ENABLED_ROLES` and `INFORMATION_SCHEMA_CATALOG_NAME` can be queried ([information-schema](internals/information-schema.md)); the other views and the table functions are missing
- ⬜ Event log, `ACCOUNT_USAGE`
- 🟡 Resource monitors, event tables and notification integrations are stored, and have no effect
- ⬜ Traces, metrics and dashboards

Done when the bundled Grafana dashboards work unchanged.

### M8 v1.0 (#27) ⬜

- ⬜ Node.js addon, dbt sample, docs site

Done when the criteria below are met.

## Order of work

Milestones describe areas, not a strict order. Decided on 2026-12-24:

1. **Wrong answers:** functions marked `differs` in the registry (#384), and every other open issue about a silently wrong result.
2. **Basic SQL:** common functions, starting with those of dates. Views and `CREATE TABLE … AS` are done.
3. **The rest of M2,** then `VARIANT` and `FLATTEN`, then transactions and Time Travel. `VARIANT` and `FLATTEN` work since.
4. **M5 to M8.**

Rare query shapes are filed. They are fixed early only when they stop the server or return wrong rows.

## Criteria for v1.0 (proposed)

The original criteria were lost. These are derived from the milestones and still need the maintainer's agreement:

1. The "done when" lines of M0 to M7 hold.
2. The Python, Node.js and Go drivers, the Snowflake CLI, Terraform and a dbt project pass their suites in CI.
3. No silently wrong result is known: no open issue describes one, and no function in the registry is marked `differs`.
4. At least 60% of the core conformance cases pass, and each failing case is explained in [compatibility.md](compatibility.md).
