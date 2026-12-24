# Text, number and window functions (fidelity L2)

Functions that share a name with one of the engine's but not its rules. The statements behind every rule here were recorded on Snowflake on 2026-12-25 (#384), unless it says otherwise.

## How Snowflake does it

- **`POSITION(needle, text[, start])`**, also `CHARINDEX` and `POSITION(needle IN text)`, counts characters from 1 and gives 0 for no match. A start of 0 or less is 1. An empty needle is at 1, or nowhere if the start is past the last character.
- **Text arguments** can be numbers, booleans or dates, which are read as `::VARCHAR` writes them: `REGEXP_REPLACE(1.5::FLOAT, '1', '2')` is `2.5`.
- **`REGEXP_LIKE`**, `RLIKE` and the operators `RLIKE` and `REGEXP` are true only if the pattern matches the whole text, also with the parameter `m`.
- **`REGEXP_REPLACE(text, pattern[, replacement[, position[, occurrence[, parameters]]]])`** replaces every match, or the one that a positive `occurrence` names. Without a replacement it removes them. In the replacement `\1` is a group, `\0` the match and `\\` a backslash (each written with two backslashes per backslash in a string constant); `$1` is plain text. A pattern that can match nothing also matches between characters, but the empty pattern replaces nothing, and `REGEXP_COUNT` and `REGEXP_INSTR` give 0 for it.
- **`REGEXP_INSTR(text, pattern[, position[, occurrence[, option[, parameters[, group]]]]])`** gives the place of a match, or with option 1 the place after it.
- **Patterns** have `\w`, `\d`, `\s`, `\b` and `[[:alpha:]]` for ASCII characters only, though `i` matches `É` with `é`. There are no groups that start with `(?`, so no flags and no look-ahead, and no `\1` in a pattern.
- **Parameters** are `c`, `i`, `m`, `s` and `e`; of `c` and `i` the last one counts. Another letter fails with `100050`, which quotes all parameters, and a pattern that isn't valid with `100048`. A replacement that ends in a single backslash, has one before a letter or names a group that the pattern lacks fails with `100077`, but only if there is a match to replace. A position below 1 or an occurrence below 0 fails with `100050`. The text starts at the position, so `^` matches there.
- **A bad number** fails: `LN` and `LOG` with `100043` (also a base of 1), `ACOS`, `ASIN`, `ACOSH`, `ATANH` and `SQRT` with `100044`, a fractional power of a negative number with `100053`, and `FACTORIAL` of a negative number or one above 33 with `100045`. `ATANH(1)` and `POWER(0, -1)` are infinite, and NaN gives NaN. `LOG` always takes a base; one argument fails with `000938`.
- **`ASCII`** is the first byte of the text in UTF-8, so 195 for `é`, and 0 for an empty text.
- **`RANDOM`** is a signed 64-bit integer. With a seed, two calls beside each other give the same number, each row has its own, and the numbers are the same every time. A call counts only the rows that reach it: inside `IFF(id = 3, RANDOM(7), 0)` row 3 gets the number that `RANDOM(7)` beside it gave row 1. A seed that isn't a constant fails with `001015`.
- **`FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE`** read the whole partition when the query writes no frame, where `SUM` and `MAX` read up to the current row. They need an `OVER` (`002064`; not recorded for `NTH_VALUE`). The position of `NTH_VALUE` is a whole constant (`001015`), not 0 (`001046`) and not negative (`100050`). NULLs sort last in ascending order and first in descending order.
- **An `ORDER BY`** is needed by these three and by `RANK`, `DENSE_RANK`, `ROW_NUMBER`, `LAG` and `NTILE` (`002061`).
- **An unknown function** fails with `002139`. That includes many names that other databases have: `STRPOS`, `BTRIM`, `INSTR`, `NOW`, `LOG10`, `STRING_AGG`, `BOOL_AND`, `MEAN` and some 70 others. A column that doesn't exist fails first, so `DATEPART(year, d)` fails with `000904` for `YEAR`. `BIT_AND`, `BIT_OR` and `BIT_XOR` take two numbers and are no aggregates (`000938`).

