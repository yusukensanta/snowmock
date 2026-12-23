# Statement limits: how long and how deep a statement can be

## How Snowflake does it

Snowflake [recommends at most 1 MB of text for a statement](https://docs.snowflake.com/en/user-guide/query-size-limits) and documents no limit on its shape. Recorded on a trial account (#341, 2026-12-24) over a table of two rows:

- `OR` chains (`a = 1 OR a = 2 …`, and pairs `(a = 1 AND b = 1) OR …`) of 1,000 and 10,000 terms work. 50,000 fail with `001796` / `42601`, `SQL compilation error: error line 1 at position 0` and `statement is too large` on the next line. Where the limit is between them, and whether it counts terms or text, isn't recorded.
- `AND` chains and sums of 1,000 and 5,000 terms work.
- 5,000 nested brackets, 5,000 `NOT`s and 5,000 levels of `a = 0 OR (a = 1 OR (…))` work.

## How snowmock does it

A parsed statement is a tree, and the parser, snowmock's own passes and the engine recurse over it, also to copy, compare, print and drop it. A chain such as `a + b + c` is as many levels deep as it has operators. A thread that runs out of stack ends the whole process, whatever the other sessions are doing, so three things work together:

1. **A large stack.** `Service` runs each statement on a thread of its own with a stack of 256 MB (`snowmock_core::stack`). This is an address range: only what is used takes memory, and it is given back with the thread. The engine plans on that thread too. Its worker threads, which only evaluate, have 64 MB.
2. **Limits** (`snowmock-sql`, `limits.rs`), so that no text needs more than that. A scan of the tokens, without recursion, turns away what must not be parsed, as a tree that is too deep can't even be dropped. A visitor then counts the levels of what was parsed, and counts again after `USING` and `NATURAL` joins are written out.
3. **Shallow trees for long conditions.** A chain of 500 or more `AND`s or `OR`s is grouped in halves, `((a OR b) OR (c OR d))`, which keeps the order in which the conditions are evaluated. 10,000 conditions are then 14 levels deep. The engine's optimizer splits conditions and joins them again one by one, so `snowmock-exec` (`long.rs`) groups them again after push-down and before the physical plan. This also makes the time for them grow with their number and not with its square.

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
| Set operators in one bracket, also past commas | 10,000 |
| `SELECT`s and semicolons in the text | 50,000 |
| Brackets inside each other | 200 |

The scan doesn't tell a word from a name with the same spelling, as in `SELECT t.as UNION …`: a name can make a count too high, never too low. So a text with 10,000 columns called `union` in one bracket fails. A test compares the scan with the parser over random chains. An element of a list isn't a level below the one before it, so long `IN` and `VALUES` lists aren't limited here. A `WITH` query counts at each place that reads it, because the engine plans it anew there: 20 queries that each read the one before twice are a million tables. About 310 full joins with one `USING` key reach the limit on columns; the engine needs a gigabyte to plan them.

The levels were chosen by measuring the stack that a debug build needs, which is several times that of a release build. The most for one level was about 120 KB, for nested casts, and every shape that was measured also ran near its limit with half of the stack.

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
- The limits bound the stack, not memory. The stacks of statements that run at the same time also add up in the address space, so a server with a low limit on that (`ulimit -v`) runs fewer at once. `WITH` queries that double, or `GROUP BY CUBE` over many columns, can still take gigabytes below them.

## Try it

```sql
SELECT 1 + 1 + 1;                    -- 3; with more than 1,000 operators SNOWMOCK-0001
SELECT ((((1))));                    -- 1; with more than about 50 brackets SNOWMOCK-0001
SELECT 1 WHERE 1 = 1 OR 1 = 2;       -- 1; with more than 12,000 conditions 001796
```
