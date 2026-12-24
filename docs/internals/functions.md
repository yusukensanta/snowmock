# Text, number and window functions (fidelity L2)

Functions that share a name with one of the engine's but not its rules. The statements behind every rule here were recorded on Snowflake on 2026-12-25 (#384), unless it says otherwise.

## How Snowflake does it

- **`POSITION(needle, text[, start])`**, also `CHARINDEX` and `POSITION(needle IN text)`, counts characters from 1 and gives 0 for no match. A start of 0 or less is 1. An empty needle is at 1. Numbers are read as text.
- **`REGEXP_LIKE`**, `RLIKE` and the operators `RLIKE` and `REGEXP` are true only if the pattern matches the whole text, also with the parameter `m`.
- **`REGEXP_REPLACE(text, pattern[, replacement[, position[, occurrence[, parameters]]]])`** replaces every match, or the one that a positive `occurrence` names. Without a replacement it removes them. In the replacement `\1` is a group, `\0` the match and `\\` a backslash (each written with two backslashes per backslash in a string constant); `$1` is plain text. A pattern that can match nothing also matches between characters, but the empty pattern replaces nothing.
- **Parameters** are `c`, `i`, `m`, `s` and `e`; of `c` and `i` the last one counts. Another letter fails with `100050`, a pattern that isn't valid with `100048`, a reference to a group that the pattern lacks with `100077`, and a position below 1 or an occurrence below 0 with `100050`.
- **A bad number** fails: `LN` and `LOG` with `100043` (also a base of 1), `ACOS`, `ASIN`, `ACOSH`, `ATANH` and `SQRT` with `100044`, a fractional power of a negative number with `100053`, and `FACTORIAL` of a negative number or one above 33 with `100045`. `ATANH(1)` and `POWER(0, -1)` are infinite, and NaN gives NaN. `LOG` always takes a base; one argument fails with `000938`.
- **`ASCII`** is the first byte of the text in UTF-8, so 195 for `é`, and 0 for an empty text.
- **`RANDOM`** is a signed 64-bit integer. With a seed, two calls beside each other give the same number, each row has its own, and the numbers are the same every time.
- **`FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE`** read the whole partition when the query writes no frame, where `SUM` and `MAX` read up to the current row. They need an `ORDER BY` (`002061`), and `NTH_VALUE` a position other than 0 (`001046`). NULLs sort last in ascending order and first in descending order.
- `CHAR_LENGTH`, `CHARACTER_LENGTH`, `MAKE_DATE`, `BTRIM`, `STRPOS` and `TO_HEX` don't exist (`002139`).

References: [POSITION](https://docs.snowflake.com/en/sql-reference/functions/position), [REGEXP_LIKE](https://docs.snowflake.com/en/sql-reference/functions/regexp_like), [REGEXP_REPLACE](https://docs.snowflake.com/en/sql-reference/functions/regexp_replace), [RANDOM](https://docs.snowflake.com/en/sql-reference/functions/random), [LAST_VALUE](https://docs.snowflake.com/en/sql-reference/functions/last_value).

## How snowmock does it

`snowmock-sql` rewrites calls that the engine would parse with another meaning (`functions.rs`):

- the operators `RLIKE` and `REGEXP` become calls of `regexp_like`;
- the three window functions get the frame `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` if none is written;
- the names that Snowflake doesn't have get a prefix, so the engine doesn't find them. It keeps the functions, as it needs some itself (`TRIM` is its `btrim`);
- a string constant with a backslash goes to the engine in dollar quotes. The statement is printed and parsed again, and the second parser would read the backslash as another escape: `'\\.'` arrived as `.`. The pattern of a `LIKE` without `ESCAPE` gets its backslashes doubled (by a call of `REPLACE` if it isn't a constant), as they are plain on Snowflake and escapes in the engine.

`snowmock-exec` registers its own functions over the engine's:

- `text_search.rs`: `POSITION` and `ASCII`. `POSITION(a IN b)` is planned as the same function (`null_args.rs`).
- `regexp.rs`: the regular expression functions, on the `regex` crate. Each thread keeps the last compiled patterns, also when they come from a column.
- `domains.rs`: the functions that fail for some numbers.
- `random.rs`: `RANDOM`. A call with a seed counts its rows, so a statement with one runs in a single thread.
- `value_windows.rs`: the errors of the window functions.

**Guards.** A bad number, or a bad pattern from a column, fails only on rows that are evaluated. `IFF`, `CASE`, `NVL` and `COALESCE` skip the others, and in a `WHERE` these functions run after the conditions that can't fail, as conversions do ([casts](casts.md)). For a condition above a join, `domains.rs` and `regexp.rs` have a second form of each function that gives NULL where it would fail. It is used in the copy of the condition that goes below the join.

**Pruning.** `REGEXP_LIKE(col, 'abc.*')` skips partitions as `col LIKE 'abc%'` would ([pruning](pruning.md)). This works for a pattern that starts with plain characters and has no `|` and no parameters.

## Differences

- The numbers of `RANDOM` with a seed aren't Snowflake's. A seed that isn't a constant fails with `SNOWMOCK-0001`. A call counts only the rows that reach it, so one inside a branch of `IFF` or `CASE` differs from one with the same seed beside it (not recorded).
- `FACTORIAL` of 21 to 33 fails with `SNOWMOCK-0001` (#384).
- `ACOSH` and `CBRT` can differ in the last digit.
- Regular expressions are those of the `regex` crate. Classes such as `\d` and `\w` match letters and digits of every script, and the reason in `100048` matches Snowflake's only for a missing bracket.
- Not recorded, so snowmock's choice: a position starts the text anew, so `^` matches there; a row with a NULL is NULL even if its pattern isn't valid; a backslash in a replacement before anything but a digit or a backslash fails with `100077`; an empty needle with a start is at that start.
- `REGEXP_INSTR` takes the parameters as fifth argument and the group as sixth, as the engine's did. Snowflake has an option before them. `REGEXP_SUBSTR` isn't supported.
- `NTH_VALUE … FROM LAST` is a syntax error (`001003`), and a negative position fails with `SNOWMOCK-0001`.
- A backslash in the pattern of a `LIKE` is plain text also when the pattern isn't a constant, which isn't recorded. `ESCAPE` isn't supported (#384).
- A float, a boolean or a date as the text or pattern of these functions fails with `SNOWMOCK-0001`, as its text on Snowflake isn't recorded.
- Other names that only the engine knows still work, and an unknown name that isn't in the list above fails with `002140`.

## Try it

```sql
SELECT POSITION('b', 'abcb', 3);                          -- 4
SELECT REGEXP_LIKE('abc', 'b'), 'abc' RLIKE '.*b.*';      -- FALSE, TRUE
SELECT REGEXP_REPLACE('ab', '(a)(b)', '\\2\\1');          -- ba
SELECT x, IFF(x > 0, LN(x), NULL) FROM VALUES (1), (0) AS t (x);
SELECT x, LAST_VALUE(x) OVER (ORDER BY x) FROM VALUES (1), (2) AS t (x);  -- 2, 2
SELECT LN(0);                                             -- 100043
```
