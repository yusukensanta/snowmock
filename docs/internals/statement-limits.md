# Statement limits: how long and how deep a statement can be

## How Snowflake does it

Snowflake [recommends at most 1 MB of text for a statement](https://docs.snowflake.com/en/user-guide/query-size-limits) and documents no limit on its shape. Recorded on a trial account (#341, 2026-12-24) over a table of two rows:

- `OR` chains (`a = 1 OR a = 2 …`, and pairs `(a = 1 AND b = 1) OR …`) of 1,000 and 10,000 terms work. 50,000 fail with `001796` / `42601`, `SQL compilation error: error line 1 at position 0` and `statement is too large` on the next line. Where the limit is between them, and whether it counts terms or text, isn't recorded.
- `AND` chains and sums of 1,000 and 5,000 terms work.
- 5,000 nested brackets, 5,000 `NOT`s and 5,000 levels of `a = 0 OR (a = 1 OR (…))` work.

## How snowmock does it

A parsed statement is a tree, and the parser, snowmock's own passes and the engine recurse over it, also to copy, compare, print and drop it. A chain such as `a + b + c` is as many levels deep as it has operators. A thread that runs out of stack ends the whole process, whatever the other sessions are doing, so three things work together, and a fourth keeps the memory for them in bounds:

1. **A stack as large as the statement can need** (`snowmock_core::stack`, and `stack_size` in `limits.rs`). Every level of a tree comes from a word or an operator, so `Service` counts those in the text and takes 2 MB and 24 kB for each, or 4 MB and 160 kB in a debug build, at most 256 MB. Values, commas and brackets don't count. The server's own threads have 4 MB (8 MB in a debug build) and run statements of up to 85 words (25) themselves; one with more words gets a thread of its own, and so does each large one (see 4). The engine plans on the same thread, or on a larger one if it gets more than twice as many words, for example because an `INSERT` reads a long column `DEFAULT`. A stack is an address range: only what is used takes memory, and it is given back with the thread. The engine's two worker threads evaluate the plan, which takes less: 900 joins or `UNION`s need between 8 and 16 MB in a release build and less than 32 MB in a debug build, other shapes less. They have 64 MB.
2. **Limits** (`snowmock-sql`, `limits.rs`), so that no text needs more than that. A scan of the tokens, without recursion, turns away what must not be parsed, as a tree that is too deep can't even be dropped. A visitor then counts the levels of what was parsed, and counts again after `USING` and `NATURAL` joins are written out.
3. **Shallow trees for long conditions.** A chain of 500 or more `AND`s or `OR`s, counted with those of the chains around it, is grouped in halves, `((a OR b) OR (c OR d))`. 10,000 conditions are then 14 levels deep. The engine's optimizer splits conditions and joins them again one by one, so `snowmock-exec` (`long.rs`) groups them again after push-down and before the physical plan. This also makes the time for them grow with their number and not with its square.

   Halves keep the conditions in their order, but not what is evaluated. The engine evaluates the right side of an `OR` unless the left side is true for a whole batch of rows, so in `s = 'x' OR … OR s <> 'x' OR s::INT > 5` the conversion never runs as long as all conditions before it are on its left. In a half of its own it would read `x` and fail. A filter guards such a condition for each row anyway (`guard.rs`). Everywhere else, in a select list, a `CASE`, a `GROUP BY` or an `IS NULL`, `long.rs` puts all earlier conditions on the left of each one that can fail, and groups only those that can't. An expression with more than 500 conditions that can fail stays in halves.
4. **Turns** (`gate.rs` in `snowmock-service`). The trees of a statement take many times the memory of its text, so statements are not all read and planned as they arrive. Three large and eight short ones have their turn at once, each kind in the order in which they came; the others wait, as long as it takes, as text. A statement is large if it has more than 1,000 bytes, more than 100 words and operators, or more than 500 values in bound arrays. A turn ends with the statement, also when it fails, or when the engine has evaluated its plan for 100 ms: by then only the plan is left, and the engine's threads share the work of all plans, so a few slow queries don't stop the others. A statement waits with its session's lock, which only statements of that session want, and with nothing else. A large statement runs on a new thread, because the allocator keeps memory for each thread that has used some.

| Limit | Value | Error |
|---|---|---|
| Conditions in `AND`s and `OR`s inside each other, with those of the queries a query reads from | about 12,000 | `001796` / `42601` |
| Other operators, casts, names and subscripts of an access (`a.b.c`), set operations, joins and derived tables on each other | 1,000 | `SNOWMOCK-0001` |
| Levels of the select lists on the way to a table (the engine merges them into one) | 2,000 | `SNOWMOCK-0001` |
| Tables and `SELECT`s without one, each counted as often as the statement reads it through its `WITH` queries | 50,000 | `SNOWMOCK-0001` |
| Columns that the keys of full joins with `USING` or `NATURAL` become: one for each of the tables, wherever a key is read | 50,000 | `SNOWMOCK-0001` |
| Other columns in a statement with such a join, once its wildcards and keys are written out | 200,000 | `SNOWMOCK-0001` |
| Copies of expressions that reading `WITH` queries more than once makes | 1,000,000 | `SNOWMOCK-0001` |
| Brackets, calls, `CASE`s, `NOT`s and subqueries inside each other | about 50 | `SNOWMOCK-0001` |

The last one is the parser's own limit. The process stays alive because of the scan, which has coarser limits:

| Counted in the tokens | Value |
|---|---|
| Tokens between two commas of one bracket, with the longest such run in the brackets inside | 400,000 |
| Set operators in one bracket, also past commas, with those of the bracket inside that has the most | 10,000 |
| `JOIN`s, counted in the same way, and the `\|`s of a `MATCH_RECOGNIZE` pattern | 15,000 |
| `SELECT`s and semicolons in the text | 50,000 |
| Brackets inside each other | 200 |

The scan doesn't tell a word from a name with the same spelling, as in `SELECT t.as UNION …`: a name can make a count too high, never too low. So a text with 10,000 columns called `union` in one bracket fails, and so does a `UNION ALL` of queries with more than 15,000 joins in all. A test compares the scan with the parser over random chains. An element of a list isn't a level below the one before it, so long `IN` and `VALUES` lists aren't limited here. A `WITH` query counts at each place that reads it, because the engine plans it anew there: 20 queries that each read the one before twice are a million tables. About 310 full joins with one `USING` key reach the limit on columns; the engine needs a gigabyte to plan them.

The parser (sqlparser 0.64) counts the levels of expressions, queries, statements, table factors, data types and intervals, and stops at 50. These call themselves without counting, and the scan bounds them:

| In the parser | One level for each | Bounded by |
|---|---|---|
| `parse_joins` | join that follows a table directly, as in `a JOIN b JOIN c` | `JOIN`s |
| `parse_pattern` | `\|` of a pattern; bracket in a pattern | `JOIN`s; brackets |
| `parse_key_value_options`, `parse_json_table_column_def`, arguments in an object name | bracket | brackets |
| `parse_query_body` with `parse_remaining_set_exprs` | higher precedence, so at most three | itself |

Loops of the parser build the other deep trees, which are then dropped, and copied, compared, printed and visited if they pass the exact limits. Bytes of stack for one level, debug build / release build:

| Level | Parse | Drop | Clone | Compare | Print | Visit | Most levels by the scan |
|---|---|---|---|---|---|---|---|
| Join directly after a table | 6,900 / 6,900 | 350 / 110 | 23,300 / 8,700 | 1,190 / 60 | 540 / 530 | 2,080 / 340 | 15,000 |
| Set operation | 24 / 24 | 96 / 30 | 17,800 / 3,600 | 210 / 80 | 110 / 110 | 410 / 100 | 10,000 |
| Operator, cast, `IS NULL`, `IN`, `LIKE`, `BETWEEN` | 0 | 96 / 63 | 5,200 / 1,150 | 1,080 / 80 | 390 / 380 | 2,450 / 110 | 200,000 |
| `PIVOT`, `UNPIVOT` | 0 | 96 / 63 | 13,300 / 6,000 | 930 / 60 | 270 / 270 | 1,590 / 130 | 40,000 |
| `\|` of a pattern | 480 / 460 | flat | flat | flat | flat | flat | 15,000 |

So the most that a text needs before the exact limits is about 105 MB, for the joins. After them the engine needs the most: 212 kB for one level of casts in a debug build and 33 kB in a release build (`::timestamp_ltz::time` again and again; `::int` takes 120 kB and 20 kB), so about 210 MB and 33 MB for 1,000, and 5 MB and 1 MB for 40 calls in each other. The casts are 106 kB and 16.5 kB for each word, and decide the size of the stack, which has half as much again until it reaches 256 MB.

Joins and set operations, measured on a debug and a release build with 4 GB of address space (#341). Larger ones, up to about 10 times the size at which older versions ended, fail with `SNOWMOCK-0001`:

| Shape | Largest tried that ran | v0.14.8, release build, ends at |
|---|---|---|
| `t JOIN … JOIN …` | 900 joins, 2 s | 250 |
| `a JOIN (b JOIN (…))` | 46 levels in debug, 39 in release | not at 39 |
| `a JOIN b JOIN c ON … ON …` | 390 joins | between 100 and 390 |
| Subqueries in `FROM` that each join | 22 levels | not at 20 |
| `UNION ALL` of queries that each join | 970 queries, 12 s (22 s in debug) | between 300 and 600 |

## Differences

- The limit on conditions is about 12,000. Snowflake's is somewhere between 10,000 and 50,000.
- Snowflake runs sums of 5,000 terms and 5,000 levels of nesting; snowmock stops at 1,000 and about 50.
- Long sums and `||` chains take time that grows with the cube of their length, so a few hundred terms already take seconds (#342). The limits don't prevent that.
- The limits bound the stack, not memory. These can still take a gigabyte or more below them: `WITH` queries that double, `GROUP BY CUBE` over many columns, and `SELECT *` over hundreds of joins (900 joins of a table of three columns: 18 s and 1.5 GB with `USING`, 6 s and 1.1 GB with `ON`).
- Where the address space is limited (`ulimit -v`), stacks and the allocator's reservations for each thread add up, and the server can end when an allocation finds no room. A statement whose stack finds none waits up to 10 s, which takes a turn, and then fails with `SNOWMOCK-0500`. A release build with 20 clients at once ran `SELECT 1` in 2 GB, as v0.14.8 does; small joins and 300 conditions in 3 GB (both end either version in 2 GB); up to 900 casts and `INSERT`s of 5,000 rows in 4 GB. `INSERT`s of 1,000 rows need about 3.4 GB, and 2.8 GB in v0.14.8.
- Where the used memory is limited, as a container's is, the turns keep it in bounds, but nothing stops a statement that needs more than there is. Peaks in containers with a release build, in MB:

  | Clients at once, each five times | Container | v0.14.8 | Now |
  |---|---|---|---|
  | 10 with `INSERT`s of 5,000 rows | 512 | 395–438 | 310–348 |
  | 20 with the same | 1,024 | 685 | 374–403 |
  | 40 with the same | 2,048 | 1,272 | 528–536 |
  | 50 with `INSERT`s of 1,000 rows | 512 | 363–365 | 121–124 |
  | 50 with a `SELECT` of 1,000 columns | 512 | killed | 128–130 |
  | 100 with 300 conditions | 512 | 252–254 | 62–64 |
  | 4 with `INSERT`s of 30,000 rows | 2,048 | 1,148 | 1,185 |
  | 60 that fetch 33,000 rows, ten times | 2,048 | 208 | 291 |

- While 20 clients repeat a sum of 200 terms (5 s each), a small query takes 2 ms; beside 20 clients that insert 5,000 rows, 11 ms. In v0.14.8 it waited for them, 49 s and 2.4 s. While 20 queries are evaluated for seconds, it takes about 0.17 s, as in v0.14.8, since the engine evaluates on two threads.

## Try it

```sql
SELECT 1 + 1 + 1;                    -- 3; with more than 1,000 operators SNOWMOCK-0001
SELECT ((((1))));                    -- 1; with more than about 50 brackets SNOWMOCK-0001
SELECT 1 WHERE 1 = 1 OR 1 = 2;       -- 1; with more than 12,000 conditions 001796
```
