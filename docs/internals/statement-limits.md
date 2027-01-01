# Statement limits: how long and how deep a statement can be

## How Snowflake does it

Snowflake [recommends at most 1 MB of text for a statement](https://docs.snowflake.com/en/user-guide/query-size-limits) and documents no limit on its shape. Recorded on a trial account (#341, 2026-12-24) over a table of two rows:

- `OR` chains (`a = 1 OR a = 2 …`, and pairs `(a = 1 AND b = 1) OR …`) of 1,000 and 10,000 terms work. 50,000 fail with `001796` / `42601`, `SQL compilation error: error line 1 at position 0` and `statement is too large` on the next line. Where the limit is between them, and whether it counts terms or text, isn't recorded.
- `AND` chains and sums of 1,000 and 5,000 terms work.
- 5,000 nested brackets, 5,000 `NOT`s and 5,000 levels of `a = 0 OR (a = 1 OR (…))` work.
- A string literal of 20,000,000 characters in a statement run with `EXECUTE IMMEDIATE` works (#958, 2026-12-27). What happens to a request of that size from a driver isn't recorded.

## How snowmock does it

A parsed statement is a tree, and the parser, snowmock's own passes and the engine recurse over it, also to copy, compare, print and drop it. A chain such as `a + b + c` is as many levels deep as it has operators. A thread that runs out of stack ends the whole process, whatever the other sessions are doing, so three things work together, and two more keep the memory for them in bounds:

1. **A stack as large as the statement can need** (`snowmock_core::stack`, and `stack_size` in `limits.rs`). Every level of a tree comes from a word or an operator, so `Service` counts those in the text and takes 2 MB and 24 kB for each, or 4 MB and 160 kB in a debug build, at most 256 MB. Values, commas and brackets don't count. The server's own threads have 4 MB (8 MB in a debug build), enough to read statements of up to 85 words (25); one with more words gets a thread of its own, and so does each large one (see 4). A stack is an address range: only what is used takes memory, and it is given back with the thread. The engine's two threads have 64 MB and plan every statement that isn't large. A large one is planned on a thread that was made for it, or on one with a larger stack if the engine gets more than twice as many words, for example because an `INSERT` reads a long column `DEFAULT`. No other thread ever plans: `Engine::run` doesn't ask whether the caller's stack is large enough but whether the thread was made for a statement (`stack::on_statement_thread`), as the server's threads stay (see 5). The engine's threads evaluate all plans, which takes less stack than planning: 900 joins or `UNION`s need between 8 and 16 MB in a release build and less than 32 MB in a debug build, other shapes less.
2. **Limits** (`snowmock-sql`, `limits.rs`), so that no text needs more than that. A scan of the tokens, without recursion, turns away what must not be parsed, as a tree that is too deep can't even be dropped. A visitor then counts the levels of what was parsed, and counts again after `USING` and `NATURAL` joins, and wildcards that repeat a name, are written out.
3. **Shallow trees for long conditions.** A chain of 500 or more `AND`s or `OR`s, counted with those of the chains around it, is grouped in halves, `((a OR b) OR (c OR d))`. 10,000 conditions are then 14 levels deep. The engine's optimizer splits conditions and joins them again one by one, so `snowmock-exec` (`long.rs`) groups those of filters, joins and scans again after push-down and before the physical plan. A scan that already has a condition would get it a second time in the engine's form, so the copy is dropped. This also makes the time for them grow with their number and not with its square.

   Halves keep the conditions in their order, but not what is evaluated. The engine evaluates the right side of an `OR` for a whole batch of rows, with two exceptions, both only if the left side is never `NULL`: not at all when the left side is true for all rows, and only for the undecided rows when they are at most a fifth of the batch. So in `s = 'x' OR … OR s <> 'x' OR s::INT > 5` the conversion never runs as long as all conditions before it are on its left. In a half of its own it would read `x` and fail. A filter guards such a condition for each row anyway (`guard.rs`). Everywhere else, in a select list, a `CASE`, a `GROUP BY` or an `IS NULL`, `long.rs` puts all earlier conditions on the left of each one that can fail, and groups only those that can't. It does so before the engine's simplifier, when the chain still has the form that `snowmock-sql` gave it. Each of those conditions is then a level of the tree, so if there are more than 1,000 of them around and in each other, the outer chain stays in halves.

   Brackets matter for the same reason. In `kind = 'text' OR (n > 3 OR val::INT > 10)` the conversion reads only the rows that `kind = 'text'` leaves open. As the third condition of a flat chain it would read all of them once `n > 3` is `NULL` for one. The engine's own groups are alike: `x NOT BETWEEN 1 AND 10` is `x < 1 OR x > 10`. So shorter chains are planned as they are written, and in a long one each part in brackets is one condition: `long.rs` finds them by the form of the halves. It has no other sign of them, so brackets that a statement writes in that form near the limit or above it are taken for halves (see Differences). None of this matters for `AND`, for which the engine takes a tree of `AND`s apart and evaluates its conditions one after another, whatever their grouping: each is evaluated for the rows that aren't false yet if they are at most a fifth of the batch, and else for all.

   Grouped text begins with a bracket. In `ROLLUP` and `CUBE` that is where a list of keys begins, so a key there gets brackets of its own: `ROLLUP (((a OR b) OR (c OR d)))`. `GROUPING SETS`, `IN` and `VALUES` lists, function arguments, `PARTITION BY` and the other places read an expression in brackets as one.

   A condition that is there twice would run again where its copy no longer guards it, as in `s = 'x' OR n IS NOT NULL OR s::INT = 7 OR n = 77 OR s::INT = 7`: with a `NULL` in `n = 77` on the left, the second conversion reads all rows. The engine's simplifier drops such copies, but finds them only in a chain that isn't in halves. So `long.rs` drops them first, by hash and with the engine's rules: `7 = s::INT` is the same condition as `s::INT = 7`, and volatile ones all stay.

   **Chains of arithmetic** have a form of their own while they are optimized. `a + b + c` over `NUMBER`s is planned as a call in a call. The engine's rules ask each call for its type, and to answer the engine writes the names of all calls inside, so 300 terms took 5 s and 1,000 would have taken minutes (#893). `arith_chains.rs` makes one call of a chain of 16 or more operators once the statement is planned, with the type of each step, and gives the calls back after the engine's rules, before the physical plan. What runs is the same as for a short chain, so each step keeps its type, its rounding and its error, and the first step that fails is the one that is reported. Snowflake does that too: in `1 * … * a * a * a * s::INT` the product that is too large fails before the text is read, also after 16 operators (recorded 2026-12-27). In a debug build 200 terms take 0.06 s and 800 take 0.7 s.

   A step with a `FLOAT` is one of the engine's own operators, and 200 of them took 1.9 s. They are steps of such a call too, after those on `NUMBER`s: 200 take 0.2 s and 800 take 3 s (#342).
4. **Turns** (`gate.rs` in `snowmock-service`). The trees of a statement take many times the memory of its text, and a short text can have a large plan: `SELECT *` from a table with 1,500 columns. So the engine's two threads plan all ordinary statements, and never more than two are planned at once, whatever they read. Beside them, the type of one column's `DEFAULT` at a time is planned under the lock of sequence values (below). A statement is large if it has more than 1,000 bytes, more than 80 words and operators, or more than 500 values in bound arrays. Large ones would hold up the others on those threads, and leave them much memory, because the allocator keeps what a thread frees for that thread. So each is read and planned on a new thread, three at once in the order in which they came; the others wait, as long as it takes, as text. A short statement takes a turn too when snowmock writes out more than 500 columns for it, for a `USING` or `NATURAL` join, for a wildcard that repeats a name, as in `(SELECT * FROM a, b)` or `SELECT *, 1 AS id`, or for one with a `RENAME`. This isn't estimated: the passes that write columns out count them first (`Budget` in `limits.rs`), also those of joins in brackets and of `WITH` queries that are wider than any table, and those of a wildcard that repeats a name in a `WITH` query as often as it is read. At the 501st the short attempt stops, before it copies them. The statement then waits, as its parsed text and the lists of columns, and is written out from the start on a new thread with the largest stack. It is planned on another new one. Statements with a `USING` or `NATURAL` join or a wildcard with options such as `* EXCLUDE` wait without an attempt when the widest table's columns, times the tables, times the wildcards, are more than 500: the engine writes those out too. A turn ends with the statement, also when it fails, or when the engine has evaluated its plan for 100 ms: by then only the plan is left, and the engine's threads share the work of all plans, so a few slow queries don't stop the others. A statement waits with its session's lock, which only statements of that session want (a logout does, a heartbeat doesn't), and with nothing else.

   **Waiting takes no thread** (`queue.rs`). The server has 512 threads that statements share. A request takes, in this order and without one:

   1. its session, in the order in which the requests of the session came;
   2. for one that changes rows, one of 256 writer places, with a thread of its own, and for a block, a `CALL` or an `EXECUTE` one of 256 places of their own, likewise;
   3. for a large one, one of 256 places for a thread of its own, and then its turn.

   Only then does it get a thread. On it, a statement can take a table that it changes (`table_writes.rs`) and then the lock of the metadata store's writes.

   A statement changes rows, here, when its first word is `UPDATE`, `DELETE` or `MERGE`, or its first two are `INSERT OVERWRITE`. An `INSERT INTO … SELECT`, `INSERT ALL` and `FIRST`, a `CREATE TABLE … AS` and a `COPY INTO <location>` count too, because they can wait for another one that consumes the same stream ([micro-partitions](micro-partitions.md#the-log-of-added-rows)). A block, a `CALL` (also behind `WITH`) and an `EXECUTE`, whatever they run, take one of the other places. It may have to wait in the middle for another one that changes the same table, and on a thread of its own it takes none of the shared ones while it does (#1220). The words only pick the thread, never the answer. The wait for a writer place counts toward `STATEMENT_TIMEOUT_IN_SECONDS`, as the wait for the table does, and a statement that is cancelled or times out there counts as one of its session (`LAST_QUERY_ID`). A large one's wait for its turn still doesn't count. The warehouse's timeout, if it is the shorter one, isn't watched during the wait for a place: the statement fails with it once it has the place.

   **No deadlock.** A running statement never waits for a session or a place. Whoever holds a table or a stream has its thread already and needs no further writer place, so those that wait for places wait only for statements that can go on. A large statement gives its turn up while it waits for a table or a stream, and one that has a turn has a thread of its own, so it can't wait for one of the 512 that may all be waiting for that turn. One that is found large only while it runs (a block or a procedure and what it runs, `EXECUTE IMMEDIATE`, a short text with many columns) takes its turn on its thread.

   **Two locks and the engine's threads.** A statement can also hold the lock of sequence values (`sequence::hold`, taken by every `CREATE`, `DROP`, `ALTER` and `GRANT` too) and the lock of the store's writes (`Writes::hold`), in this order when it holds both. The engine's two threads take the first one, to hand out the values of sequences and identity columns. So whoever holds one of the two never waits for those threads, nor for a turn, a table or a stream: the threads may both be waiting for the lock. That counts for the second lock as well, since the holder of the first may want it. What such a statement needs planned, the type of a column's `DEFAULT`, is planned on a statement thread (`Engine::describe_here`), and the constant argument of a `SYSTEM$STREAM_HAS_DATA` inside another one in a `DEFAULT` is evaluated on one (`Engine::query_here`). A thread that can't be started is tried again for 10 s, with the lock held. To hand out a value the engine's threads also take a lock of their own that keeps the order of the takes (`Turns` in `sequences.rs`, before `sequence::hold`) and the store's own locks; nothing that holds those waits for the engine. A debug build checks the rule for the two locks at each wait for the engine, for a turn, for a table and for a stream (`engine_locks.rs` in `snowmock-core`), on the thread that took the lock and on the statement threads that it starts and waits for; it doesn't see a lock of another thread that is waited for in another way. Up to v0.24.0, a column with a `DEFAULT` given by `CREATE TABLE`, `CREATE OR ALTER TABLE` or `ALTER TABLE … ADD COLUMN`, beside statements that take values of a sequence or an identity column, could stop the server ([#1629](https://github.com/yusukensanta/snowmock/issues/1629)).

   A request stays in the queue when its client gives it up, since its statement still runs, so the queue is bounded: at most 10,000 requests with 1 GB of text and binds wait, and one more that would have to wait is refused with `SNOWMOCK-0003`. The wait for a writer place isn't counted there. A large statement that calls a procedure in its `FROM` waits for a turn before the procedure runs and again after it.

   The first words don't show a change of rows in a request of several statements (`MULTI_STATEMENT_COUNT`), behind `->>`, in a procedure that a query calls in its `FROM`, or that an `INSERT … VALUES` reads a stream in a subquery: such a statement still takes a shared thread while it waits for its table, and with 512 of them short statements wait too. Up to v0.23.0 the same held for a block, a procedure, `EXECUTE IMMEDIATE` and a script file ([#1220](https://github.com/yusukensanta/snowmock/issues/1220)).
5. **An allocator that gives memory back.** glibc has an arena for each of many threads, and an arena keeps what is freed in it. Blocks from 128 kB on are apart: they come from `mmap` and go back at once. But glibc raises that threshold, up to 32 MB, to the size of each such block that is freed, and with it the size of the free end that an arena may keep. After a few large `INSERT`s every server thread then keeps the megabytes of its last results. The Docker images set `MALLOC_MMAP_THRESHOLD_=131072`: that is only the first value, but one that is set [isn't raised](https://man7.org/linux/man-pages/man3/mallopt.3.html). For the plain binary on Linux, set the same variable where memory is limited; snowmock doesn't do it itself, as that takes `unsafe` code or another allocator. The table under Differences has the peaks with it and without. It costs little time: beside the same build without it, `INSERT`s took 5 to 15 % longer, fetching rows and an aggregate 3 to 7 %, and 20,000 small statements of 100 clients 2 to 8 %.

   `MALLOC_TRIM_THRESHOLD_=131072` does about the same, and both together no more. `MALLOC_ARENA_MAX` saves more with 2, but then planning on several threads waits for the arenas: joins with `USING` take 1.4 to 2 times as long. With 4, fetching takes twice as long.

| Limit | Value | Error |
|---|---|---|
| Conditions in `AND`s and `OR`s inside each other, with those of the queries a query reads from | about 12,000 | `001796` / `42601` |
| Other operators, casts, names and subscripts of an access (`a.b.c`), set operations, joins and derived tables on each other | 1,000 | `SNOWMOCK-0001` |
| Levels of the select lists on the way to a table (the engine merges them into one) | 2,000 | `SNOWMOCK-0001` |
| Tables and `SELECT`s without one, each counted as often as the statement reads it through its `WITH` queries | 50,000 | `SNOWMOCK-0001` |
| Columns that the keys of full joins with `USING` or `NATURAL` become: one for each of the tables, wherever a key is read | 50,000 | `SNOWMOCK-0001` |
| Other columns in a statement with such a join or with an option in a wildcard (`EXCLUDE`, `ILIKE`, `REPLACE`), once its wildcards and keys are written out | 200,000 | `SNOWMOCK-0001` |
| Columns written out for wildcards that repeat a name ([joins](joins.md#a-subquery-in-from-without-an-alias)), those of a `WITH` query as often as it is read. Beside a column of its name (`SELECT *, 1 AS id FROM a`) a wildcard over one table counts only once. Those of a `RENAME` have no limit | 12,500 | `SNOWMOCK-0001` |
| Columns that wildcards read to find these repeats | 1,000,000 | `SNOWMOCK-0001` |
| Copies of expressions that reading `WITH` queries more than once makes | 1,000,000 | `SNOWMOCK-0001` |
| Brackets, calls, `CASE`s, `NOT`s and subqueries inside each other | about 50 | `SNOWMOCK-0001` |
| Size of the request that carries the statement, decompressed (`snowmock-server`) | 64 MB | `SNOWMOCK-0001` |

The last but one is the parser's own limit. The process stays alive because of the scan, which has coarser limits:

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

An `IN` list of 1,000 values or more tests its column through a call that gives the value back (`long.rs`). For a filter over a bare column the engine counts the different values of the list, each against all others, so the time to plan grew with the square of its length: 40,000 values took 40 seconds (#368). Partition pruning still gets the column.

## Differences

- The limit on conditions is about 12,000. Snowflake's is somewhere between 10,000 and 50,000.
- Snowflake runs sums of 5,000 terms and 5,000 levels of nesting; snowmock stops at 1,000 and about 50.
- Casts on casts, chains that divide by a `FLOAT` that isn't a constant (100 take 3 s), chains of a `FLOAT`'s `%` (105 take 2 s, by a constant too), sums of `VARIANT`s (100 take 1.2 s) and `||` of `BINARY` values (100 take 3.3 s) still take time that grows with the cube of their length (#342). So does the time for a chain that is a side of the `=` a join is made by: 200 terms take 0.3 s and 800 take 15 s in a debug build, as the engine computes such a key in a step of its own.
- At most 256 blocks, `CALL`s and `EXECUTE`s run at once, also ones that only read: one more waits for a place, its statement timeout running. It is cancelled there as any waiting statement is: by `SYSTEM$CANCEL_QUERY` or `SYSTEM$CANCEL_ALL_QUERIES` in a plain `SELECT`, by the driver's abort request, or by its timeout; an `EXECUTE IMMEDIATE` or a block that would cancel it needs a place itself. So 256 blocks that each wait for a change that only another block would make wait until they are cancelled or time out. Plain `UPDATE`, `DELETE`, `MERGE`, `INSERT` with a query, `CREATE TABLE … AS` and `COPY INTO <location>` have 256 places apart. On a release build on 4 cores, 300 `CALL`s that each wait 3 s took 6.1 s (3.4 s up to v0.23.0, where 512 ran at once), and 300 short ones 1.0 s as before (#1220).
- A request that would be the 10,001st to wait, or take the texts and binds of those that wait past 1 GB, is refused with `SNOWMOCK-0003`.
- A literal `NULL` in a chain of 16 or more operators with a `FLOAT` makes it `NULL`, as in a shorter one. Beside another condition or in another chain that can fail, it is not always the same of the two that is reduced first, so one may fail where the other gives rows. The copy of a condition that guards another below a join has at most 150 columns, operators and calls, and a chain counts as the calls it stands for, also with a `* 1` that the engine leaves out of a short one.
- Outside a filter, more than 1,000 conditions that can fail, such as conversions, around and in each other in one expression aren't guarded by those before them, so a statement can fail with `100038` where Snowflake may return rows. 1,000 of them take about 2 s in a select list, and 48 s as the partition key of a `QUALIFY`.
- In a chain of 500 or more conditions outside a filter, a part in brackets is evaluated as one condition, as in a shorter one. If most conditions of the chain are such parts of the same operator, or if one is where halving a chain with one condition more would divide it, `(a OR (b OR c))` is evaluated as `(a OR b OR c)`. Then a conversion in it can read rows that `a` decides, and the statement fails with `100038`. So does a statement of 500 or more conditions that writes the halves itself, `((a OR b) OR (c OR d)) OR …`, and one of 497 to 499 with such brackets at its deep end. And `(a AND b) OR b` is no longer reduced to `b` in a long chain, so a conversion in `a` is evaluated. Snowflake doesn't guard such conversions either: with 600 conditions before it in a select list, `val::INT > 10` failed with `100038` for a row that the first condition decides, alone and as `(n > 3 OR val::INT > 10)` (recorded 2026-12-25). As a filter the same condition returned its rows, as it does here.
- In a debug build on 4 cores, 200 casts on each other take 5.7 s. The limits don't prevent that. A chain of `||` runs as one call (`concat.rs`), also with numbers, booleans, dates and times, which become strings first (not of `BINARY` values): 800 parts, every second one a number, take 0.2 s, where 100 took 4 s (#398). It can be a `GROUP BY` key too.
- The limits bound the stack, not memory. These can still take a gigabyte or more below them: `WITH` queries that double, `GROUP BY CUBE` over many columns, 62 cross joins of a table of two rows, many `EXISTS` joined by `OR` (950 of them, 45 kB of text: over 3 GB), and `SELECT *` over hundreds of joins (900 joins of a table of three columns: 18 s and 1.5 GB with `USING`, 6 s and 1.1 GB with `ON`).
- Where the address space is limited (`ulimit -v`), stacks and the allocator's reservations for each thread add up, and the server can end when an allocation finds no room. A statement whose stack finds no room waits up to 10 s for it, a large one in its turn, and then fails with `SNOWMOCK-0500`. A release build with 20 clients at once ran `SELECT 1` and small joins in 2 GB, 300 conditions in 3 GB, and up to 900 casts and `INSERT`s of 5,000 rows in 4 GB. `INSERT`s of 1,000 rows ran in 3.4 GB and failed with `SNOWMOCK-0500` in 3 GB; v0.14.9 ran them in 2.8 GB.
- A long `INSERT … VALUES` takes time and memory in proportion to its text. With three strings of 100 characters per row, a debug build on 4 cores took 4 s and 0.3 GB for 10,000 rows (3 MB), 11 s and 0.6 GB for 30,000 (9 MB), and 45 s and 1.7 GB for 100,000 (31 MB). Load large data with `PUT` and `COPY INTO`. Up to v0.15.0 a request of more than 2 MB failed with HTTP status 413 (#958). Far past the limit of 64 MB the server answers while the client is still sending: the JDBC driver (4.4.2) shows the error at 70 MB, but a broken connection at 100 MB. The Python, Node.js and Go drivers show the error there too.
- Where the used memory is limited, as a container's is, the turns keep it in bounds, but nothing stops a statement that needs more than there is. Peaks in containers with a release build, in MB, on a server that had inserted 30,000 rows into another table before. The third column is without the allocator's setting (see 5):

  | Clients at once | Container | v0.14.10 | Now | Without the setting |
  |---|---|---|---|---|
  | 40 with `SELECT *` from 1,500 columns, four times | 512 | 238 | 128 | 264 |
  | 40 with `SELECT * EXCLUDE` of that table, three times | 512 | 226 | 143 | 197 |
  | 40 that join that table to itself, four times | 512 | 164 | 159 | 197 |
  | 8 with `SELECT a.*` of that table eight times, four times | 512 | 288 | 242 | 376 |
  | 50 that join that table to itself with `USING`, three times | 512 | killed | 193 | 447 |
  | 200 with that join and 300 columns, twice | 512 | 406 | 275 | killed |
  | 40 with a full join with `USING`, three times | 512 | killed | 290 | killed |
  | 40 that join four such tables with `USING`, twice | 512 | killed | 403 | killed |
  | 10 with `INSERT`s of 5,000 rows, five times | 512 | 381 | 218 | 426 |
  | 40 with the same | 2,048 | 1,253 | 261 | 636 |
  | 50 with `INSERT`s of 1,000 rows, five times | 512 | 422 | 99 | 193 |
  | 4 with `INSERT`s of 30,000 rows, five times | 2,048 | 1,185 | 996 | 1,264 |
  | 100 with 300 conditions, five times | 512 | 311 | 82 | 138 |
  | 60 that fetch 33,000 rows, ten times | 2,048 | 228 | 206 | 276 |
  | 30 with a mix of twelve statements, twelve times | 1,024 | 859 | 239 | 462 |
  | 6 with large and ordinary statements over the 1,500 columns, four times | 640 | 305 | 326 | 515 |

  In less than 512 MB a load can be killed that v0.14.10 survives, once the server has inserted rows into a table with 1,500 columns: idle, it then holds about 174 MB, where v0.14.10 holds 134. That is no leak, but less is left for the statements:

  | Clients at once, after such inserts | Container | v0.14.10 | Now |
  |---|---|---|---|
  | 40 with six `INSERT … SELECT` each | 230 | killed in 0 of 5 runs | 5 of 5 |
  | the same | 256 | 0 of 4 | 1 of 4 |
  | 20 that join 36,000 rows to themselves | 230 | survives | killed |
  | 100 that join the 1,500 columns with `ON` | 340 | 0 of 3 | 3 of 3 |

  Give the container at least 512 MB. There, no load that v0.14.10 survives was killed with the setting.

  In the first table, the last row is where three large plans beside two others show most. While so many clients send them at once, `INSERT`s of 1,000 to 30,000 rows take 10 to 25 % longer than in v0.14.10.

- While 20 clients repeat a sum of 200 terms (5 s each) or insert 5,000 rows, a small query takes 2 ms. In v0.14.10 it waited for them, 48 s and 0.3 s. Beside 20 queries that are evaluated for seconds it takes 14 ms, rarely more than a second, in both versions, since the engine evaluates on two threads.

## Try it

```sql
SELECT 1 + 1 + 1;                    -- 3; with more than 1,000 operators SNOWMOCK-0001
SELECT ((((1))));                    -- 1; with more than about 50 brackets SNOWMOCK-0001
SELECT 1 WHERE 1 = 1 OR 1 = 2;       -- 1; with more than 12,000 conditions 001796
```
