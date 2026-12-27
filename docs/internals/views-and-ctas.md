# Views, `CREATE TABLE … AS SELECT` and `CREATE TABLE … LIKE` (fidelity L2)

## How Snowflake does it

- **Views.** A view is a named query. `CREATE VIEW` compiles the query once, to check it and to fix the view's columns, and stores its text. A statement that reads the view is compiled with the view's query in the place of the reference, so the view always shows the tables as they are now and has no rows of its own.
  - Unqualified tables, views and stages in the view's query belong to the view's own schema, not to the session that reads the view. A sequence is the exception: `seq.NEXTVAL` is looked for in the schema of the session that *reads* the view, and fails with `000904` when it isn't there.
  - `$name` in a view is the value the variable has when the view is read, and it must be set when the view is created (`002211`). A `?` is refused (`002210`).
  - The view keeps the number of its columns. When its query comes to give another number, as when a table under a `SELECT *` view gets or loses a column, every query of the view fails with `002057`, also one that names an old column, until the table is as before or the view is created again. A view whose query is a lone `*` (or `t.*`) over one relation, without a column list and without `ORDER BY`, is `002334` when the names of the columns change (a rename, another order). Joins, unions, a column list and `SELECT *, 1` take the new names. New types are followed.
  - A view over something that is gone fails with `002037`, and the message of each view around it is put in front: `Failure during expansion of view 'X2': … Failure during expansion of view 'X1': …`.
  - A `TEMPORARY` view (also `VOLATILE`) belongs to its session. It has a name of its own beside a permanent view or table and hides it from every statement: a `SELECT` and a view that names it read the temporary view, `DROP VIEW` and `ALTER VIEW` take it first, and `INSERT` or `DROP TABLE` fail as for any view. `SHOW` lists it alone under its name (`SHOW TABLES` still lists a hidden table), `INFORMATION_SCHEMA` lists both. It goes with its session or schema, stays out of a clone, and `GET_DDL` doesn't say that it is temporary. A temporary table and a temporary view can't share a name (`001998`). One made over a view of its name with a query of that name reads itself, and fails when read (`002037`).
  - A view shares its namespace with tables (not with temporary ones): creating one over the other is `001998` (`Object 'T' already exists as TABLE`), with `OR REPLACE` and `IF NOT EXISTS` too, and `DROP TABLE` of a view or `DROP VIEW` of a table is `002203`, with `IF EXISTS` too. It can't be the target of `INSERT`, `UPDATE`, `DELETE` or `MERGE` (`001759`).
  - A secure view hides its text from other roles and gives up some optimisations; its rows are the same.
- **`CREATE TABLE … AS SELECT` (CTAS).** The table gets one column for each column of the query, with the query's names and result types, and the query's rows, in one step: a failed query leaves no table. Every column takes NULL, also one that comes from a `NOT NULL` column; a text is `VARCHAR(16777216)` at most and a binary `BINARY(8388608)`, also when the source's column is declared longer. Defaults, keys and comments don't come along. A list of names after the table's name renames the columns; with types it also converts them, and an item may have a name alone beside others with types. `OR REPLACE` swaps the new table in, and the query may read the table it replaces.
- **`CREATE TABLE … LIKE`.** The new table has the source's column definitions, keys (a named one keeps its name, and `RELY` comes along, but not a key's own comment; recorded 2026-12-26) and clustering, and no rows. An `AUTOINCREMENT` column begins again at its start. The table's comment and grants don't come along. A view can be the source too: its columns' types, nullability and comments come along. Nothing connects the two afterwards.
- **Transactions.** Each of these statements commits the open transaction once it has compiled, also when its query then fails on a value. One that doesn't compile, or finds its table there, leaves the transaction open. The same goes for other DDL that fails to compile, such as `DROP TABLE` of nothing, and for a `CREATE … IF NOT EXISTS` that finds its object; a `DROP … IF EXISTS` of nothing and `ADD COLUMN IF NOT EXISTS` commit (recorded 2026-12-26). snowmock tells this before it commits (`catalog_exec/unchanged.rs`).

