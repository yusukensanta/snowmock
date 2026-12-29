# INSERT ALL and INSERT FIRST (fidelity L2)

## How Snowflake does it

One statement writes the rows of one query into several tables ([INSERT (multi-table)](https://docs.snowflake.com/en/sql-reference/sql/insert-multi-table)):

- **`INSERT ALL INTO … INTO …`** gives every row of the query to every `INTO` clause.
- **`INSERT ALL WHEN … THEN INTO … [ELSE INTO …]`** gives a row to the clauses of every condition that holds for it, and to those of `ELSE` when none does. **`INSERT FIRST`** stops at the first condition that holds.
- An `INTO` clause names a table, optionally columns, and optionally `VALUES` that are computed from the query's columns. Without `VALUES` it takes the query's columns by their places.
- **`OVERWRITE`** empties each table that the statement names, also one that gets no row.

The query runs once, so a random value or a sequence in it is the same for all tables, and the tables are written in one transaction. The result is one row with a count of inserted rows for each table.

## How snowmock does it

1. **`snowmock-sql`** (`insert_multi.rs`) reads the statement. When the service has the names of the query's columns, it writes a second query over the query's rows, which computes every condition and every value of every clause. A condition is written as `IFF(<condition>, 1, 0)`, which gives Snowflake's error for a condition that is no boolean. With `ALL` there is one column for each condition; with `FIRST` one `CASE`, so that a condition is computed only for the rows that no earlier one took.
2. **`snowmock-exec`** (`insert_multi.rs`) runs the statement's query once and holds its rows (`held_rows`). Then it runs the second query over them, takes each clause's rows by the flags, converts their values as an `INSERT` does, and writes the partitions when every value of every clause has converted.
3. **`snowmock-service`** (`data_exec/insert_multi.rs`) resolves the tables, adds the values of the columns that a clause leaves out (`DEFAULT`, `AUTOINCREMENT`, a sequence), and gives all tables their partitions while no other statement can change a table. A table that several clauses name gets one version, and has one count. `OVERWRITE` works as for [one table](micro-partitions.md): when the query reads a table that it replaces, the statement starts again if the table changed meanwhile.
4. **Results.** One column `number of rows inserted into <table>` for each table, in the order the statement first names them; with one table it is `number of rows inserted`. The statement type id is `0x3500`, with which the drivers add the counts up to `rowcount`.

## Differences

- With a data directory, the tables get their rows in one transaction of the metadata store: all of them or none, also when the server is killed ([micro-partitions](micro-partitions.md#a-server-that-stops-while-a-statement-runs)). But a statement that reads two of them reads each at its own moment, so it can see one table's new rows and not another's ([transactions](transactions.md): there is no isolation).
- A condition that is no boolean is `001044` as on Snowflake, but at position 0 instead of -1, and a number literal of the query is `NUMBER(38,0)` in it.
- A subquery in a `WHEN` condition works as far as the engine can plan it. Snowflake fails on some with an internal error (`IN (SELECT …)`, recorded).
- `$1` in a condition or a value is the query's first column, as on Snowflake; in the statement's query it keeps its usual meaning.
- With `OVERWRITE`, two tables that were made in the same microsecond share one turn. The server's clock makes that practically impossible.
- The messages of syntax errors and the position of an unknown name differ, as for other statements.

## Recorded on Snowflake

Run on 2026-12-26, later where a point says so. `crates/service/tests/recorded/insert_multi.txt` holds the statements with their answers, and a test replays them; a `snowmock:` line marks a difference.

- The values of a clause are computed for every row of the query, also one that the clause doesn't take: `WHEN k > 0 THEN INTO t VALUES (1 / k)` fails for a row with `k = 0`. An implicit conversion to the column's type happens only for the rows that are written.
- A value or condition reads the query's columns by their names only: a qualified name, or a column of a table that the query doesn't return, is `000904`. A name that two columns have is `002028`.
- A string constant is read as JSON by a `VARIANT` column, a string column of the query is `002023`.
- `INSERT FIRST` without `WHEN` is `001034`, `ELSE` without `WHEN` `001036`, an `INTO` before the first `WHEN` `001033`, a view as a target `001759`.
- A `VALUES` list is not a query here.
- An aggregate in a condition or a value is `000979`, which names the query's first column as `"values"` has it, whatever the aggregate reads (2026-12-27). Window functions and aggregates in a subquery are taken. An unknown name in any condition or value is reported before it.
- A sequence or `AUTOINCREMENT` value is taken for a column that a clause leaves out for every row of the query, also one that the clause doesn't take (2026-12-28; `tests/it/insert_multi.rs`).
- Two tables of one name, in two schemas, have a result column each, both named `number of rows inserted into T` (2026-12-28; the same file).

## Not verified against Snowflake

- [ ] `rowcount` of a driver.

## Try it

```sql
CREATE TABLE small (id INT, amount INT);
CREATE TABLE large (id INT, amount INT);
INSERT FIRST
  WHEN amount > 100 THEN INTO large
  ELSE INTO small
SELECT * FROM VALUES (1, 10), (2, 500) AS s(id, amount);   -- 1 into LARGE, 1 into SMALL
```
