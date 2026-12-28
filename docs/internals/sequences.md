# Sequences and `AUTOINCREMENT` / `IDENTITY` columns (fidelity L2)

## How Snowflake does it

A sequence is a schema-level object that generates numbers which are unique across sessions and statements. Its state is metadata in the cloud services layer: where it started, its step, and the next value to give.

- **`CREATE SEQUENCE`** takes `START [WITH] [=] n` (default 1), `INCREMENT [BY] [=] n` (default 1, never 0), `ORDER` or `NOORDER`, and a comment. Both numbers are 64-bit integers. The start can't be changed afterwards. `ALTER SEQUENCE` changes the increment, the comment and the name, and may turn `ORDER` into `NOORDER` but not back.
- **`seq.NEXTVAL`** reads a sequence in an expression. Every occurrence gives every row a distinct value, so `SELECT s.NEXTVAL a, s.NEXTVAL b` returns two different numbers. `CURRVAL` does not exist. `TABLE(GETNEXTVAL(seq))` is a table function for the same thing, with control over where in a join the values are made.
- **A column named `NEXTVAL` wins.** `t.NEXTVAL` is the column when `t` is a relation of the statement that has one (a table, a subquery, a CTE, or a list of column names after the alias), also through any number of `*`, and the sequence `t` otherwise (recorded 2026-12-25).
- **As a column default** (`DEFAULT seq.NEXTVAL`), a row that doesn't name the column gets a new value. The name is resolved against the session when the table is created, and the default stays with that sequence: it follows a rename, and an insert that needs it fails with `002073` once the sequence is dropped or replaced. `DESCRIBE TABLE` shows the full name, or `[sequence cannot be found or accessed]`. The default can be nothing more than the sequence (`seq.NEXTVAL + 1` is `002263`), on a numeric column (`002262`).
- **What is promised.** Values are distinct. With `ORDER`, a statement that starts after another one has finished gets larger values (smaller for a negative increment). Nothing else: values are not contiguous, no order of values among the rows of one statement is promised, and a statement can use up more values than it returns. Each value also reserves the `|increment| - 1` numbers next to it. The documentation's own example with an increment of 5 and four references in a statement returns 1, 6, 11, 16, and then 36, 41, 46, 51 from the same statement run again.
- **Values are set aside in blocks.** Without `ORDER`, the first use of a sequence sets 100 values aside, and `next_value` in `SHOW SEQUENCES` is the one after them: 307 for `START 7 INCREMENT 3` after one value, 301 after 250 values with a step of 1. Values still come one after the other from the block. A new increment gives the block up: after 1, 2, 3 and `SET INCREMENT = -4` the next values are 101 and 97. With `ORDER` nothing is set aside, and the next value is worked out before the change: after 1, 2 and `SET INCREMENT = 10` come 3 and 13.
- **Range.** A query fails with `090151` when the value *after* the ones it takes is outside the 64-bit range, so `9223372036854775807` can never be handed out.
- **`ORDER` by default** depends on the parameter `NOORDER_SEQUENCE_AS_DEFAULT`, which is true: a sequence created without either word has `NOORDER`.
- **`AUTOINCREMENT` / `IDENTITY` columns.** The two words mean the same. A column declared with one has a sequence of its own, with `(start, step)` or `START n INCREMENT n` (1 and 1 without) and `ORDER` or `NOORDER`. A row that doesn't name the column gets the next value. Only numeric columns can have one (`002261`), and not together with a `DEFAULT` (`002092`). `ALTER TABLE … ADD COLUMN` can add one while the table is empty, and fails with `002201` when it has rows; the same goes for a default that reads a sequence. A value that an `INSERT` gives for the column is stored as it is and doesn't move the sequence, so the same value can come again later. The documentation says that Snowflake uses a sequence for these columns and that its limits apply.

