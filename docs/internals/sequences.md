# Sequences and `AUTOINCREMENT` / `IDENTITY` columns (fidelity L2)

## How Snowflake does it

A sequence is a schema-level object that generates numbers which are unique across sessions and statements. Its state is metadata in the cloud services layer: where it started, its step, and the next value to give.

- **`CREATE SEQUENCE`** takes `START [WITH] [=] n` (default 1), `INCREMENT [BY] [=] n` (default 1, never 0), `ORDER` or `NOORDER`, and a comment. Both numbers are 64-bit integers. The start can't be changed afterwards. `ALTER SEQUENCE` changes the increment, the comment and the name, and may turn `ORDER` into `NOORDER` but not back.
- **`seq.NEXTVAL`** reads a sequence in an expression. Every occurrence gives every row a distinct value, so `SELECT s.NEXTVAL a, s.NEXTVAL b` returns two different numbers. `CURRVAL` does not exist. `TABLE(GETNEXTVAL(seq))` is a table function for the same thing, with control over where in a join the values are made.
- **As a column default** (`DEFAULT seq.NEXTVAL`), a row that doesn't name the column gets a new value. If the sequence is dropped, an insert that needs the default fails because the name can't be found.
- **What is promised.** Values are distinct. With `ORDER`, a statement that starts after another one has finished gets larger values (smaller for a negative increment). Nothing else: values are not contiguous, no order of values among the rows of one statement is promised, and a statement can use up more values than it returns. Each value also reserves the `|increment| - 1` numbers next to it. The documentation's own example with an increment of 5 and four references in a statement returns 1, 6, 11, 16, and then 36, 41, 46, 51 from the same statement run again.
- **Pre-calculation.** Snowflake may work out the next value when the current one is used, so a new increment can seem to apply one value late: after 1, 2, 3 and `SET INCREMENT = -4`, the next values are 4 and then 0.
- **Range.** A value outside the 64-bit range fails the query.
- **`ORDER` by default** depends on the parameter `NOORDER_SEQUENCE_AS_DEFAULT`, which is true: a sequence created without either word has `NOORDER`.

- **`AUTOINCREMENT` / `IDENTITY` columns.** The two words mean the same. A column declared with one has a sequence of its own, with `(start, step)` or `START n INCREMENT n` (1 and 1 without) and `ORDER` or `NOORDER`. A row that doesn't name the column gets the next value. Only numeric columns can have one, and not together with a `DEFAULT`. A value that an `INSERT` gives for the column is stored as it is and doesn't move the sequence, so the same value can come again later. The documentation says that Snowflake uses a sequence for these columns and that its limits apply.

