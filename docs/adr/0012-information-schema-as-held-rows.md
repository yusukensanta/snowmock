# ADR 0012: `INFORMATION_SCHEMA` views are rows computed in the catalog and held for one statement

Status: accepted (2026-12-25)

## Context

Tools such as dbt and SQLAlchemy read `INFORMATION_SCHEMA.TABLES` and `COLUMNS` before anything else, with `WHERE`, joins and `ORDER BY`. So the views have to be real tables to the engine, while their content is the catalog's, not data in partitions.

Two things had to be decided: which crate knows the views, and how their rows reach the engine.

The first plan gave the views to `snowmock-telemetry`, together with `ACCOUNT_USAGE` and the event log. But these four views show nothing that was logged. They are the catalog's own objects in another shape, which is what `snowmock-catalog` already produces for `SHOW` (`show.rs`).

For the second question, three ways were looked at:

- **A second kind of table in the engine** (an in-memory table provider next to the one for partitions). Every statement entry of the engine takes a list of `TableInput`, a struct that is built in many places; a new field or a second list changes all of them, and every code path that reads a table (types of result columns, default values, pruning counters) gets a second case.
- **Writing the rows as SQL** (a `VALUES` list in place of the view's name). The statement's text grows with the catalog, which the [statement limits](../internals/statement-limits.md) are there to prevent, and an empty view needs a special form.
- **Holding the rows where partitions are read.** The partition store keeps an Arrow batch in memory under a path, and a table version names that path like a file's.

## Decision

- The column lists and the rows of the views are in `snowmock-catalog` (`information_schema.rs`), next to `show.rs`. `snowmock-telemetry` keeps what needs a history: `ACCOUNT_USAGE`, the table functions of `INFORMATION_SCHEMA` (`QUERY_HISTORY`, …) and views such as `LOAD_HISTORY`.
- `PartitionStore::hold` keeps a batch in memory under `held/<uuid>` and returns a guard; `PartitionStore::read` answers such a path from memory. `Engine::hold` builds the batch from values and returns a `TableInput` whose only partition is that path.
- The service computes a view's rows when a statement names it, and keeps the guards until the statement ends.
- `INFORMATION_SCHEMA` is not stored as a schema, and its views are not stored as objects. The name is recognised when a query's tables are resolved.

## Consequences

- The engine has one kind of table. A view is filtered, joined, sorted, described and inserted from with the code that tables use, and a view's result columns get their declared types the same way.
- The rows are computed in full for every statement that names a view, whatever its `WHERE` says: every table of the database for `TABLES`, every column for `COLUMNS`. That is fine for the databases snowmock is used with. If it ever isn't, the filters can be given to the catalog before the rows are built.
- A held batch has no statistics, so it is never pruned, and it counts as one partition in a statement's scan numbers.
- The guard must outlive the query. If it is dropped early, the scan fails with an internal error that says the rows are gone; it can't read other data.
- A view shows the catalog as it is when the statement starts to resolve its names. Like Snowflake, it promises nothing about DDL that runs at the same time.
- Because nothing is stored, `SHOW` and `DESCRIBE` don't see the views, and each statement that could reach the schema by name (`USE SCHEMA`, `CREATE SCHEMA`) has to know it. What that leaves different from Snowflake is listed in [the note](../internals/information-schema.md).
