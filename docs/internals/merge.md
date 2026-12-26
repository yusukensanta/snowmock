# MERGE, UPDATE and DELETE (fidelity L2)

## How Snowflake does it

`MERGE INTO <target> USING <source> ON <condition>` joins a table with a source, a table, a subquery or [staged files](stages.md), and changes the table by what the join finds ([MERGE](https://docs.snowflake.com/en/sql-reference/sql/merge)):

- **`WHEN MATCHED [AND …] THEN UPDATE SET … | DELETE`** acts on a target row that the condition joins with a source row. Its expressions read both rows.
- **`WHEN NOT MATCHED [AND …] THEN INSERT [(columns)] VALUES (…)`** makes a new row from a source row that the condition joins with no target row. Its expressions read the source only.
- A statement has any number of clauses. A row goes to the first clause of its kind whose `AND` condition holds, and stays as it is when none does. A clause without `AND` must be the last of its kind, or the statement is an error.
- **The result** is one row with a count for each kind of action the statement names, in this order: `number of rows inserted`, `number of rows updated`, `number of rows deleted`. A statement with only `UPDATE` clauses has only the second.
- **Several source rows for one target row.** The statement is still well defined when all of them delete the row, or when exactly one of them is taken by a clause. When two would update it, or one would update and another delete it, the session parameter [`ERROR_ON_NONDETERMINISTIC_MERGE`](https://docs.snowflake.com/en/sql-reference/parameters#error-on-nondeterministic-merge) decides: an error by default, otherwise one of the source rows is used, and which one isn't defined.
- Source rows without a target row are each inserted, also when they are equal.
- `UPDATE ALL BY NAME` and `INSERT ALL BY NAME` pair the columns of both sides by name. Both sides need the same columns, in any order.

`UPDATE` and `DELETE` can join their table with another source too ([UPDATE](https://docs.snowflake.com/en/sql-reference/sql/update), [DELETE](https://docs.snowflake.com/en/sql-reference/sql/delete)):

- **`UPDATE t SET … FROM s WHERE …`** updates the rows of `t` that the `WHERE` joins with a row of `s`, and the new values can read that row. A target row that joins several rows is *multi-joined*: by default one of them is used, and which isn't defined; with the session parameter [`ERROR_ON_NONDETERMINISTIC_UPDATE`](https://docs.snowflake.com/en/sql-reference/parameters#error-on-nondeterministic-update) on, the statement fails. The result's second column, `number of multi-joined rows updated`, counts these target rows.
- **`DELETE FROM t USING s WHERE …`** deletes the rows of `t` for which the `WHERE` holds with at least one row of `s`. Each is deleted once.
- Both take several sources, separated by commas.

Like `UPDATE` and `DELETE`, a `MERGE` never edits a partition: it writes new ones for the rows it changes ([micro-partitions](micro-partitions.md)).

dbt's incremental models send this statement: `merge into <model> as DBT_INTERNAL_DEST using <temporary relation> as DBT_INTERNAL_SOURCE on (…) when matched then update set … when not matched then insert (…) values (…)`.

## How snowmock does it

A partition is never edited, so a `MERGE`, an `UPDATE` and a `DELETE` all write the table's next version: the statement becomes a query, the engine writes the version from the query's rows, and the catalog swaps the table's list of partitions. The three share all of the code below; an `UPDATE` or a `DELETE` is a statement with one clause that takes every row it matches.

1. **`snowmock-sql`** (`merge.rs`) writes the query. Its rows are the table's rows, more than once for one that several source rows change, and for a `MERGE` that inserts also the source rows without a target row. Each names the clause that takes it (`__SNOWMOCK_CLAUSE`) and has the clause's new values (`__SNOWMOCK_SET_<n>`).
   - The table to change is read as `__SNOWMOCK_TARGET`, which has one column more: `__SNOWMOCK_ROW`, the number of the row in this version. Two reads give a row the same number, so the changed rows can be found in a query of their own and joined to all rows by it.
   - **`UPDATE` and `DELETE`** find them with what the statement says: `update t set v = s.v from s, u where t.id = s.id and …` becomes `SELECT "T"."__SNOWMOCK_ROW", "S"."V" FROM "__SNOWMOCK_TARGET" AS "T", "S", "U" WHERE "T"."ID" = "S"."ID" AND …`. So names, joins, subqueries and the order of the conditions work as in a `SELECT`: `where k = 'd' and s::date > …` converts only the rows that the first condition keeps.
   - **`MERGE`** joins in two steps. First each source row finds its target rows: `SELECT "S".*, "T"."__SNOWMOCK_ROW" AS "__SNOWMOCK_MATCH" FROM "S" LEFT JOIN "__SNOWMOCK_TARGET" AS "T" ON <condition>`. The `WHEN NOT MATCHED` clauses are computed over that, for the rows without a match, where only the source's columns are in scope: dbt writes `insert ("ID", "V") values ("ID", "V")` and means the source's columns, although the target has them too. The result is joined to the target by the row's number, and the `WHEN MATCHED` clauses are computed there, with both sides in scope.
   - Without a `WHEN NOT MATCHED` clause the first step is a plain filter. With one and a subquery in `ON`, which the engine doesn't plan in an outer join, it is the filter `UNION ALL` the source rows for which no target row exists. The source is then read twice.
   - A value is a column `CASE WHEN <clause index> = n THEN <value> END`, so it is computed only for the rows its clause takes. The conditions a clause joins with `AND` are written as nested `CASE`s, so that one can guard a conversion in the next.
   - A `MERGE`'s expressions are used more than once, so each `?` first gets the position it has in the statement and is written `:n`.
   - `ALL BY NAME` isn't known to the parser. The statement's tokens are replaced by an assignment that it can read, and the service gives both sides' columns before the query is written.
   - `dml_errors.rs` has the errors for forms that Snowflake refuses, with their positions, which it finds in the statement's tokens.
2. **`snowmock-service`** (`data_exec/merge.rs`, `run_merge`) loads the table once. The query reads that version wherever the statement names the table, under any spelling. It maps each clause's columns to the table's, and tells the engine which value column belongs to which column.
   - A column that an `INSERT` leaves out, and one that is given `DEFAULT` (also in an `UPDATE`), gets the column's default, which is one more column of the query; without a default it is NULL.
   - `ERROR_ON_NONDETERMINISTIC_MERGE` (on by default) and `ERROR_ON_NONDETERMINISTIC_UPDATE` (off) are read from the session.
   - The new version replaces the one the statement read only if that is still the current one; otherwise the statement starts again (up to 16 times). A statement that changes no row writes nothing.
3. **`snowmock-exec`** (`merge.rs`, `Engine::merge_as`) runs the query and decides what becomes of each target row, which it knows by its number:
   - no row with a clause: the row stays, once, however many source rows it joined;
   - `DELETE` in one or more rows and nothing else: the row is left out;
   - `UPDATE` in exactly one row and nothing else: the row gets the new values;
   - anything else, two updates or an update and a delete: `100090`, or with the parameter off the first row that has a clause is used, and the target row counts as multi-joined.
   - Every row without a target row that an `INSERT` clause takes becomes a new row.
   - The next version has the target's rows in their old order and then the new rows. It isn't written unless every row of the version read was there.
   - `assign.rs` converts the new values, for `INSERT` too: which types a column takes, the errors for a value that doesn't fit, and `NOT NULL`.
4. **Results.** The statement type ids are `0x3400` for a `MERGE` and those of `UPDATE` and `DELETE`; with them the Python connector's `rowcount` is the sum of the counts.

## Differences

- Every row of the table is written into new partitions, also the rows the statement doesn't change, and the joined rows are held in memory. Snowflake replaces only the partitions that hold changed rows.
- Each statement is its own version, written immediately, also inside a transaction; a `ROLLBACK` takes its change back out ([transactions](transactions.md)).
- A concurrent statement makes this one start again, so its expressions can be evaluated more than once; Snowflake locks the table instead.
- With `ERROR_ON_NONDETERMINISTIC_MERGE = FALSE`, and in an `UPDATE … FROM` by default, snowmock uses the first joined row that a clause takes. Snowflake doesn't define which one it uses, so the result can differ.
- Refused with `SNOWMOCK-0001`, where Snowflake has an answer (recorded unless marked):
  - a window function in a value of a `MERGE`. Snowflake computes it over all joined rows, also those of other clauses;
  - an aggregate in the values or the condition of a `WHEN NOT MATCHED` clause: `INSERT … VALUES (MAX(s.x))` adds a row on Snowflake. Elsewhere an aggregate fails as there, with `000979`, `002035` or `002083`, whose message is recorded for few forms;
  - a `LATERAL` subquery in an `UPDATE` or a `DELETE` (`FLATTEN` works, and as the source of a `MERGE` it needs an alias);
  - a view as a source, which is `002003`;
  - a number or a text among the conditions that `AND`, `OR` and `NOT` join (`where 1 and id = 2`), which Snowflake reads as a boolean;
  - a random value or a sequence in a clause's `AND` condition, which is computed more than once. Snowflake accepts a sequence there (recorded);
  - in a `MERGE` with a `WHEN NOT MATCHED` clause, a subquery in `ON` that depends on the source's columns (`exists (select 1 from u where u.id = s.id)`), or one beside a source with a random value or a sequence (not recorded). A subquery that depends on the target, or on neither, works. One that names a source column without its table isn't recognised and fails in the engine, which can be `000904`;
  - `MERGE … WHEN NOT MATCHED BY SOURCE` or `BY TARGET` (not recorded);
  - `TIMESTAMP_TZ` columns with data, Time Travel and `SAMPLE` on either side, as in a `SELECT`.
- snowmock accepts what Snowflake refuses in two places: `WHEN MATCHED AND 1` runs, where Snowflake fails with `001044`; and an `UPDATE` clause's value isn't computed for a row that the clause's `AND` excludes, where Snowflake can fail on it.
- In a `MERGE` with a `WHEN NOT MATCHED` clause the conditions of `ON` don't guard each other: `on s.k = 'n' and s.v::int = t.id` can fail for a row whose `k` isn't `'n'`. What Snowflake does there isn't recorded.
- Messages, where the code is the same:
  - an expression that fails while an `UPDATE` or an `INSERT` computes a new value (`set n = 1 / 0`, `s::int`) isn't reported as `DML operation to table … failed on column …`. A value that doesn't fit its column is;
  - a number literal is `NUMBER(38,0)` in `002023`, where Snowflake counts its digits;
  - `002034` shows only constants and columns, the rest as `...`, and has no length for a text column;
  - `002031` and `000904` have no position.
- The query has columns of its own whose names begin with `__SNOWMOCK_`. A statement that reads one fails with `000904`, as on Snowflake, also where its table has a column of that name.
- A bind of a `MERGE` that isn't set is reported as `:n` with its position (`Bind variable :2 not set.`), also when the statement has `?`.
- A describe-only request checks the table and the columns of the clauses, not the source or the expressions.

## Recorded on Snowflake

Run on 2026-12-25 against Snowflake 10.44 (AWS), in stored procedures with caller's rights so that statements share a session. `crates/service/tests/recorded/` holds every statement with its answer, and a test replays them; a line `snowmock:` there marks each difference above.

- **Results**: one count for each kind of action the statement names, in the order inserted, updated, deleted; zeros when nothing changes. Each is `NUMBER(19,0)` and not nullable. A target row counts once, also when `ERROR_ON_NONDETERMINISTIC_MERGE` is off and several source rows change it.
- **Several source rows for one target row**: `100090` (`42P18`), `Duplicate row detected during DML action` and `Row Values: [1, "a"]`, also when all would write the same value. The row is shown as it is stored: a number without its point, a date as days since 1970, a time or timestamp as units of its scale, a float with six digits, texts without escapes. Two source rows that both delete, or of which a clause's `AND` leaves one, are fine.
- **Clauses**: one after a clause of its kind without `AND` is `002045`, `Unreachable merge case.`; `WHEN NOT MATCHED THEN UPDATE` or `DELETE` is `002048`, `WHEN MATCHED THEN INSERT` is `002047` (all `42601`). No `WHEN` at all, `MERGE` without `INTO` and `SET (a, b) = …` are syntax errors.
- **`WHEN NOT MATCHED`** reads the source only: names that both sides have are the source's, one of the target is `000904`. Its values and conditions are computed only for source rows without a target row.
- **Conditions** of a clause are read in order, and one can guard the next. `WHERE id = 1 AND v::INT = 2` doesn't fail for the other rows' `v`.
- **`ALL BY NAME`** compares names exactly. Another number of columns is `002032` (`21000`), a missing one `002033`; types are converted.
- **Names**: a name both sides have is `002028`; a column set or inserted twice is `002025` (`42S21`); two tables or subqueries of one name are `002027`, also the target itself without an alias. `SET t.v = …` works with the table's name or alias, not with its schema.
- **Sources**: `UPDATE` and `DELETE` take several, with any join, and `WHERE` can have subqueries. A join as the source of a `MERGE` is `000989`. A subquery works in `ON` and in every clause.
- **Window functions**: `090026` (`0A000`) anywhere in an `UPDATE`; `002063` in a condition of a `DELETE` or a `MERGE`.
- **New values**: errors begin with `DML operation to table <name> failed on column <column> with error:`. Too long a text is `100078`, a number out of range `100046` (`22003`), or `100039` when it comes as a text, NULL in a `NOT NULL` column `100072`. A type that the column doesn't take is `002023` before any row is read: a number for a date, a boolean for a number.
- **`UPDATE … FROM`**: the second count is the number of updated target rows that joined more than one source row. Without `WHERE` every row is updated.
- **Views** as the target are `001759`.
- **`DEFAULT`** as a value is the column's default or NULL, also in `UPDATE … SET` and in brackets; in an expression it is `000904`.

## Not verified against Snowflake

- [ ] A describe-only request for a `MERGE` through a driver. snowmock: the count columns, and nothing is written.
- [ ] `Bind variable … not set` in a `MERGE` with `?`: the position and the name.
- [ ] How `100090` shows a `VARIANT`: Snowflake writes its internal bytes, snowmock the JSON text.
- [ ] Which row `100090` shows when several target rows are ambiguous. snowmock: the first in the join's order.

## Try it

```sql
CREATE TABLE stock (id INT, qty INT, note STRING DEFAULT 'new');
CREATE TABLE delivery (id INT, qty INT);
INSERT INTO stock (id, qty) VALUES (1, 5), (2, 0);
INSERT INTO delivery VALUES (1, 3), (2, -1), (3, 7);
MERGE INTO stock t USING delivery d ON t.id = d.id
  WHEN MATCHED AND d.qty < 0 THEN DELETE
  WHEN MATCHED THEN UPDATE SET qty = t.qty + d.qty
  WHEN NOT MATCHED THEN INSERT (id, qty) VALUES (d.id, d.qty);   -- 1 inserted, 1 updated, 1 deleted
SELECT * FROM stock ORDER BY id;                                  -- (1, 8, new), (3, 7, new)
```