References: [Using sequences](https://docs.snowflake.com/en/user-guide/querying-sequences), [CREATE SEQUENCE](https://docs.snowflake.com/en/sql-reference/sql/create-sequence), [ALTER SEQUENCE](https://docs.snowflake.com/en/sql-reference/sql/alter-sequence), [SHOW SEQUENCES](https://docs.snowflake.com/en/sql-reference/sql/show-sequences), [DESCRIBE SEQUENCE](https://docs.snowflake.com/en/sql-reference/sql/desc-sequence), [the `ordered` column](https://docs.snowflake.com/en/release-notes/bcr-bundles/2023_06/bcr-1225), [CREATE TABLE](https://docs.snowflake.com/en/sql-reference/sql/create-table) (the column options).

## How snowmock does it

A sequence is still a [generic object](generic-objects.md) of type `SEQUENCE`, with a meaning for its properties: `START`, `INCREMENT`, `ORDER`, and `snowmock.next`, the next value to hand out (a lower-case key, which no statement can set).

1. **Options (`snowmock-sql`, `generic.rs`).** `CREATE SEQUENCE` and `ALTER SEQUENCE` have a parser of their own for the option forms above, because `START WITH 5` is not the `KEY = value` shape of other objects. An option that is not one of Snowflake's, or one given twice, is a syntax error (`001003`); so is `START` in `ALTER`.
2. **Checks and state (`snowmock-catalog`, `sequence.rs`).** `normalize` checks that the numbers are 64-bit integers and the increment isn't 0 (`001008`). `next_values(key, count)` reads the sequence, hands out the block `next, next + increment, …` of `count` values and stores the value after the block, all under one lock, so two statements never get the same value. `ALTER SEQUENCE` holds the same lock while it reads the sequence and writes it back, or it would undo a move made in between. The lock is the process's, which is enough: one process owns a catalog.
3. **Finding references (`snowmock-sql`, `sequence.rs`; `snowmock-service`, `sequences.rs`).** The parser can't tell `seq.NEXTVAL` from a column `NEXTVAL` of a table `seq`. So the SQL layer lists every `<name>.NEXTVAL` of a statement, the service resolves each name against the session like a table's and looks it up among the sequences, and the ones that exist are replaced by a call of an engine function with the sequence's full name: `snowmock_nextval('DB', 'SCHEMA', 'SEQ')`. A name that is no sequence stays the column reference it was, and fails or works as before.
4. **Handing out values (`snowmock-exec`, `sequence.rs`).** The engine has no metadata, so the service gives it a `Sequences` to ask. The function is volatile: the engine doesn't fold it or merge two calls. For each batch of rows it takes as many values as the batch has rows in one step, which is what makes every row's and every occurrence's value distinct. Planning a statement (a describe-only request) calls nothing and uses up nothing. The result type is `NUMBER(19,0)`.
5. **Defaults (`data_exec.rs`).** A column `DEFAULT` is kept as text. When an `INSERT` (or a `COPY`, which is an `INSERT` inside) or the `INSERT` of a `MERGE` needs it, the text goes through step 3, with one difference: a sequence named without database or schema is looked for in the table's schema, not the session's.
6. **`SHOW SEQUENCES` and `DESCRIBE SEQUENCE`** return `created_on`, `name`, `database_name`, `schema_name`, `next_value`, `interval`, `owner`, `comment`, `owner_role_type` and `ordered` (`Y` or `N`); `DESCRIBE` is the one row of its sequence.

7. **`AUTOINCREMENT` / `IDENTITY` columns.** `snowmock-sql` (`ddl.rs`) reads the column option into the column's definition: start, increment, order, and the next value (`snowmock-catalog`, `Identity`). No sequence object is made. When an `INSERT`, or the one inside a `COPY INTO` or a `MERGE`, doesn't name the column, the service gives the engine the same function as in step 4 with four names, the table's and the column's, and `next_identity_values` moves the next value in the table's definition under the lock of step 2. `ALTER TABLE` holds that lock too, because it reads the table and writes it back. `DESCRIBE TABLE` shows `IDENTITY START n INCREMENT n ORDER|NOORDER` as the column's default, and `INFORMATION_SCHEMA.COLUMNS` fills `IS_IDENTITY` and the `IDENTITY_…` columns.

In a `MERGE` every joined row of the source takes a value for a column that the `INSERT` leaves out, also one that is not inserted; a target row that joins none takes no value. Snowflake does the same: with ids 1 and 2 in the table and four source rows, two of them new, the new rows got two of 3 to 6, and the next `INSERT` 7 (recorded 2026-12-25).

What a statement gets: the block starts at the sequence's next value, so one statement's values are contiguous and a second run continues where the first stopped (1, 6, 11, 16 and then 21, where Snowflake's documentation shows 36). That is within what Snowflake promises and is not a promise of snowmock's: tests of an application should check that values are distinct, not what they are. Rows that a later step of the plan drops (a `WHERE` above the subquery that made them) have used their values, as on Snowflake.

## Differences

- **A failed `INSERT … VALUES` can take values twice**, because the list runs again to find Snowflake's error ([micro-partitions](micro-partitions.md)). Only a gap remains.
- **Values are contiguous, and none is reserved.** Snowflake skips values (see the example above) and reserves `|increment| - 1` numbers after each. A test that passes here because its ids are 1, 2, 3 can fail there.
- **`ORDER` and `NOORDER` are stored and shown, and change nothing:** values always grow with each statement.
- **The increment after `ALTER`** applies from the next value on. That matches the documentation's example (4, then 0); whether Snowflake always behaves that way is not recorded.
- **`DECODE` over a sequence fails.** `DECODE(seq.NEXTVAL, 1, 'a', 2, 'b')` is refused by the engine: snowmock writes the subject of a `DECODE` once for each search value, and each copy would take a value of its own. With one search value it works. The same copying makes `DECODE(RANDOM(), …)` wrong today (#422).
- **A sequence in the condition of a `MERGE`'s `WHEN … AND`** is refused with `SNOWMOCK-0001`, because snowmock computes the condition more than once. Snowflake accepts it (recorded 2026-12-25).
- **`ADD COLUMN … DEFAULT seq.NEXTVAL`** fails with `002263`, like every default that is not a literal ([catalog](catalog.md)).
- **A sequence and a table alias of the same name.** `SELECT s.NEXTVAL FROM t AS s` reads the sequence `s` if one exists, even though `s` is an alias in the statement. Which one Snowflake picks is not recorded.
- **A default's sequence is looked up when a row is inserted,** by the name as written, in the table's schema. Snowflake resolves it when the table is created; what `DESCRIBE TABLE` shows there (snowmock: the text as written) is not recorded. After the sequence is dropped or renamed, an insert fails with `000904` (invalid identifier), which is the documentation's description; the exact code is not recorded.
- **Not supported (`SNOWMOCK-0001` or an engine error):** `TABLE(GETNEXTVAL(seq))`, `CREATE OR ALTER SEQUENCE`, and `DEFAULT` as a value in `INSERT … VALUES (DEFAULT, …)` (#421). `INFORMATION_SCHEMA.SEQUENCES` is described in [information-schema](information-schema.md).
- **The last value of the range.** A sequence can't hand out `9223372036854775807`, because the value after it has nowhere to be stored. The statement fails with `SNOWMOCK-0001`; Snowflake fails a query too when its internal next value leaves the range, with a code that is not recorded.
- **`ALTER SEQUENCE … SET ORDER` on a `NOORDER` sequence** is refused with `SNOWMOCK-0001`. Snowflake refuses it too; its code is not recorded.
- **Identity columns:**
  - `ALTER TABLE … ADD COLUMN … AUTOINCREMENT` is not supported (`SNOWMOCK-0001`): the rows a table has would need values. Nor are `ALTER TABLE … ALTER COLUMN … SET/DROP DEFAULT` and `CREATE TABLE … LIKE` of such a table (the latter arrives with #404 and will copy the definition, next value included, until it is taught otherwise).
  - A column that is not numeric, or has a `DEFAULT` too, is refused with `SNOWMOCK-0001`. Snowflake refuses both; its codes are not recorded. A start or increment that is no 64-bit integer, or an increment of 0, is `001008`.
  - The text in `DESCRIBE TABLE`'s `default` column, and `IDENTITY_GENERATION` = `BY DEFAULT`, `IDENTITY_CYCLE` = `NO` in `INFORMATION_SCHEMA.COLUMNS`, are from the documentation's descriptions, not from a recording.
  - The column's sequence is part of the table: it follows a renamed table and starts again with `CREATE OR REPLACE TABLE`. Neither `TRUNCATE TABLE` nor `INSERT OVERWRITE` resets it, as on Snowflake (recorded 2026-12-25).
  - Like every `DEFAULT`, the value is given only to a row that doesn't name the column. `INSERT … VALUES (DEFAULT, …)` is not supported (#421).
- **Errors for bad options** are `001008` (a number that is no 64-bit integer, an increment of 0) and `001003` (anything else). Both are guesses of the nearest Snowflake code.
- **`SHOW SEQUENCES` columns** are from memory of the command's output, apart from `ordered`, which the release note documents. The reference page lists no columns.
- **Result type** `NUMBER(19,0)`, nullable. Not recorded.
- A sequence dropped while a statement that reads it runs fails that statement with `002003`.
- Values handed out are not given back when the statement fails afterwards, as on Snowflake.

## Not verified against Snowflake

Only what the text above calls recorded comes from a real account. `scripts/record/cases/round2/41_sequences.sql` has most of these statements as cases.

- [ ] `SHOW SEQUENCES` and `DESCRIBE SEQUENCE s`: the column names, their order and types, and the values after `CREATE SEQUENCE s START 7 INCREMENT 3 COMMENT = 'seven'; SELECT s.NEXTVAL`. snowmock: the ten columns above; `next_value` 10, `interval` 3, `ordered` `N`; `DESCRIBE` returns the same row.
- [ ] The result column of `SELECT s.NEXTVAL`: name, type, precision, nullability. snowmock: `NEXTVAL`, `NUMBER(19,0)`, nullable.
- [ ] `CREATE SEQUENCE s5 START = 1 INCREMENT = 5; SELECT s5.NEXTVAL a, s5.NEXTVAL b, s5.NEXTVAL c, s5.NEXTVAL d;` twice. The documentation shows 1, 6, 11, 16 and 36, 41, 46, 51. snowmock: 1, 6, 11, 16 and 21, 26, 31, 36.
- [ ] `SELECT s.NEXTVAL FROM (VALUES (1), (2), (3)) v(x)` and the value of `SELECT s.NEXTVAL` after it. snowmock: three contiguous values, then the next one.
- [ ] `CREATE SEQUENCE z INCREMENT 0`, `CREATE SEQUENCE z START 1.5`, `CREATE SEQUENCE z START 9223372036854775808`, `CREATE SEQUENCE z START 1 START 2`, `CREATE SEQUENCE z CYCLE`. snowmock: `001008` for the first three, `001003` for the others.
- [ ] `ALTER SEQUENCE s SET START = 5`, `ALTER SEQUENCE s SET INCREMENT = 0`, and `ALTER SEQUENCE s SET ORDER` on a sequence created without `ORDER`. snowmock: `001003`, `001008`, `SNOWMOCK-0001`.
- [ ] After `SELECT s.NEXTVAL` three times and `ALTER SEQUENCE s SET INCREMENT = -4`: the next two values. snowmock: the fourth value of the old step, then that minus 4.
- [ ] `CREATE SEQUENCE last START 9223372036854775807; SELECT last.NEXTVAL;`. snowmock: `SNOWMOCK-0001`.
- [ ] `CREATE TABLE t (id INT DEFAULT s.NEXTVAL, v INT); DESCRIBE TABLE t;`: the text of the `default` column. snowmock: `s.NEXTVAL` as written.
- [ ] Then `DROP SEQUENCE s; INSERT INTO t (v) VALUES (1);`. snowmock: `000904` (`42000`), `invalid identifier 'S.NEXTVAL'`.
- [ ] `CREATE SCHEMA other; CREATE SEQUENCE s START 5000; INSERT INTO <first schema>.t (v) VALUES (1)`: which `s` does the default read? snowmock: the one in the table's schema.
- [ ] `CREATE TABLE nv (nextval INT); CREATE SEQUENCE nv; SELECT nv.NEXTVAL FROM nv;`: the column or the sequence? snowmock: the sequence.
- [ ] `SELECT s.CURRVAL`. snowmock: `000904`.
- [ ] `CREATE TABLE ai (id INT IDENTITY(5, 2) ORDER, v INT); DESCRIBE TABLE ai;` and `SELECT column_name, is_identity, identity_generation, identity_start, identity_increment, identity_cycle, identity_ordered, column_default FROM INFORMATION_SCHEMA.COLUMNS WHERE table_name = 'AI'`. snowmock: `default` is `IDENTITY START 5 INCREMENT 2 ORDER`; `YES`, `BY DEFAULT`, `5`, `2`, `NO`, `YES`, and `COLUMN_DEFAULT` NULL.
- [ ] `INSERT INTO ai (v) VALUES (1), (2), (3)`, then `INSERT INTO ai VALUES (100, 0)`, then `INSERT INTO ai (v) VALUES (4)`: the ids. snowmock: 5, 7, 9, then 100, then 11.
- [ ] `CREATE TABLE b (id VARCHAR AUTOINCREMENT)`, `CREATE TABLE b (id INT AUTOINCREMENT DEFAULT 5)`, `CREATE TABLE b (id INT IDENTITY(1, 0))`, `ALTER TABLE ai ADD COLUMN id2 INT AUTOINCREMENT`. snowmock: `SNOWMOCK-0001`, `SNOWMOCK-0001`, `001008`, `SNOWMOCK-0001`.
- [ ] `COPY INTO ai (v) FROM @stage` with three records: the ids. snowmock: the next three values.

## Try it

```sql
CREATE SEQUENCE order_ids START = 100;
SELECT order_ids.NEXTVAL;                        -- 100
CREATE TABLE orders (id INT DEFAULT order_ids.NEXTVAL, item VARCHAR);
INSERT INTO orders (item) VALUES ('a'), ('b');   -- ids 101 and 102
INSERT INTO orders VALUES (order_ids.NEXTVAL, 'c');
SHOW SEQUENCES;                                  -- next_value 104, interval 1, ordered N
ALTER SEQUENCE order_ids SET INCREMENT = 10;
SELECT order_ids.NEXTVAL, order_ids.NEXTVAL;     -- 104, 114

CREATE TABLE people (id INT AUTOINCREMENT START 10 INCREMENT 10, name VARCHAR);
INSERT INTO people (name) VALUES ('Ada'), ('Grace');   -- ids 10 and 20
DESCRIBE TABLE people;                           -- default: IDENTITY START 10 INCREMENT 10 NOORDER
```
