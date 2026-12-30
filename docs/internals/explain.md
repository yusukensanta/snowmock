# EXPLAIN

## How Snowflake does it

`EXPLAIN [USING TABULAR | JSON | TEXT] <statement>` compiles a statement and returns its logical plan without running it, so it needs no warehouse. The plan lists operators and, for table scans, how many micro-partitions compile-time pruning leaves ([EXPLAIN](https://docs.snowflake.com/en/sql-reference/sql/explain)).

## How snowmock does it

`snowmock-sql` (`explain.rs`) takes off the words and compiles the statement; `snowmock-service` (`explain.rs`) plans what it reads with the engine, so that it fails on what the statement would fail to compile on, and writes a plan. Nothing runs, no sequence value is taken, and no transaction begins or ends. The column names and types and the three forms are recorded (2026-12-26); the plan is snowmock's own:

- `GlobalStats` adds up the tables that are read.
- A query over one table is a `TableScan`; over several it is a `Result` with a `TableScan` of each; without a table a `Generator`. A view's tables are listed, not the view.
- `INSERT`, `UPDATE`, `DELETE` and `MERGE` are a `Result` over the write; an `INSERT` has its source's tables below.
- `SHOW` is a `Result`.
- `CREATE TABLE` runs the checks of the statement, so that it fails on the same things, and creates nothing. As recorded (2026-12-30), its plan is a `Result` alone, also with `LIKE` or `CLONE`. With `AS SELECT` there is a `CreateTableAsSelect` below it, whose expression is the account and the full name of the table, and below that what the query reads; `IF NOT EXISTS` over a table that is there leaves both out.

## Differences

- There are no filter, join, aggregate or sort operators, no `alias`, and a scan lists no columns. `UPDATE`, `DELETE` and `MERGE` show no scan, and `MERGE` no count of rows.
- `partitionsAssigned` is every partition: snowmock prunes while a statement runs, not while it compiles.
- `bytesAssigned` is the size of snowmock's Parquet files.
- A table that a query reads twice is one `TableScan`, counted once.
- Other statements, `CREATE VIEW` among them, are refused (`SNOWMOCK-0001`); what Snowflake answers for them isn't recorded. Up to v0.22.0 `CREATE TABLE` was refused too.

## Try it

```sql
EXPLAIN SELECT * FROM t WHERE id = 1;
EXPLAIN USING TEXT DELETE FROM t;
```
