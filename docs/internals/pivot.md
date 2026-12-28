# PIVOT and UNPIVOT

Recorded on Snowflake 2026-12-26 (#654).

## How Snowflake does it

[`PIVOT`](https://docs.snowflake.com/en/sql-reference/constructs/pivot) follows a table or a subquery and turns the values of one column into columns:

- The result has the source's other columns, in their order, then one column per value. The rows are grouped by the other columns. Without other columns there is one row, also over no rows.
- The grammar has one aggregate of one column (`SUM(amount)`): `SUM(amount + 1)`, `SUM(amount) + 1`, `COUNT(*)`, `COUNT(DISTINCT x)` and two aggregates are syntax errors. So is `FOR (a, b)`.
- A value matches the rows as `IS NOT DISTINCT FROM` does: `NULL` takes the rows without a value.
- Without an alias a column is named as the value is written: `'JAN'` with its quotes (a quote inside doubled), `NULL`, `TRUE`, and a number in its shortest form (`1.50` is `1.5`, `1e2` is `100`, `-0` is `0`). With an alias it has the alias. An alias of the aggregate is added after `_`, inside the quotes of a string: `'JAN_TOTAL'`, `J_TOTAL`.
- Two values that give one name fail with `001085`. A value can be named like a grouped column: the result then has the name twice.
- A source column whose name has a quote is shown in double quotes (`"'JAN'"`), as after two pivots.
- `DEFAULT ON NULL (x)` is used where the aggregate is `NULL`; `x` can't read a column (`001144`).
- An alias after the clause can list new names for the first columns (`AS p (e, j)`); more names than columns is `001087`.
- Besides the aggregates of one argument that are common (`SUM`, `MAX`, `ARRAY_AGG`, ...), it takes `APPROX_COUNT_DISTINCT`, `HLL`, `APPROX_TOP_K`, `VARIANCE_POP`, `VARIANCE_SAMP`, `ARRAY_UNIQUE_AGG`, `ARRAY_UNION_AGG`, `HASH_AGG` and the other names of the bit aggregates (recorded 2026-12-27, #766).
- `LISTAGG(x)` takes no delimiter, `DISTINCT` or order, and gives an empty string, not `NULL`, where no row has the value. `COUNT_IF(c)` gives 0 there, and `NULL` without rows. `ANY_VALUE` is no aggregate here (`001086`).
- A value of the list can be an expression, also one that reads a column of the source: it is compared row by row (`IN (v)` takes the rows where the key equals `v`). Without an alias the column is named as Snowflake writes the expression: an operator or a call that is an operand is in brackets (`2*3+1` is `(2 * 3) + 1`), other brackets go, names are in upper case, and a cast is `CAST(x AS <full type>)`. A value that is a column with the name of a grouped one is numbered (`V_1`).
- Recorded 2026-12-28 (#766): a call keeps its name (`SUBSTR` and `SUBSTRING` as written, `TRIM(x, c)`), `CURRENT_DATE` gets `()`, `DATE '…'` is `TO_DATE('…')` and `TIMESTAMP '…'` is `TO_TIMESTAMP('…')`, `TRY_CAST` leaves out its type (`TRY_CAST('1')`), and `CASE` is a call of its parts in order with the `ELSE` last, `null` without one.
- A function that is no aggregate fails with `001086`, an unknown column with `000904`.
- `IN (ANY [ORDER BY <column>])` takes the values that the source holds, `NULL` too; `IN (<subquery>)` those of the subquery's one column (`001145`), each once. An ordered subquery has to be `SELECT DISTINCT` (`001150`), and `ANY` can only be ordered by column names (`001149`). Ordered by another column than the pivoted one, the values come in the order of their first rows in the source sorted so (recorded 2026-12-27, #766). Without values and without other columns the statement fails with `001146`; with other columns the result has only those.
- The values are read when the statement runs, also through a view: reading a view over `ANY` is `002057` once the data gives another number of columns ([views](views-and-ctas.md), recorded 2026-12-27).
- Values from the data are named like literals: strings in quotes, with `'` and `\` doubled, numbers in their shortest form, `TRUE`, `NULL`, and dates as `'2024-01-01'`. Recorded 2026-12-27 (#766):
  - a float as Java writes a double, without quotes (`1.5`, `100.0`, `1.0E7`, `9.0E-4`, `NaN`, `-Infinity`);
  - a time in quotes with nine digits (`'01:02:03.000000000'`);
  - a timestamp in quotes as `'2024-01-02 03:04:05.000000000Z'`, which for `TIMESTAMP_LTZ` is the time in UTC; a `TIMESTAMP_TZ` adds `tz=` and its offset in minutes plus 1440;
  - binary as `X'00FF'`, and the alias of the aggregate follows the quotes of this one;
  - a semi-structured value as its JSON text, mostly in quotes.

[`UNPIVOT`](https://docs.snowflake.com/en/sql-reference/constructs/unpivot) turns columns into rows:

- The result has the columns that aren't listed, then the name column and the value column. Each row of the source gives a row per listed column; without `INCLUDE NULLS` those with a `NULL` value are left out.
- The name column is a `VARCHAR` of the column's name, or of its alias in the list (`b AS cee` gives `CEE`, `b AS "Bee"` gives `Bee`). A string as alias, a qualified column and an expression are syntax errors.
- The listed columns have to be of one type, with the same precision and scale (`001090`). Strings of other lengths are one type; the value has the longest.
- A new column named like any column of the source fails with `002025`.
- A column listed twice gives its rows twice. Listing a name that the source has twice fails with `002028`.
- `VARIANT`, `OBJECT`, `ARRAY` and `BINARY` columns work like others. Times and timestamps of different scales are different types.
- An alias after the clause can rename the first columns; names beyond the columns are ignored.

## How snowmock does it

For `ANY` and subqueries the service first runs a query for the values (`dynamic.rs`), which reads the `WITH` queries in scope, and puts them in as a list.

`crates/sql/src/pivot.rs` then replaces the clause with a subquery: the other columns, and per value the aggregate over `CASE WHEN <column> IS NOT DISTINCT FROM <value> THEN <argument> END`, with `GROUP BY` of the other columns. The columns of the source have to be known for that, so `using.rs`, which already follows them through subqueries, joins and `WITH` queries, calls it.

`unpivot.rs` joins the source with one row per listed column, holding its place and name, and `snowmock_unpivot` (`crates/exec/src/unpivot.rs`) picks the value of that column. The function checks the types while the query is planned.

## Differences

- Without `ORDER BY`, the values of `ANY` and of a subquery come in ascending order with `NULL` last. Snowflake's order then isn't guaranteed.
- Random values and sequences in the source or a `WITH` query it reads are refused with `ANY` and subqueries, whose values are read apart from the rows.
- Describing a statement whose values depend on a bind that isn't given reads them with `NULL`: it can report fewer columns, or fail with `001146`.
- A subquery of the `IN` list can have a `WITH` here, a syntax error on Snowflake (recorded 2026-12-27), but not of a name that a `WITH` around the `PIVOT` has.
- A view over `ANY` or a subquery describes the columns that its data gave when it was described.
- Number literals in a subquery that `UNPIVOT` reads are of one type here (`SELECT 1 a, 100 b`), where Snowflake gives each the precision of its digits and fails.
- The rows of `UNPIVOT` can come in another order without an `ORDER BY`.
- Not supported (`SNOWMOCK-0001`):
  - `IN (ANY …)` and `IN (<subquery>)` over semi-structured values, and a subquery that is a `UNION` or another set operation (a syntax error on Snowflake for a `UNION`);
  - a source whose columns aren't known (a table function's);
  - `HASH_AGG`, which snowmock doesn't have;
  - a value without an alias whose name isn't made here: a unary operator on anything but a number, `!=` and `<>`, `NOT`, `LIKE`, `IN`, `BETWEEN`, `IS`, a cast to a semi-structured type, `INTERVAL`, `EXTRACT` and functions other than those in `pivot_values.rs`. With an alias each runs;
  - several aggregates, `FOR (a, b)` and other forms that are syntax errors on Snowflake.
- `ARRAY_UNION_AGG(DISTINCT x)`, a syntax error on Snowflake, runs as `ARRAY_UNION_AGG(x)`.
- `FLOAT` zeros in the data of `ANY` or a subquery (recorded 2026-12-27): Snowflake names their one column by the zero it met first, `0.0` or `-0.0`, or by the one that `ANY ORDER BY k` sorts first (`-0.0` ascending, `0.0` descending). Under `ANY ORDER BY k` it can then give `NULL` for that column, also when the data has both zeros. snowmock gives the rows of both, and names the column `0.0`; only a subquery that neither groups nor deduplicates (no `DISTINCT` or `GROUP BY`, also inside it) names it by the first zero, as Snowflake does. `-0.0::FLOAT` is a negative zero here and 0 on Snowflake, which shows in that name.
- A `BOOLEAN` column can't be matched with strings (`IN ('true')`), which fails: the engine doesn't compare them, in a `WHERE` neither.
- `COUNT_IF` in a `PIVOT` has the type of `COUNT_IF` elsewhere here (Snowflake: `NUMBER(13,0)`), and `SUM(IFF(c, 1, 0))`, a syntax error there, runs as it.

## Try it

```sql
create table s (emp int, month varchar, amount number(10,2));
insert into s values (1, 'JAN', 10), (1, 'FEB', 20), (2, 'JAN', 5);
select * from s pivot (sum(amount) for month in ('JAN', 'FEB') default on null (0));
select * from (select 1 as id, 2 as a, 3 as b) unpivot (v for n in (a, b));
```
