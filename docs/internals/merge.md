# MERGE, UPDATE … FROM and DELETE … USING (fidelity L2)

## How Snowflake does it

`MERGE INTO <target> USING <source> ON <condition>` joins a table with a source, a table or a subquery, and changes the table by what the join finds ([MERGE](https://docs.snowflake.com/en/sql-reference/sql/merge)):

- **`WHEN MATCHED [AND …] THEN UPDATE SET … | DELETE`** acts on a target row that the condition joins with a source row. Its expressions read both rows.
- **`WHEN NOT MATCHED [AND …] THEN INSERT [(columns)] VALUES (…)`** makes a new row from a source row that the condition joins with no target row. Its expressions read the source only.
- A statement has any number of clauses. A row goes to the first clause of its kind whose `AND` condition holds, and stays as it is when none does. A clause without `AND` must be the last of its kind, or the statement is an error.
- **The result** is one row with a count for each kind of action the statement names, in this order: `number of rows inserted`, `number of rows updated`, `number of rows deleted`. A statement with only `UPDATE` clauses has only the second.
- **Several source rows for one target row.** The statement is still well defined when all of them delete the row, or when exactly one of them is taken by a clause. When two would update it, or one would update and another delete it, the session parameter [`ERROR_ON_NONDETERMINISTIC_MERGE`](https://docs.snowflake.com/en/sql-reference/parameters#error-on-nondeterministic-merge) decides: an error by default, otherwise one of the source rows is used, and which one isn't defined.
- Source rows without a target row are each inserted, also when they are equal.
- `UPDATE ALL BY NAME` and `INSERT ALL BY NAME` pair the columns of both sides by name.

`UPDATE` and `DELETE` can join their table with another source too ([UPDATE](https://docs.snowflake.com/en/sql-reference/sql/update), [DELETE](https://docs.snowflake.com/en/sql-reference/sql/delete)):

- **`UPDATE t SET … FROM s WHERE …`** updates the rows of `t` that the `WHERE` joins with a row of `s`, and the new values can read that row. A target row that joins several rows is *multi-joined*: by default one of them is used, and which isn't defined; with the session parameter [`ERROR_ON_NONDETERMINISTIC_UPDATE`](https://docs.snowflake.com/en/sql-reference/parameters#error-on-nondeterministic-update) on, the statement fails. The result's second column, `number of multi-joined rows updated`, counts these target rows.
- **`DELETE FROM t USING s WHERE …`** deletes the rows of `t` for which the `WHERE` holds with at least one row of `s`. Each is deleted once.
- Both take several sources, separated by commas.

Like `UPDATE` and `DELETE`, a `MERGE` never edits a partition: it writes new ones for the rows it changes ([micro-partitions](micro-partitions.md)).

dbt's incremental models send this statement: `merge into <model> as DBT_INTERNAL_DEST using <temporary relation> as DBT_INTERNAL_SOURCE on (…) when matched then update set … when not matched then insert (…) values (…)`.

## How snowmock does it

A `MERGE` is copy-on-write like [`UPDATE` and `DELETE`](micro-partitions.md#update-delete-and-truncate): the statement becomes a query, the engine writes the table's next version from the query's rows, and the catalog swaps the table's list of partitions.

1. **`snowmock-sql`** (`merge.rs`) writes the query: a full outer join of the target with the source on the statement's condition. It has a row for every pair the condition joins, for every target row without a source row, and for every source row without a target row.
   - Both sides are read through a subquery that carries the side's alias, or the table's name. The target's adds `__SNOWMOCK_ROW`, the number of the row (`row_number() OVER ()`); the source's adds `__SNOWMOCK_SOURCE`, which is true. A side that has no row in a joined row gives NULL there, which is how the query tells matched rows from the others.
   - `__SNOWMOCK_CLAUSE` is the index of the clause that takes the row: a `CASE` over the clauses of the row's kind, in order, so the first whose condition holds wins. A condition that is NULL doesn't hold.
   - Each new value of an `UPDATE` clause is a column `CASE WHEN <clause index> = n THEN <value> END`. It is computed only for the rows its clause takes, so `update set v = 1 / s.n` under `when matched and s.n <> 0` never divides by zero.
   - **A `WHEN NOT MATCHED` clause reads the source alone.** dbt writes `insert ("ID", "V") values ("ID", "V")`, without a qualifier, and means the source's columns, although the target has them too. So the conditions and the values of these clauses are computed inside the subquery that reads the source, where the target isn't in scope: `__SNOWMOCK_INSERT` is the index of the first such clause whose condition holds, and each value is a column `CASE WHEN <that index> = n THEN <value> END`. The join passes them on.
   - The clause's conditions appear in every value column, so the statement's expressions are used more than once. Each `?` therefore first gets the position it has in the statement and is written `:n`.
   - `merge into t using src s on t.id = s.id when matched then update set v = s.v when not matched then insert (id, v) values (s.id, s.v)` becomes, with `u` for the index of the matched clause (`CASE WHEN "T"."__SNOWMOCK_ROW" IS NULL THEN NULL WHEN "S"."__SNOWMOCK_SOURCE" THEN CASE WHEN true THEN 0 END END`) and `i` for that of the other kind (`CASE WHEN true THEN 1 END`):
     `SELECT "T".*, "S"."__SNOWMOCK_SOURCE", CASE WHEN "T"."__SNOWMOCK_ROW" IS NULL THEN "S"."__SNOWMOCK_INSERT" ELSE u END AS "__SNOWMOCK_CLAUSE", CASE WHEN u = 0 THEN "S"."V" END AS "__SNOWMOCK_SET_0", "S"."__SNOWMOCK_SET_1", "S"."__SNOWMOCK_SET_2" FROM (SELECT *, row_number() OVER () AS "__SNOWMOCK_ROW" FROM "T") AS "T" FULL JOIN (SELECT *, true AS "__SNOWMOCK_SOURCE", i AS "__SNOWMOCK_INSERT", CASE WHEN i = 1 THEN "S"."ID" END AS "__SNOWMOCK_SET_1", CASE WHEN i = 1 THEN "S"."V" END AS "__SNOWMOCK_SET_2" FROM "SRC" "S") AS "S" ON "T"."ID" = "S"."ID"`
   - The query goes through `SqlQuery` like any `SELECT`, so names, casts, subqueries, session variables and binds behave the same.
2. **`snowmock-service`** (`data_exec/merge.rs`, `run_merge`) loads the table, maps each clause's columns to the table's (`000904` for one it doesn't have), and tells the engine which value column belongs to which column of which clause.
   - An `INSERT` gives every column it doesn't name, or names with `DEFAULT`, the column's default. The default's expression is added to the query as one more column, as `INSERT` does it.
   - `ERROR_ON_NONDETERMINISTIC_MERGE` is read from the session.
   - As for `UPDATE`, the new version replaces the one the statement read only if that is still the current one; otherwise the statement starts again. A statement that changes no row writes nothing.
3. **`snowmock-exec`** (`merge.rs`, `Engine::merge_as`) runs the query and decides what becomes of each target row, which it knows by its number:
   - no joined row with a clause: the row stays, once, however many source rows it joined;
   - `DELETE` in one or more joined rows and nothing else: the row is left out;
   - `UPDATE` in exactly one joined row and nothing else: the row gets the new values, cast to their columns' types with `INSERT`'s casts and errors;
   - anything else, two updates or an update and a delete: `100090`, or with the parameter off the first joined row that has a clause is used.
   - Every joined row without a target row that an `INSERT` clause takes becomes a new row.
   - The next version has the target's rows in their old order and then the new rows. `INSERT`'s NOT NULL check runs over all of it, and it is written through `PartitionStore::write`.
4. **Results.** One row with the counts of the kinds the statement names. The server reports the statement type id `0x3400`, with which the Python connector's `rowcount` is the sum of the counts.

### UPDATE … FROM and DELETE … USING

These two are a `MERGE` with one clause, and run through the same code (`merge.rs` in `snowmock-sql`, `update_from` and `delete_using`):

- `update t set v = s.v from s where t.id = s.id` is `merge into t using s on t.id = s.id when matched then update set v = s.v`, and `delete from t using s where t.id = s.id` is the same with `then delete`. The `WHERE` becomes the join's condition; without one it is `TRUE`, and every target row joins every source row.
- The engine reports how many updated target rows had more than one joined row, for the result's second column.
- The service reads `ERROR_ON_NONDETERMINISTIC_UPDATE`, which is off by default, and returns the columns of an `UPDATE` or a `DELETE`. The statement type ids are theirs too.

## Differences

- A `MERGE` writes every row of the table into new partitions, also the rows it doesn't change, and holds the joined rows in memory. Snowflake replaces only the partitions that hold changed rows.
- A `MERGE` is its own version, written immediately, also inside a transaction; a `ROLLBACK` takes its change back out ([transactions](transactions.md)).
- A concurrent statement makes a `MERGE` start again, so its expressions can be evaluated more than once; Snowflake locks the table instead.
- With `ERROR_ON_NONDETERMINISTIC_MERGE = FALSE`, and in an `UPDATE … FROM` by default, snowmock uses the first joined row that a clause takes. Snowflake doesn't define which one it uses, so the result can differ.
- `UPDATE … FROM` and `DELETE … USING` take one source, a table or a subquery. Several sources (`from a, b`) and a join among them are refused with `SNOWMOCK-0001` (#420), and so is the target's own name as the source without an alias (`update t set … from t`); what Snowflake answers there isn't recorded.
- Refused with `SNOWMOCK-0001`, where Snowflake has an answer:
  - `UPDATE ALL BY NAME` and `INSERT ALL BY NAME` (#420);
  - a clause after one of its kind that has no `AND`: Snowflake has an error of its own for it. An action that doesn't fit its clause (`WHEN NOT MATCHED THEN UPDATE` or `DELETE`, `WHEN MATCHED THEN INSERT`) and a statement without `WHEN` are syntax errors here (`001003`), with the parser's message, not Snowflake's;
  - a subquery in a `MERGE`'s `ON` or in the `WHERE` of an `UPDATE … FROM` or a `DELETE … USING`, the condition that joins the two sides (#420). The engine doesn't plan one in an outer join's condition. A subquery works in a value, in a clause's `AND` condition and in the source, where such a filter can go instead;
  - a window function in `ON`, in a condition or in a value: it would be computed over all joined rows, not over those its clause takes. One inside a subquery there is the subquery's own, and is fine;
  - an `UPDATE` that sets one column twice, an `INSERT` that names one twice, and `SET (a, b) = …`;
  - a source that is neither a table nor a subquery (a table function, a join), and a source with the target's name and no alias (`merge into t using t`);
  - `MERGE` without `INTO`;
  - `VARIANT`, `OBJECT`, `ARRAY` and `TIMESTAMP_TZ` columns with data, views, Time Travel and `SAMPLE` on either side, as in a `SELECT`.
- The values of an `INSERT` clause, and the condition after `WHEN NOT MATCHED AND`, are computed for every source row, also for one that turns out to be matched and isn't inserted. A value that fails for such a row (`values (s.d::date)` where a matched row's `d` isn't a date) fails the statement, where Snowflake may not look at it.
- An `INSERT` value or a `WHEN NOT MATCHED AND` condition that names a column of the target (`values (t.v)`) fails with `000904`, as a column that doesn't exist; Snowflake's error for it isn't known.
- A subquery source without an alias is called `__SNOWMOCK_USING` inside the query.
- The query uses the names `__SNOWMOCK_ROW`, `__SNOWMOCK_SOURCE`, `__SNOWMOCK_INSERT`, `__SNOWMOCK_CLAUSE` and `__SNOWMOCK_SET_<n>`. With a column of such a name in the target or the source, a `MERGE` can fail; it then changes nothing. It never reads the wrong column.
- A bind that isn't set is reported as `:n` with its position (`Bind variable :2 not set.`), also when the statement has `?`.
- A describe-only request checks the table and the columns of the clauses, not the source or the expressions.
- A column's DEFAULT is computed for every joined row when an `INSERT` clause needs it, not only for the rows inserted. This shows only with a default that has an effect, and snowmock has none yet.

### Not verified against Snowflake

None of this was run on a real account. `scripts/record/cases/round1/12_merge.sql` holds the statements; this is what snowmock answers today.

- [ ] The result columns for each mix of clauses (case `merge.result_columns`). snowmock: as the documentation shows them, each `NUMBER(38,0)` and not nullable; a statement that changes nothing returns zeros.
- [ ] The error for a target row that several source rows change (`merge.duplicate_source_default`). snowmock: `100090` (`42P18`), `Duplicate row detected during DML action`. The real message goes on with the row's values.
- [ ] Two source rows that would write the same value: `MERGE INTO m5 USING m5_src s ON m5.id = s.id WHEN MATCHED THEN UPDATE SET v = 'same'`. snowmock: `100090`.
- [ ] One of two source rows left by `WHEN MATCHED AND s.v = 'X'`, and two source rows that both delete. snowmock: 1 row updated; 1 row deleted.
- [ ] `ERROR_ON_NONDETERMINISTIC_MERGE = FALSE` (`merge.duplicate_source_allowed`): the counts. snowmock: each target row counts once.
- [ ] A clause after one without `AND`, no `WHEN` clause, and the kinds of action that don't fit their clause (`merge.clause_order_errors`). snowmock: `SNOWMOCK-0001`, or `001003` where the parser refuses the statement.
- [ ] `INSERT` forms (`merge.insert_forms`): too few values (snowmock: `002020`, `Insert value list does not match column list expecting 3 but got 2`), `DEFAULT` as a value (the column's default), a value that reads the target (`000904`), an unknown column (`000904`).
- [ ] Names without a qualifier in a `WHEN NOT MATCHED` clause (`merge.insert_scope`): `INSERT (id, v) VALUES (id, v)` where both sides have `id` and `v`. snowmock: the source's columns, which is what dbt relies on. And a value that fails for a matched source row: `MERGE INTO m11 USING m11_src s ON m11.id = s.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (s.id, s.v::INT)`. snowmock: `100038`, although no row with such a value would be inserted.
- [ ] `UPDATE ALL BY NAME` and `INSERT ALL BY NAME` (`merge.by_name`). snowmock: `SNOWMOCK-0001`.
- [ ] NULL keys (`merge.null_keys`). snowmock: `ON t.id = s.id` matches no NULL, so the source's row is inserted; `IS NOT DISTINCT FROM` matches.
- [ ] `ON` that is a constant or names one side only, and the target as its own source (`merge.on_variants`). snowmock: `ON TRUE` with one source row updates every row; `ON 'abc'` fails in the engine.
- [ ] Conversions (`merge.casts_and_constraints`). snowmock: `INSERT`'s errors `100038`, `100074`, `100072`; `'2.25'` into `NUMBER(4,1)` is `2.3`.
- [ ] Names (`merge.errors`): an unqualified column that both sides have (snowmock: `002028`), a target qualified in `SET` (`SET m10.v = …`, `SET t.v = …`: accepted), `MERGE` without `INTO` (`SNOWMOCK-0001`), an aggregate in `VALUES` (fails in the engine).
- [ ] `MERGE INTO t USING t ON …` without an alias. snowmock: `SNOWMOCK-0001`.
- [ ] A window function in a value or a condition: `MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN UPDATE SET v = RANK() OVER (ORDER BY s.id)`. snowmock: `SNOWMOCK-0001`.
- [ ] `UPDATE … FROM` (`update.from_single_match`, `update.from_multiple_matches` in `11_update.sql`). snowmock: the second count is the number of updated target rows that joined more than one source row (the documentation's example agrees: 1 and 1); with `ERROR_ON_NONDETERMINISTIC_UPDATE = TRUE` the error is `MERGE`'s `100090` (`42P18`), also when every joined row would write the same value; `UPDATE u7 SET v = v FROM u7_src WHERE …` fails with `002028`; without `WHERE` every row is updated and multi-joined.
- [ ] `DELETE … USING` (`delete.using`, `delete.using_more` in `10_delete.sql`). snowmock: a row that joins several source rows counts once; an empty source deletes nothing, also without `WHERE`.
- [ ] A describe-only request for a `MERGE`. snowmock: the count columns, and nothing is written.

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