References: [POSITION](https://docs.snowflake.com/en/sql-reference/functions/position), [REGEXP_LIKE](https://docs.snowflake.com/en/sql-reference/functions/regexp_like), [REGEXP_REPLACE](https://docs.snowflake.com/en/sql-reference/functions/regexp_replace), [RANDOM](https://docs.snowflake.com/en/sql-reference/functions/random), [LAST_VALUE](https://docs.snowflake.com/en/sql-reference/functions/last_value).

## How snowmock does it

`snowmock-sql` rewrites calls that the engine would parse with another meaning (`functions.rs`):

- the operators `RLIKE` and `REGEXP` become calls of `regexp_like`;
- the three window functions get the frame `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` if none is written;
- a call of a function that Snowflake doesn't have becomes one of `snowmock_unknown`, which fails (`names.rs`). The engine keeps the functions, as it needs some itself (`TRIM` is its `btrim`). The names that Snowflake has come from the registry (`registry/features.yaml`), so an update of the engine adds none; a test compares the two;
- a string constant with a backslash goes to the engine in dollar quotes. The statement is printed and parsed again, and the second parser would read the backslash as another escape: `'\\.'` arrived as `.`. The pattern of a `LIKE` without `ESCAPE` gets its backslashes doubled (by a call of `REPLACE` if it isn't a constant), as they are plain on Snowflake and escapes in the engine.

`snowmock-exec` registers its own functions over the engine's:

- `text_search.rs`: `POSITION` and `ASCII`. `POSITION(a IN b)` is planned as the same function (`null_args.rs`).
- `regexp.rs`: the regular expression functions, on the `regex` crate. `regexp_syntax.rs` writes a pattern in the crate's syntax and finds most errors. Each thread keeps the last compiled patterns, also when they come from a column.
- `domains.rs`: the functions that fail for some numbers.
- `random.rs`: `RANDOM`. A call with a seed counts its rows, so a statement with one runs in a single thread.
- `value_windows.rs`: the errors of the window functions.
- `args.rs`: which types are read as text.

**Guards.** A bad number, or a bad pattern from a column, fails only on rows that are evaluated. `IFF`, `CASE`, `NVL` and `COALESCE` skip the others, and in a `WHERE` these functions run after the conditions that can't fail, as conversions do ([casts](casts.md)). For a condition above a join, `domains.rs` and `regexp.rs` have a second form of each function that gives NULL where it would fail. It is used in the copy of the condition that goes below the join.

**Pruning.** `REGEXP_LIKE(col, 'abc.*')` skips partitions as `col LIKE 'abc%'` would ([pruning](pruning.md)). This works for a pattern that starts with plain characters and has no `|` and no parameters.

## Differences

- The numbers of `RANDOM` with a seed aren't Snowflake's.
- `FACTORIAL` of 21 to 33 fails with `SNOWMOCK-0001` (#384).
- `ACOSH` and `CBRT` can differ in the last digit.
- The reason in `100048` is the `regex` crate's for errors that aren't recorded, such as `[z-a]`. The crate's `*?`, `\A`, `\z`, `\p{…}` and `a**` work and may not on Snowflake: `REGEXP_REPLACE('aaa', 'a*?', 'x')` and which side of `a|ab` wins aren't recorded.
- Not recorded, so snowmock's choice: a class such as `[[:foo:]]` fails with `100048`; an empty needle in an empty text is at 1; `LEAD`, `PERCENT_RANK` and `CUME_DIST` need an `ORDER BY` as `LAG` does.
- `REGEXP_INSTR` with the parameter `e`, with option 1 and a group, or with an option other than 0 and 1 fails with `SNOWMOCK-0001`. `REGEXP_SUBSTR` isn't supported.
- `NTH_VALUE … FROM LAST` is a syntax error (`001003`), and a position that is a constant expression or a string fails with `SNOWMOCK-0001`.
- `LIKE` with `ESCAPE`, or with a number or boolean as pattern, isn't supported (#384).
- A time or timestamp as the text or pattern of these functions fails with `SNOWMOCK-0001`. A `FLOAT` has the text of snowmock's `::VARCHAR`, which is `1.0` for a whole one and `1e20` for a large one. Snowflake's text for these isn't recorded and is probably `1` and `1e+20`, so `REGEXP_LIKE(1::FLOAT, '1')` is false here.
- Errors that quote an argument (`001015`, `002064`) show an expression in the engine's form.
- Some names that only the engine is known to have still work, most of them for arrays and maps (`LIST_SUM`, `ELEMENT_AT`, …; `NOT_RECORDED` in `functions.rs`). A function that Snowflake has and snowmock lacks fails with `002139` too, and is named instead of the unknown one around it. `ROW(1, 2)` fails with `002090`, recorded only as an item of a select list.

## Try it

```sql
SELECT POSITION('b', 'abcb', 3);                          -- 4
SELECT REGEXP_LIKE('abc', 'b'), 'abc' RLIKE '.*b.*';      -- FALSE, TRUE
SELECT REGEXP_REPLACE('ab', '(a)(b)', '\\2\\1');          -- ba
SELECT x, IFF(x > 0, LN(x), NULL) FROM VALUES (1), (0) AS t (x);
SELECT x, LAST_VALUE(x) OVER (ORDER BY x) FROM VALUES (1), (2) AS t (x);  -- 2, 2
SELECT LN(0);                                             -- 100043
```