References: [Using sequences](https://docs.snowflake.com/en/user-guide/querying-sequences), [CREATE SEQUENCE](https://docs.snowflake.com/en/sql-reference/sql/create-sequence), [ALTER SEQUENCE](https://docs.snowflake.com/en/sql-reference/sql/alter-sequence), [SHOW SEQUENCES](https://docs.snowflake.com/en/sql-reference/sql/show-sequences), [DESCRIBE SEQUENCE](https://docs.snowflake.com/en/sql-reference/sql/desc-sequence), [the `ordered` column](https://docs.snowflake.com/en/release-notes/bcr-bundles/2023_06/bcr-1225), [CREATE TABLE](https://docs.snowflake.com/en/sql-reference/sql/create-table) (the column options).

## How snowmock does it

A sequence is still a [generic object](generic-objects.md) of type `SEQUENCE`, with a meaning for its properties: `START`, `INCREMENT`, `ORDER`, and `snowmock.next`, the next value to hand out, and `snowmock.reserved`, the end of the block that is set aside (lower-case keys, which no statement can set).

1. **Options (`snowmock-sql`, `generic.rs`).** `CREATE SEQUENCE` and `ALTER SEQUENCE` have a parser of their own for the option forms above, because `START WITH 5` is not the `KEY = value` shape of other objects. An option that is not one of Snowflake's is a syntax error (`001003`), one given twice is `001424`, and `START` in `ALTER` is `001420`. `CREATE OR ALTER SEQUENCE` is read as an `ALTER` that creates the sequence when there is none.
2. **Checks and state (`snowmock-catalog`, `sequence.rs`).** `normalize` checks that the numbers are 64-bit integers (`001008`) and the increment isn't 0 (`001422`). `next_values(key, count)` reads the sequence, hands out the block `next, next + increment, …` of `count` values and stores the value after the block, all under one lock, so two statements never get the same value. Every `CREATE` and `DROP`, `ALTER` of a table or a [generic object](generic-objects.md), `GRANT` and `REVOKE` hold the same lock, so none of them undoes another. `ALTER SEQUENCE` needs it while it reads the sequence and writes it back, or it would undo a move made in between. The lock is the process's, which is enough: one process owns a catalog.
3. **Finding references (`snowmock-sql`, `sequence.rs`; `snowmock-service`, `sequences.rs`).** The parser can't tell `seq.NEXTVAL` from a column `NEXTVAL` of a table `seq`. So the SQL layer lists every `<name>.NEXTVAL` of a statement, the service resolves each name against the session like a table's and looks it up among the sequences, and the ones that exist are replaced by a call of an engine function with the sequence's full name: `snowmock_nextval('DB', 'SCHEMA', 'SEQ')`. A name that is no sequence stays the column reference it was, and fails or works as before; so does the name of a table or alias in the statement that has a column `NEXTVAL`.
4. **Handing out values (`snowmock-exec`, `sequence.rs`).** The engine has no metadata, so the service gives it a `Sequences` to ask. The function is volatile: the engine doesn't fold it or merge two calls. For each batch of rows it takes as many values as the batch has rows in one step, which is what makes every row's and every occurrence's value distinct. Planning a statement (a describe-only request) calls nothing and uses up nothing. The result type is `NUMBER(19,0)`.
5. **Defaults (`sequences.rs`).** `CREATE TABLE` and `ADD COLUMN` look the sequence up and keep the default as `DB.SCHEMA.SEQ.NEXTVAL`. When an `INSERT` (or a `COPY`, which is an `INSERT` inside) or the `INSERT` of a `MERGE` needs it, the text becomes the call of step 3. `ALTER SEQUENCE … RENAME` changes the text in every table (not a default that a data directory of an older version keeps as written).
6. **`SHOW SEQUENCES` and `DESCRIBE SEQUENCE`** return `name`, `database_name`, `schema_name`, `next_value`, `interval`, `created_on`, `owner`, `comment`, `owner_role_type` and `ordered` (`Y` or `N`); `DESCRIBE` is the one row of its sequence.
7. **`AUTOINCREMENT` / `IDENTITY` columns.** `snowmock-sql` (`ddl.rs`) reads the column option into the column's definition: start, increment, order, and the next value (`snowmock-catalog`, `Identity`). No sequence object is made. When an `INSERT`, or the one inside a `COPY INTO` or a `MERGE`, doesn't name the column, the service gives the engine the same function as in step 4 with the table's and the column's names, the table's creation time and, for a temporary table, its session, and `next_identity_values` moves the next value in the table's definition under the lock of step 2. It finds the table by its creation time, so also after a rename; for a table that is gone it hands out zeros, as nothing keeps the rows. `ALTER TABLE` holds that lock too, because it reads the table and writes it back. `DESCRIBE TABLE` shows `IDENTITY START n INCREMENT n ORDER|NOORDER` as the column's default, and `INFORMATION_SCHEMA.COLUMNS` fills `IS_IDENTITY` and the `IDENTITY_…` columns.

   **A `COPY` that fails** takes no values: Snowflake takes none, and leaves what `SHOW SEQUENCES` calls the next value as it was (recorded 2026-12-28, #1186). The engine lists what the statement takes (`Numbers` in `sequence.rs`), and when the `COPY` fails the service puts each sequence and column back, the newest take first. One that others took from since stays where it is, so no value is handed out twice.

8. **`TABLE(GETNEXTVAL(seq))`** (`getnextval.rs` in `snowmock-sql`, `per_row.rs` in `snowmock-exec`). It becomes a lateral subquery around a marker function, and an engine rule turns a join with it into a column of the left side. So every row of what stands before it in `FROM` has a value of its own, the same wherever the column is read (recorded 2026-12-26). When it stands first, a row with a column `COLUMN1`, NULL, is put before it, as Snowflake does, and every row after shares that one value. A name that is no sequence is `000904`, and another number of arguments `000909`. A comma or brackets change none of this: snowmock writes such a `FROM` as one chain of joins (recorded 2026-12-26, #636). In an `UPDATE` or `DELETE`, a function that stands first in `FROM` or `USING` gives all rows one value, and one behind a table gives each of that table's rows one, which the changed rows that join it share (recorded). A view takes new values each time it is read.

In a `MERGE` every joined row of the source takes a value for a column that the `INSERT` leaves out, also one that is not inserted; a target row that joins none takes no value. Snowflake does the same: with ids 1 and 2 in the table and four source rows, two of them new, the new rows got two of 3 to 6, and the next `INSERT` 7 (recorded 2026-12-25).

What a statement gets: the block starts at the sequence's next value, so one statement's values are contiguous and a second run continues where the first stopped (1, 6, 11, 16 and then 21, where Snowflake's documentation shows 36). That is within what Snowflake promises and is not a promise of snowmock's: tests of an application should check that values are distinct, not what they are. Rows that a later step of the plan drops (a `WHERE` above the subquery that made them) have used their values, as on Snowflake.

**Order.** A `COPY` runs on one partition of the engine, so its rows take values in the order of the file and it names the first of several bad rows, as Snowflake does with a large file (recorded 2026-12-28, #1190). So does an `INSERT` that takes values, over the order that its source gives; an `INSERT ALL` or `FIRST` and the branches of a `UNION ALL` can still take them out of it.

An `INSERT ALL` or `FIRST` that takes values runs its source on one partition too, so the numbers follow the order of the source (#1252; on Snowflake 100,000 rows of an ordered source got 1 to 100000 in that order, recorded 2026-12-28).

## Differences

- **A failed `INSERT … VALUES` can take values twice**, because the list runs again to find Snowflake's error ([micro-partitions](micro-partitions.md)). Only a gap remains.
- **Values are contiguous.** Snowflake skips values (see the example above). A test that passes here because its ids are 1, 2, 3 can fail there. In the recording a statement with one or three references to a sequence used up no more values than it returned, one with two used 3, and one with four used 7.
- **`ORDER` and `NOORDER`** decide only whether a block is set aside: values always grow with each statement.
- **`DECODE` over a sequence** takes one value for each row. With a search value that is NULL or no literal, the value is evaluated once and handed to the `CASE` ([conditional-expressions](conditional-expressions.md#decode)). The same goes for `RANDOM()` and the other functions with a new value for each call.
- **Which relation `t.NEXTVAL` means** is decided for the whole statement, not for each subquery: an alias `t` in one subquery, of a table with a column `NEXTVAL`, also hides the sequence `t` elsewhere (`000904`). And in a subquery of an `UPDATE`, `DELETE` or `MERGE` that reads another table of the same last name, `a.t.NEXTVAL` of the changed table `a.t` reads that other table's column.
- **A default goes by its sequence's name.** After `CREATE OR REPLACE SEQUENCE`, or a drop and a new sequence of the same name, the default reads the new one; on Snowflake it is lost (`002073`).
- **The name of a table function** other than `GENERATOR`, `FLATTEN` and `SPLIT_TO_TABLE` always wins over a sequence, whether it has a column `NEXTVAL` or not.
- **Not supported (`SNOWMOCK-0001` or an engine error):** an outer join with `TABLE(GETNEXTVAL(…))` and a condition (Snowflake fails too, with an internal error); behind a comma or within brackets, an outer join, `NATURAL` or `USING` in such a `FROM`, brackets with a condition or an alias, or the function first in brackets; it as the source of a `MERGE` with `WHEN NOT MATCHED`, which can read its source twice (a subquery that has it works, and so does the function itself with only `WHEN MATCHED`, where all matched rows have its one value: recorded 2026-12-27; Snowflake can't read its columns in a `WHEN NOT MATCHED`, `000904`); and `GETNEXTVAL` of anything but a name.
- **A `WITH` query that reads a sequence** is computed once, as on Snowflake, except in the cases that [CTEs](ctes.md) names. `INFORMATION_SCHEMA.SEQUENCES` is described in [information-schema](information-schema.md).
- **A sequence in the condition of a `MERGE`'s `WHEN … AND`** is refused with `SNOWMOCK-0001`, because snowmock computes the condition more than once. Snowflake accepts it (recorded 2026-12-25).
- **Identity columns:**
  - `ALTER TABLE … ALTER COLUMN … SET/DROP DEFAULT` is not supported. On Snowflake `DROP DEFAULT` makes it an ordinary column.
  - A `CLONE` goes on where the source's column stands, as on Snowflake for `ORDER` (recorded 2026-12-26). Without it Snowflake's clone goes on after the block that is set aside (recorded: 1010 after 10, 20 and 30 with a step of 10); snowmock's values are contiguous there too.
  - The column's sequence is part of the table: it follows a renamed table and starts again with `CREATE OR REPLACE TABLE`. Neither `TRUNCATE TABLE` nor `INSERT OVERWRITE` resets it, as on Snowflake (recorded 2026-12-25).
  - Like every `DEFAULT`, the value is given to a row that doesn't name the column, or that has the keyword `DEFAULT` for it (`INSERT … VALUES (DEFAULT, …)`, `UPDATE … SET c = DEFAULT`). In an `INSERT` the keyword is refused (`SNOWMOCK-0001`) for a column whose `DEFAULT` has more than about 80 words and operators (about 25 in a debug build of snowmock, whose stacks go less far).
  - A row that another statement adds while `ALTER TABLE … ADD COLUMN` runs has NULL in the new column, also when it is an identity column or its default reads a sequence.
- **Syntax errors** have Snowflake's code (`001003`) and not its position.
- A sequence dropped while a statement that reads it runs fails that statement with `002003`.
- Values handed out are not given back when the statement fails afterwards, as on Snowflake.

## Recorded, and not

Recorded on a real account on 2026-12-25, with the statements of `scripts/record/cases/round2/41_sequences.sql` and more: the codes and messages above, the columns of `SHOW SEQUENCES` and `DESCRIBE SEQUENCE`, the type of `NEXTVAL`, the blocks, defaults and their text, identity columns in `DESCRIBE TABLE` and `INFORMATION_SCHEMA.COLUMNS`, `CREATE OR ALTER SEQUENCE` (an increment or a comment that it doesn't name goes back to the default, the start and the order stay; another start is `001521`).

Not verified against Snowflake:

- [ ] `COPY INTO ai (v) FROM @stage` with three records: the ids. snowmock: the next three values.

## Try it

```sql
CREATE SEQUENCE order_ids START = 100;
SELECT order_ids.NEXTVAL;                        -- 100
CREATE TABLE orders (id INT DEFAULT order_ids.NEXTVAL, item VARCHAR);
INSERT INTO orders (item) VALUES ('a'), ('b');   -- ids 101 and 102
INSERT INTO orders VALUES (order_ids.NEXTVAL, 'c');
SHOW SEQUENCES;                                  -- next_value 200, interval 1, ordered N
ALTER SEQUENCE order_ids SET INCREMENT = 10;
SELECT order_ids.NEXTVAL, order_ids.NEXTVAL;     -- 200, 210

CREATE TABLE people (id INT AUTOINCREMENT START 10 INCREMENT 10, name VARCHAR);
INSERT INTO people (name) VALUES ('Ada'), ('Grace');   -- ids 10 and 20
DESCRIBE TABLE people;                           -- default: IDENTITY START 10 INCREMENT 10 NOORDER
```