References: [CREATE VIEW](https://docs.snowflake.com/en/sql-reference/sql/create-view), [Overview of views](https://docs.snowflake.com/en/user-guide/views-introduction), [CREATE TABLE](https://docs.snowflake.com/en/sql-reference/sql/create-table) (the sections on `AS SELECT` and `LIKE`).

## How snowmock does it

### Views

A view stays a [generic object](generic-objects.md): `CREATE VIEW` stores the text after the view's name and its leading `KEY = value` properties as the object's *definition*. The text is cut from the statement exactly as it was written, comments and the quoting of every string literal included, and is not parsed. The statement's tokens are read to find where that text starts and ends. `CREATE VIEW` then plans the query without storing anything (`check_view` in `catalog_exec.rs`), and raises only the errors listed under Differences; any other outcome creates the view. So a literal means in the view what it means in a plain `SELECT`, and `SHOW VIEWS`, `ALTER VIEW` and `DROP VIEW` work as for every generic type. What is new is that a query can read it. The design is Snowflake's: the view's query replaces the reference before the statement is planned. The engine never hears of views.

1. **Finding views (`snowmock-service`, `data_exec.rs`).** `prepare` resolves each name of a query against the session, as before. A name that is no table is looked up as a `VIEW` object (`with_views`). Without one the statement fails with `002003` as before. A temporary table wins over a view of the same name, and so does a table left beside one by an earlier version; a temporary view wins over a table, which `Recording` doesn't show then.
2. **Reading a definition (`snowmock-sql`, `views.rs` and `generic.rs`).** `view_definition` splits the stored text into an optional column list (`(a, b)`, each name with an optional `COMMENT`, in quotes or in `$$`), `COMMENT = '…'`, `COPY GRANTS` and the query after `AS`, and compiles the query like any other into a `SqlQuery`. A query over staged files is `SNOWMOCK-0001`. Its computed columns are named from the view's own text. Any other clause (a policy, a tag) is `SNOWMOCK-0001`.
3. **Expanding (`snowmock-service`, `views.rs`).** `Views::expand` works through a query's names:
   - `SqlQuery::qualified` rewrites every table reference to its full name. For the statement these are the names the session resolved; for a view's query they are built from the view's own database and schema, which is how a view reads the same tables from any session.
   - A name in an `INFORMATION_SCHEMA` is left to the next step, which computes its rows ([information schema](information-schema.md)). So are the names that stand for the table a `MERGE` changes and for staged files, which no catalog knows.
   - A name that is a view is expanded the same way first, so a view can read views. The list of views being read stops a view that reads itself through others. A count stops a statement that reads too many: every query that is worked through (the statement, then each definition) adds one for each view it names, however often it names it, and more than 1,000 in all is `SNOWMOCK-0001`. A view that two definitions name is read and counted for each of them.
   - `SqlQuery::with_views` replaces each reference to a view by a subquery in `FROM`: `FROM v` becomes `FROM (<the view's query>) AS "V"`, and `FROM v AS x` keeps `x`. The view's column list becomes the alias's column list. A subquery's name has one part, and the engine takes `mart.orders.id` for a column of any subquery `orders`. So where a name of more than one part, or another relation of the same last part, could be meant, a view without an alias gets its whole name as its alias (`"SHOP.RAW.ORDERS"`), and each qualifier that means the view, found from the nearest `FROM` outwards, is written with it. The engine keeps the `WITH` names of a statement and of its subqueries in one namespace, so the CTEs of the view's query get new names (`VIEW_CTE_1`, `VIEW_CTE_2`, …; a number the statement uses itself is skipped) each time the view is put in, and a reference to one keeps the old name as its alias. A view's `WITH` names can therefore be those of the statement that reads it, of another view, or of the same view read twice. Renaming is safe because every table has its full name by then: a name of one part in the view's query is a CTE.
   - The result is checked against the [statement limits](statement-limits.md) again, since a view adds depth that the statement's text didn't show.
4. **Rendering and running.** The expanded query reads tables only. The rest of `prepare` goes on with it as with any statement: it loads each table once, also one that both the statement and a view read, or that the statement changes, renders the SQL and hands both to the engine, exactly as for a statement that had the subquery written out. Wildcards, repeated names and `USING` joins over a view therefore behave like those over a subquery with an alias.

All of step 3 and the rendering run on a thread with a statement-sized stack of its own, because a short `SELECT * FROM v` can turn into a deep query. `Expanded` keeps the query and also drops it there. A view that the statement names and that has a long definition also takes a turn in the lane for large statements.

A statement that writes to a view fails with `001759` before anything else is looked at (`check_is_table`).

A temporary view is kept in its session, not in the catalog, as a temporary stage is (`temporary.rs`). `Recording`, the store that a session's statements use, gives the temporary view for the name, and answers that there is no table of that name: each statement then treats the name as a view's, with the errors it has for one. `tables` still lists a hidden table, and `hidden_table`, `permanent_object` and `hidden_objects` reach what is behind, for the checks of `CREATE`, the lists of `INFORMATION_SCHEMA` and `CLONE`.

`DESCRIBE TABLE` and `DESCRIBE VIEW` take a table and a view alike, as recorded on 2026-12-26 (`describe_relation` in `data_exec.rs`). A view's columns are worked out when it is created, from the engine's plan of `SELECT * FROM <view>`, and kept with it (`typed.rs` in `snowmock-catalog`); `DESCRIBE`, `SHOW COLUMNS` and `INFORMATION_SCHEMA.COLUMNS` read that list, also after a table's column or the table is dropped, as Snowflake does. A view's column has no default, identity or key, and the comment of the view's column list only. A column is `NOT NULL` only when it hands on a `NOT NULL` column of a table, through views, subqueries, joins, a `FLATTEN` beside it, `GROUP BY` and `DISTINCT`; a constant, a `COUNT(*)`, a cast, a `UNION`, an `INTERSECT` and an `EXCEPT` are nullable (`stored.rs` in `snowmock-exec` follows the plan). dbt reads a temporary view this way to find new columns.

### `CREATE TABLE … AS SELECT`

`ddl.rs` compiles it to `Compiled::CreateTableAs` with the query as a `SqlQuery`. A list of names (`t (a, b) AS …`) is cut out of the text before parsing, because the parser reads a column only with a type. Only a parenthesis that comes right after the table's name, holds nothing but names and commas, and is followed by `AS` outside parentheses is that list: a parenthesis further on belongs to a clause or to the query. Blanks take the list's place in the text as it was written (one for each character, line breaks kept), so the rest of the statement, its string literals included, is unchanged and positions in errors stay right.

`CatalogExec::create_table_as` (`data_exec.rs`) reuses the paths of `SELECT` and `INSERT … SELECT`:

1. It checks the target first: an existing table is `002002`, or the "already exists" status with `IF NOT EXISTS`, before the query runs.
2. It binds and prepares the query (views included) and asks the engine to describe it. The result columns give the table its column names and types, the latter cut to the lengths above (`stored_type`). A text has the length that its expression has, or the longest: never that of a table's column which happens to have the name, as the engine's `columns` reported it before.
3. It numbers the columns (`Table::assign_column_ids`) and lets the engine run the query and write the partitions, as for an `INSERT … SELECT`, *before* the catalog changes. A query that fails leaves the catalog as it was, and `CREATE OR REPLACE TABLE t AS SELECT … FROM t` still reads the old partitions.
4. It creates the table with these partitions (`MetadataStore::create_filled_table`), as one change of the store that no other session's DDL or DML gets into. It takes the lock of every DDL statement (`sequence::hold`) only here, and for a moment before the query to check a list's defaults and keys, but not while the query runs: the query can take values of a sequence, which needs the same lock. A temporary and a permanent table can have one name: the rows go to the one that was created, also where the other hides it.

A list with types (`t (a INT NOT NULL, PRIMARY KEY (a)) AS …`, which dbt writes for a model contract) is the column list of a `CREATE TABLE`: types, nullability, defaults, `AUTOINCREMENT`, comments and keys. The query must have as many columns (`002026`). Its values are converted as by an `INSERT … SELECT`, with the same errors for a value that doesn't fit, except that a type which the column doesn't take is `001010` and not `002023`. The defaults and the keys are checked before the query is read, as on Snowflake, and resolved again when the table is stored. An `AUTOINCREMENT` column takes the query's values and still begins at its start. All this was recorded on 2026-12-26 (`tests/recorded/ctas_typed.txt`).

Both forms commit the open transaction first, as every DDL statement does (`stage_exec::transaction`). A replaced table loses its grants and its load history, and the new one belongs to the current role.

### `CREATE TABLE … LIKE`

`Compiled::CreateTableLike` copies the source table's columns in the catalog (`catalog_exec.rs`): names, types, nullability, defaults, comments, and the keys as constraints of the new table, with `RELY` and without their own comments. A key that no statement named gets a new system name. Column ids start again from 1, and an identity column at its start. No partition is shared or copied.

## Differences

Compared with a real account on 2026-12-26. The statements and Snowflake's answers are in `crates/service/tests/recorded/create_table_as_and_like.txt`, `views.txt` and `view_forms.txt`, and for temporary views on 2026-12-27 in `temporary_views.txt`, which a test replays; an answer that differs is marked there.

Views:

- `CREATE VIEW` fails for a missing table (`002003`), an unknown column (`000904`), a variable that isn't set (`002211`), a bind (`002210`), a column list of another length (`002026`), a repeated name (`002025`), an expression without a name (`002022`) and a view that reads itself (`002094`). Other errors in the query are found when the view is read, so that a view using what only snowmock can't plan is still created; that includes a syntax error (`001003`), a view that reads itself through another, and a view over a view that fails. The check is skipped for a query that reads `INFORMATION_SCHEMA`, a `SNOWFLAKE…` database, `DIRECTORY(@…)`, or a stream, materialized view or other specialised table that snowmock only stores.
- `002057` and `002334` are raised when a statement reads the view (recorded 2026-12-27; up to v0.16.0 the view gave the columns that its query had then). Only a view whose query has a `*` is planned again for this, and only until it has been found to give its columns: the answer is remembered until a definition or a table's columns that it reads change (`view_memo.rs`). A view over a table function or a `PIVOT` is planned at each read. The message of `002334` lacks Snowflake's `at line L, position P`. `CREATE VIEW` over such a view fails the same way, as on Snowflake. Not recorded, and answered as for a lone `*`: `WHERE`, `LIMIT` and `GROUP BY` beside it. A `*` with `EXCLUDE` or `RENAME` of a column that is gone fails with another error than Snowflake's `001431`.
- A table and a view can't have one name (`001998`, `002002` for a rename), as on Snowflake. A catalog written by v0.14.13 or earlier can have both: a query then reads the table.
- A temporary table hides a view and a table of its name, also one that a view names, as on Snowflake (recorded 2026-12-26).
- A view that reads staged files can't be read here (`SNOWMOCK-0001`); Snowflake runs it. A `MERGE` whose source reads a sequence through a view or a function is `SNOWMOCK-0001`. `GETVARIABLE` of an expression in a view is `SNOWMOCK-0001`.
- A temporary view can't be renamed to the name of a temporary table or of another temporary view (`002002`); Snowflake renames it (recorded 2026-12-27).
- A permanent view that is made while a temporary view of its name exists has no columns in `INFORMATION_SCHEMA.COLUMNS`.
- A temporary view that an earlier version stored is still seen by every session, until it is dropped or replaced.
- A secure view is read like any view. A recursive view (`CREATE RECURSIVE VIEW`), a view with a policy or tag clause, and a reference with `SAMPLE`, `AT` or `BEFORE` are `SNOWMOCK-0001`. Snowflake runs the first and the last. Materialized views are still stored only.
- What only snowmock can't do in a view keeps its `SNOWMOCK-` code, with the view's name in front of the message.
- The position in an error about a view's column (`000904`) is one in the text of `CREATE VIEW` on Snowflake; snowmock's is always 0.
- What a subquery in `FROM` can't do, a view can't either: see the differences for wildcards and repeated names in [micro-partitions](micro-partitions.md) and [joins](joins.md).
- Where snowmock can't plan a view's query when it is created (a recursive view, one with a policy, a function or a table that is missing), and for a view made by a version before this was kept, its columns aren't listed, and `DESCRIBE` plans the query each time and fails like a `SELECT` from it. The types are those of a CTAS (below). `DESCRIBE VIEW … TYPE = STAGE` isn't supported.
- A view that has the name of a table, left by an earlier version, adds no columns to the lists.
- The columns that are listed are those of the `CREATE VIEW`; a view whose query gives others by now can fail to be read (`002057`, `002334`).
- A view created with v0.14.13 or earlier may have lost the quoting of its string literals (`'it''s'` was kept as `'it's'`, `'\\d'` as `'\d'`). Such a definition is not repaired: it fails when it is read, or reads the changed literal, until the view is created again.
- An error from the engine about a CTE of a view names it `VIEW_CTE_<n>`, not as the view wrote it.

`CREATE TABLE … AS SELECT` and `LIKE`:

- A CTAS column has the type that the `SELECT` reports here, so it differs from Snowflake wherever a result type does (see [arithmetic](arithmetic.md) and [casts](casts.md)). Beside a table's columns, a whole number written in the query is `NUMBER(38,0)`, where Snowflake counts its digits (`NUMBER(1,0)` for `1`). These columns take more values than Snowflake's, not fewer.
- A value that a conversion in the query refuses is reported without the table and the column (`Numeric value 'x' is not recognized`); Snowflake puts `DML operation to table … failed on column N with error:` in front, also for a view's column.
- A column list can mix names with and without types, and give a name without one a comment: it has the query's type (recorded 2026-12-27; up to v0.16.0 such a list was `001003`). A position in an error of such a statement's query is 8 further on for each name without a type, on the list's line. Policies (a storage lifecycle policy too), tags, `CHANGE_TRACKING`, `MAX_DATA_EXTENSION_TIME_IN_DAYS`, `DEFAULT_DDL_COLLATION`, `ENABLE_SCHEMA_EVOLUTION`, `VOLATILE` and any table option but `COMMENT` on a CTAS or `LIKE`, and `LIKE … INCLUDING | EXCLUDING DEFAULTS` are rejected (`SNOWMOCK-0001`, or `001003` where the parser stops first).
- A constant string for a `VARIANT`, `OBJECT` or `ARRAY` column of a list with types is read as JSON of any kind (recorded 2026-12-27; up to v0.17.0 it was `001010`). snowmock takes a written string (and `NULL`) for constant, in every `SELECT` of a `UNION`; Snowflake also one that it computes (`'1' || ''`), which is `001010` here.
- A key without a column that has a type (`t (PRIMARY KEY (id)) AS …`, `t (id, PRIMARY KEY (id)) AS …`) is `SNOWMOCK-0001` or `001003`; Snowflake says `000904`.
- A constant `NULL` for a `NOT NULL` column is `100072` with the table and the column in the message; Snowflake leaves them out there.
- With `AUTOCOMMIT` off every DDL statement commits first (what Snowflake does with one that changes nothing isn't recorded there). Some statements that change nothing commit the open transaction here also with it on: a `CREATE` whose column types or whose view query fail, a `CREATE … IF NOT EXISTS … CLONE`, `DROP` of a view, schema or database that isn't there, `TRUNCATE` or `ALTER` of a missing object other than by `ALTER TABLE`, and adding a column that exists. Snowflake's answer isn't recorded for all of them.
- A describe-only request for a CTAS reports the status column without checking the query.
- The table is created and its partitions are appended in two catalog steps. No other statement that writes gets between them, but a query of another session can see the table empty for a moment.
- The partitions of a CTAS are written before the catalog creates the table. If another session creates a table of that name in between, the statement fails with `002002` and the files it wrote stay in the object store, where nothing reads or removes them.

Not recorded: the `statementTypeId` that a driver gets for a CTAS and a `LIKE` (here that of `CREATE TABLE`), and how a foreign key of a table to itself is copied by `LIKE` (here the copy refers to the source).

## Try it

```sql
CREATE DATABASE shop;
CREATE TABLE orders (id INT NOT NULL, customer VARCHAR(10), amount NUMBER(10,2) DEFAULT 0);
INSERT INTO orders VALUES (1, 'ann', 12.50), (2, 'bob', 7), (3, 'ann', 1.25);

CREATE VIEW totals (who, total) AS SELECT customer, SUM(amount) FROM orders GROUP BY customer;
SELECT * FROM totals ORDER BY who;                   -- ann 13.75, bob 7.00
CREATE VIEW best AS SELECT who FROM totals WHERE total > 10;
SELECT o.id FROM orders o JOIN best b ON b.who = o.customer;

CREATE TABLE summary AS SELECT * FROM totals;        -- the view's columns and its two rows
CREATE OR REPLACE TABLE summary AS SELECT who FROM summary WHERE total > 10;
CREATE TABLE orders_empty LIKE orders;               -- same columns and defaults, no rows
INSERT INTO totals VALUES ('cy', 1);                 -- fails
```
