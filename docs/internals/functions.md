# Text, number and window functions (fidelity L2)

Functions that share a name with one of the engine's but not its rules. The statements behind every rule here were recorded on Snowflake on 2026-12-25 (#384), unless it says otherwise.

## How Snowflake does it

- **`POSITION(needle, text[, start])`**, also `CHARINDEX` and `POSITION(needle IN text)`, counts characters from 1 and gives 0 for no match. A start of 0 or less is 1. An empty needle is at 1, or nowhere if the start is past the last character.
- **`REPLACE(text, from[, to])`** without `to` removes `from`.
- **`INITCAP(text[, delimiters])`** writes the first character of each word in upper case and the rest in lower case. A word starts after a space, a tab, a line feed, a carriage return or one of ``! ? @ " ^ # $ & ~ _ , . : ; + - * % / | \ [ ] ( ) { } < >``, so `o'neil` is one word, and so are `a=b` and `1abc`. With delimiters only those count, none if they are empty. They have to be a constant (`001015`). Recorded 2026-12-26 ([strings.txt](../../crates/service/tests/recorded_calls/strings.txt)).
- **`SPLIT_PART`** takes part 0 for the first one.
- **`FACTORIAL`** is a `NUMBER(37,0)`, up to 33.
- **Text arguments** can be numbers, booleans, dates, times or timestamps, which are read as `::VARCHAR` writes them: `REGEXP_REPLACE(1.5::FLOAT, '1', '2')` is `2.5`. A `VARIANT` is read as text, or as a number where a number belongs (recorded 2026-12-26).
- **`REGEXP_LIKE`**, `RLIKE` and the operators `RLIKE` and `REGEXP` are true only if the pattern matches the whole text, also with the parameter `m`.
- **`REGEXP_REPLACE(text, pattern[, replacement[, position[, occurrence[, parameters]]]])`** replaces every match, or the one that a positive `occurrence` names. Without a replacement it removes them. In the replacement `\1` is a group, `\0` the match and `\\` a backslash (each written with two backslashes per backslash in a string constant); `$1` is plain text. A pattern that can match nothing also matches between characters and right after another match (`a*` matches twice in `aaa`, recorded 2026-12-26), but the empty pattern replaces nothing, and `REGEXP_COUNT` and `REGEXP_INSTR` give 0 for it.
- **`REGEXP_INSTR(text, pattern[, position[, occurrence[, option[, parameters[, group]]]]])`** gives the place of a match, or with option 1 the place after it. Another option fails with `100050`. With the parameter `e` both are about the group.
- **`REGEXP_SUBSTR(text, pattern[, position[, occurrence[, parameters[, group]]]])`** gives a match, or NULL. `REGEXP_SUBSTR_ALL`, also `REGEXP_EXTRACT_ALL`, gives an array of the matches from the occurrence on, empty if there is none. Both give NULL for the empty pattern. The type of `REGEXP_SUBSTR` is as long as the longer of the text and the pattern (recorded 2026-12-26, #569).
- **Groups** count in `REGEXP_SUBSTR`, `REGEXP_SUBSTR_ALL` and `REGEXP_INSTR` when one is given, also without the parameter `e`; with `e` and none given it is the first one, if the pattern has one. Group 0 is the whole match. A group that the pattern lacks gives NULL, or 0 in `REGEXP_INSTR`. One that isn't part of the match is an empty string, and `REGEXP_INSTR` gives the position that the search started at, not a place in the match. A negative group fails with `100050`.
- **`STARTSWITH`, `ENDSWITH` and `CONTAINS`** take two texts or two binary values, which they compare byte by byte, so `CONTAINS(x'ABCD', x'BC')` is false. One of each fails with `001044`.
- **`EDITDISTANCE(a, b[, max])`** is the Levenshtein distance in characters, `max` at most; a negative `max` is 0.
- **`TO_BOOLEAN` and `TRY_TO_BOOLEAN`** are the casts to `BOOLEAN` for a text, a boolean and, without `TRY_`, a number (zero is false) or a `VARIANT`. A `FLOAT`, a date, a time, a timestamp or binary fails with `001007`, a number in `TRY_TO_BOOLEAN` with `001065`, also a `VARIANT` or a `NULL` written there.
- **The words** that `TO_BOOLEAN`, a cast and a `BOOLEAN` column take are `true`, `t`, `yes`, `y`, `on`, `1`, `false`, `f`, `no`, `n`, `off` and `0`, in any case and with white space around them.
- **`EQUAL_NULL(a, b)`** is `a IS NOT DISTINCT FROM b`: the values are compared as `=` compares them, two `NULL`s are equal, and the result is never `NULL` (recorded 2026-12-26, #651; `recorded_calls/booleans.txt`).
- **`BOOLAND`, `BOOLOR`, `BOOLXOR` and `BOOLNOT`** take numbers, strings and `VARIANT`s, not booleans (`001044`). Each argument is read as a `NUMBER(18,0)`, so `0.3` and `0.4` are false and `0.6` is true; 0 is false. `BOOLAND` and `BOOLOR` are `NULL` only where the other value doesn't decide, `BOOLXOR` and `BOOLNOT` for any `NULL`.
- **`UNICODE(s)`** is the code point of the first character, 0 for an empty text, and **`RTRIMMED_LENGTH(s)`** the length without the spaces at the end (only spaces, not tabs or line feeds). Both are `NUMBER(18,0)` and read a number, boolean, date or `VARIANT` as its text, not a binary value (`001044`, which names `RTRIM` for the second).
- **`JAROWINKLER_SIMILARITY(a, b)`** is the Jaro-Winkler similarity in percent, cut to a whole number: letters count in any case, a common beginning of up to 4 characters adds to it where the Jaro similarity is over 0.7, and an empty text is 0.
- **`HAVERSINE(lat1, lon1, lat2, lon2)`** is the distance in kilometres on a sphere of radius 6371, a `FLOAT` (recorded 2026-12-26, #651; `recorded_calls/measures.txt`).
- **`UUID_STRING()`** is a random UUID of version 4, another one for each call and row. `UUID_STRING(uuid, name)` is the version 5 UUID of the two; a NULL name is an empty one, and a `uuid` that isn't one with hyphens, or is NULL, fails with `100156`.
- **`BITAND`, `BITOR`, `BITXOR`, `BITNOT`, `BITSHIFTLEFT` and `BITSHIFTRIGHT`**, also as `BIT_AND` and so on, read a number, a string or a `VARIANT` as a whole number, rounded half away from zero, and work on 128 bits in two's complement: `BITSHIFTLEFT(1, 127)` is negative and a shift by 128 or more gives 0, or -1 for a negative number shifted right. A negative shift fails with `100050`. On binary values they keep the length; two of different lengths fail with `100544` without `'LEFT'` or `'RIGHT'`, the side the shorter one is padded on. A result has the digits of the longest argument, one more for `BITOR` and 2 at least for the others (recorded 2026-12-26, #569).
- **`WIDTH_BUCKET(x, min, max, n)`** is the part of the range that holds `x`, from 1, with 0 before it and `n + 1` from its end on, and counts downwards if `min` is larger. `n` is rounded; unless it is positive and `min` differs from `max` the call fails with `100150`.
- **Patterns** have `\w`, `\d`, `\s`, `\b` and `[[:alpha:]]` for ASCII characters only, though `i` matches `É` with `é`. There are no groups that start with `(?`, so no flags and no look-ahead, and no `\1`, `\A`, `\z`, `\p` or `\Q` in a pattern. A count is 1000 at most. No repetition is lazy: `X*?` is `(X*)?`, as greedy as `X*`, so `REGEXP_REPLACE('<a>x<b>', '<.*?>', '')` is empty (recorded 2026-12-26). A backslash before an ASCII character that is no letter or digit, a space too, stands for that character. Of the sides of `a|ab` the first that matches wins.
- **Parameters** are `c`, `i`, `m`, `s` and `e`; of `c` and `i` the last one counts. Another letter fails with `100050`, which quotes all parameters, and a pattern that isn't valid with `100048`. A replacement that ends in a single backslash, has one before a letter or names a group that the pattern lacks fails with `100077`, but only if there is a match to replace. A position below 1 or an occurrence below 0 fails with `100050`. The text starts at the position, so `^` matches there.
- **A bad number** fails: `LN` and `LOG` with `100043` (also a base of 1), `ACOS`, `ASIN`, `ACOSH`, `ATANH` and `SQRT` with `100044`, a fractional power of a negative number with `100053`, and `FACTORIAL` of a negative number or one above 33 with `100045`. `ATANH(1)` and `POWER(0, -1)` are infinite, and NaN gives NaN. `LOG` always takes a base; one argument fails with `000938`.
- **`ASCII`** is the first byte of the text in UTF-8, so 195 for `é`, and 0 for an empty text.
- **`RANDOM`** is a signed 64-bit integer, as a `NUMBER(19,0)`. With a seed, two calls beside each other give the same number, each row has its own, and the numbers are the same every time. A call counts only the rows that reach it: inside `IFF(id = 3, RANDOM(7), 0)` row 3 gets the number that `RANDOM(7)` beside it gave row 1. A seed that isn't a constant fails with `001015`.
- **`FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE`** read the whole partition when the query writes no frame, where `SUM` and `MAX` read up to the current row. The position of `NTH_VALUE` is a whole constant (`001015`), also as a string, not 0 or NULL (`001046`) and not negative (`100050`). NULLs sort last in ascending order and first in descending order.
- **An `OVER`** (`002064`) with an `ORDER BY` (`002061`) is needed by these three and by `RANK`, `DENSE_RANK`, `ROW_NUMBER`, `LAG`, `LEAD`, `NTILE`, `PERCENT_RANK` and `CUME_DIST`.
- **`IGNORE NULLS` inside the parentheses** (`LAST_VALUE(UPPER(s) IGNORE NULLS)`) is the window function's, whatever the argument is (recorded 2026-12-26, #581). `snowmock-sql` writes it after the parentheses (`outer_null_treatment`): the parser takes a clause that follows a call for that call's, and until v0.14.13 the clause was then dropped, so NULLs came back.
- **`WINDOW w AS (…)`** and `OVER w` are a syntax error (`001003`, recorded 2026-12-26).
- **`DIV0(a, b)`** is `a / b` with the types of `/`, and 0 where `b` is 0. `DIV0NULL(a, b)` is `DIV0(a, ZEROIFNULL(b))`, also in its messages. **`MOD(a, b)`** is `a % b`. **`ZEROIFNULL`** of a `NUMBER(p,s)` is a `NUMBER(max(p, s+2), s)` and reads a string as a `FLOAT`. **`NULLIFZERO`** keeps the type of its argument, a string too, which has to be a number. **`SQUARE`** is a `FLOAT`. Except for `NULLIFZERO` they refuse a boolean (`001044`). Recorded 2026-12-26 ([zero.txt](../../crates/service/tests/recorded_calls/zero.txt)).
- **An unknown function** fails with `002139`. That includes many names that other databases have: `STRPOS`, `BTRIM`, `INSTR`, `NOW`, `LOG10`, `STRING_AGG`, `BOOL_AND`, `MEAN`, `LIST_SUM` and some 160 others. In the default of a column it fails at `CREATE TABLE` and `ALTER TABLE … ADD COLUMN`. With an `OVER` it fails with `002060`, and with a schema (`PUBLIC.FOO(1)`) with `002141`. A column that doesn't exist fails first, so `DATEPART(year, d)` fails with `000904` for `YEAR`. `BIT_AND`, `BIT_OR` and `BIT_XOR` take two numbers and are no aggregates (`000938`, with an `OVER` `002060`). A quoted name works in any case: `"Ceil"(1.5)`. `ROW` is refused as an item of a select list (`002090`) and works elsewhere.

References: [POSITION](https://docs.snowflake.com/en/sql-reference/functions/position), [REGEXP_SUBSTR](https://docs.snowflake.com/en/sql-reference/functions/regexp_substr), [EDITDISTANCE](https://docs.snowflake.com/en/sql-reference/functions/editdistance), [REGEXP_LIKE](https://docs.snowflake.com/en/sql-reference/functions/regexp_like), [REGEXP_REPLACE](https://docs.snowflake.com/en/sql-reference/functions/regexp_replace), [RANDOM](https://docs.snowflake.com/en/sql-reference/functions/random), [LAST_VALUE](https://docs.snowflake.com/en/sql-reference/functions/last_value).

## How snowmock does it

`snowmock-sql` rewrites calls that the engine would parse with another meaning (`functions.rs`):

- the operators `RLIKE` and `REGEXP` become calls of `regexp_like`;
- `LIKE ANY`, `ILIKE ANY` and `LIKE ALL` become a `LIKE` for each pattern, joined by `OR` or `AND` in a balanced tree (`like_any.rs`, recorded 2026-12-26 in `tests/recorded/like_any.txt`). A `NULL` written among other patterns is left out, as on Snowflake: `'abc' LIKE ANY ('x', NULL)` is `FALSE`. A computed one, such as `NULL::VARCHAR` or a column, counts as in any condition;
- the three window functions get the frame `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` if none is written;
- a call that Snowflake refuses for the name of the function becomes one of `snowmock_unknown`, which fails (`names.rs`). The engine keeps the functions, as it needs some itself (`TRIM` is its `btrim`). The names that Snowflake has come from the registry (`registry/features.yaml`), where a name that ends with `_`, such as `TO_TIMESTAMP_`, stands for one with `LTZ`, `NTZ` and `TZ` each, so an update of the engine adds none; a test checks that each engine function is in the registry or refused;
- the statement is printed and parsed again, so its constants are escaped again first (`print.rs`, [micro-partitions](micro-partitions.md)). Without that `'\\.'` arrived as `.`, and `'a''''b'` lost a quote. The default of a column is kept in the catalog as such text; one that an earlier version stored is read as before. The pattern of a `LIKE` without `ESCAPE` gets its backslashes doubled (by a call of `REPLACE` if it is a string but no constant, `snowmock_like_pattern` in `concat.rs`), as they are plain on Snowflake and escapes in the engine.

`snowmock-exec` registers its own functions over the engine's:

- `text_search.rs`: `POSITION` and `ASCII`. `POSITION(a IN b)` is planned as the same function (`null_args.rs`).
- `text_match.rs`: `STARTSWITH`, `ENDSWITH`, `CONTAINS` (in place of the engine's) and `EDITDISTANCE`.
- `to_boolean.rs` plans `TO_BOOLEAN` and `TRY_TO_BOOLEAN` as casts and reads the words of a text, which `as_text.rs` and `session_formats.rs` use for casts and columns, and `uuid_string.rs` has `UUID_STRING`.
- `measures.rs` has `UNICODE`, `RTRIMMED_LENGTH`, `JAROWINKLER_SIMILARITY` and `HAVERSINE`.
- `bool_funcs.rs` plans the `BOOL…` functions as casts to `DECIMAL(18,0)` and comparisons with 0. `snowmock-sql` writes `EQUAL_NULL(a, b)` as `a <=> b`, the engine's `IS NOT DISTINCT FROM` that it asks its planners about.
- `bitwise.rs` has the `BIT…` functions, one for each name, and `width_bucket.rs` `WIDTH_BUCKET`.
- `regexp.rs`: the regular expression functions, on the `regex` crate. `regexp_syntax.rs` writes a pattern in the crate's syntax and finds most errors. Each thread keeps the last compiled patterns, also when they come from a column: those used last, 256 small ones or fewer large ones, 16 MB in all (64 MB while a batch is read). A result of `REGEXP_REPLACE` or `REPLACE` (`concat.rs`) longer than 134,217,728 characters fails with `100078` before it is built. That is Snowflake's limit too (recorded for both: 134,217,728 pass, two more fail). The engine evaluates constants again in each of its passes, so a call of constants that is too long becomes one that fails at once.
- `domains.rs`: the functions that fail for some numbers.
- `random.rs`: `RANDOM`. A call with a seed counts its rows, so a statement with one runs in a single thread. Each reading of a CTE has its own count, so both have the same numbers, as on Snowflake (recorded).
- `value_windows.rs`: the errors of the window functions.
- `zero_funcs.rs`: `DIV0`, `DIV0NULL`, `MOD`, `ZEROIFNULL`, `NULLIFZERO` and `SQUARE`. The divisions are planned by `arith.rs`, as `/` and `%` are.
- `args.rs`: which other types are read as text. `as_text.rs` writes that text, and `variant/implicit.rs` reads a `VARIANT`.

**Guards.** A bad number, or a bad pattern from a column, fails only on rows that are evaluated. `IFF`, `CASE`, `NVL` and `COALESCE` skip the others. In their arguments and conditions `AND` and `OR` evaluate a side that can fail only where the sides before it leave the result open (`inside.rs`; `chains.rs` keeps the engine's simplifier from moving a condition that stands there twice in front of its guards), so `IFF(x > 0 AND LN(x) > 0, 1, 0)` runs, and `IFF(LN(x) > 0 AND x > 0, 1, 0)` fails, as on Snowflake. This holds for divisions and conversions too. In a `WHERE` these functions run after the conditions that can't fail, in the order written, as conversions do ([casts](casts.md)). A comparison of a path (`v:z = 1`, `v:z::VARCHAR = '1'`) can't fail, so it goes first too, and a cast of a `VARIANT` to a number after it; `IS_INTEGER`, `TYPEOF`, `AS_INTEGER`, `TRY_PARSE_JSON`, `TO_JSON` and `ARRAY_CONTAINS` keep their place, so `1/n > 0 AND IS_INTEGER(v:n)` fails (recorded 2026-12-26). Only `ACOS` and `ASIN` go before conversions to numbers, wherever in an `AND` they are written: `s::INT > 1 AND ACOS(x) > 0.1` runs if `ACOS` excludes the rows with a bad `s`, and with `LN`, `LOG`, `SQRT`, `POWER`, `ACOSH`, `ATANH` or `FACTORIAL` in its place it fails (recorded 2026-12-25). Beside those functions and divisions, and in an `OR`, `ACOS` and `ASIN` keep the order written (recorded). If one of those stands between them and a conversion, as in `s::INT > 1 AND LN(y) > 0 AND ACOS(x) > 0.1`, all keep it: that isn't recorded, and the conversion may guard the logarithm and that the `ACOS`. For a condition above a join, `domains.rs` and `regexp.rs` have a second form of each function that gives NULL where it would fail. It is used in the copy of the condition that goes below the join.

**`IS NULL`.** The engine answers it for an expression that is declared NOT NULL without computing it. `is_null.rs` declares the expression nullable where it can fail, so that `regexp_like(s, p) IS NULL` or `s::INT IS NULL` fails as on Snowflake, also for a column of a subquery, CTE or view that holds such an expression (recorded 2026-12-26).

**Pruning.** `REGEXP_LIKE(col, 'abc.*')` skips partitions as `col LIKE 'abc%'` would ([pruning](pruning.md)). This works for a pattern that starts with plain characters and has no `|` and no parameters.

## FILTER, TRANSFORM and REDUCE

- The elements of an array reach the lambda as `VARIANT` values, so `x + 1` is a `FLOAT`. A parameter with a type (`x int -> …`) is cast where it is read (`snowmock-sql`).
- A SQL NULL element is NULL in the lambda, and a NULL that `TRANSFORM` gets is `undefined` in its array. A `VARIANT` that is no array counts as an array of itself; a JSON null as no array.
- A second parameter is the element's place, from 0.
- `REDUCE` keeps its value in the type that the lambda gives: the body is planned until the two agree (`higher_order.rs`).

## Differences

- `REDUCE` is `SNOWMOCK-0001` for a lambda that gives more decimal places each round (`a * 1.5`), and for a start that would be written or rounded otherwise as the lambda's type (a `FLOAT` start with a string lambda). An aggregate in a lambda is `SNOWMOCK-0001` (Snowflake: `001156`). `001044` for these functions has no place.

- `LAG` and `LEAD` take `IGNORE NULLS` inside the parentheses too, a syntax error on Snowflake.
- A Jaro similarity of exactly 0.7 gets nothing for its beginning; what Snowflake does there isn't recorded. The three functions of texts refuse a `TIMESTAMP_LTZ` and a `TIMESTAMP_TZ`.
- `EQUAL_NULL` of a boolean and a number or a string is `SNOWMOCK-0001`, as `=` of them is; Snowflake compares them.
- A date, time or timestamp compared with a number or boolean fails with `001038` in `EQUAL_NULL` as on Snowflake, but `=`, `IS NOT DISTINCT FROM` and `DECODE` answer `FALSE` for some of these, where Snowflake fails.
- `s::INT > 1 AND SQUARE(n) > 1` runs if `n` excludes the rows with a bad `s`. Snowflake converts first and fails with `100038` (recorded 2026-12-26).
- `ZEROIFNULL(COUNT(x))` is a `NUMBER(38,0)`, on Snowflake a `NUMBER(18,0)`, as everywhere a count is used ([arithmetic](arithmetic.md)). `NULLIFZERO(NULL)` has the type `VARCHAR`, as `NULL` itself.
- The numbers of `RANDOM` with a seed aren't Snowflake's. `SUM(RANDOM(1))` failed there with an internal error (`000603`) and works here.
- The precision of a `BIT…` result differs for some constants: `BITOR(1.5, 1.25)` and `BITOR(-2.5, 0)` are `NUMBER(3,0)` on Snowflake and `NUMBER(2,0)` here. A value that rounds up to more digits than its type (`BITOR(99999999.99, 0)`) is returned as it is; not recorded on Snowflake.
- A string with more than 38 digits fails with `100038` in the `BIT…` functions, and `WIDTH_BUCKET` counts 12 places of a string. Not recorded.
- `WIDTH_BUCKET` over a `FLOAT` range that isn't finite, or with numbers too large to divide exactly, fails with `SNOWMOCK-0001`. Not recorded on Snowflake.
- `BITSHIFTLEFT` can give -2^127, which has more digits than a `NUMBER(38,0)`. `ABS` of it gives it back, where Snowflake fails (recorded 2026-12-26), and other arithmetic on it fails with `SNOWMOCK-0001`.
- A `VARIANT` in a `BIT…` function counts as a string from a column for the precision, so `BITAND(PARSE_JSON('5'), 1)` is `NUMBER(13,0)` here and `NUMBER(2,0)` for a JSON `null` on Snowflake.
- A CTE with `UUID_STRING()` that is read twice has other values in each reading; on Snowflake both have the same (recorded).
- Without a seed, a CTE with `RANDOM()` that is read twice has other numbers in each reading. On Snowflake both have the same.
- `INITCAP` of a number, boolean, date or timestamp, and `REPLACE` of a number, fail with `SNOWMOCK-0001`; Snowflake reads them as text.
- `ACOSH` and `CBRT` can differ in the last digit.
- The reason in `100048` is the `regex` crate's for errors that aren't recorded.
- Not recorded, so snowmock's choice: which error comes first if a call has several, and that a single backslash in an open bracket (`[a\`) is the trailing one.
- A side of an `AND` or `OR` that an earlier side decides isn't read, even where it can fail before that shows: `c AND (LN(x) > 0 OR c)` is `c`. Not recorded on Snowflake.
- `SELECT x > 0 AND LN(x) > 0` and `COALESCE(IFF(x > 0, NULL, 0), LN(x))` give a result where Snowflake reads the logarithm on every row and fails with `100043` ([casts](casts.md)).
- `IFF(id = 1 AND v:n::INT = 5, 1, 0)` runs if `id = 1` excludes the rows with a bad `v:n`, and so does `IFF(IS_INTEGER(v:n) AND v:n::INT = 5, 1, 0)`. Snowflake casts the `VARIANT` on every row there and fails with `100071`; in a `WHERE` both run (recorded 2026-12-26).
- A condition on one side of a join that can fail, in the `ON` of an outer join or in an `EXISTS` or `IN` subquery, reads all rows of that side here. Snowflake left out the rows whose key matches nothing first, so `a LEFT JOIN b ON a.id = b.id AND LN(b.x) >= 0`, `… AND 1 / b.x > 0` over a `FLOAT` and `EXISTS (SELECT 1 FROM b WHERE b.id = a.id AND LN(b.x) >= 0)` answer there although a row of `b` without a match has `x = 0`, and fail here with `100043` or `100051`. Over a `NUMBER` the division failed there too (recorded 2026-12-26).
- In a `HAVING`, and in a `WHERE` over a `FLATTEN`, Snowflake keeps the written order: `HAVING LN(SUM(n)) >= 0 AND SUM(n) > 0` fails with `100043` (recorded 2026-12-26). Here the condition that can't fail goes first, as in any `WHERE`. Where a `VARIANT` cast and `LN` both fail (`LN(n) >= 0 AND v:n::INT = 5`), Snowflake reports the cast (`100071`) and snowmock the logarithm.
- Whether Snowflake evaluates a path before a condition written ahead of it depends on the stored values: with numbers and strings under one key, `1/n > 0 AND v:n = 5` failed with `100051` (recorded). Here it runs.
- `SELECT FLATTEN(…)` fails with `SNOWMOCK-0001`, on Snowflake with `002139`; `SELECT UNNEST(…)` has `002139` on both.
- In a `WHERE` after a conversion, a condition with `EXP`, `CBRT`, `ROUND`, `LIKE`, `POSITION`, `ASCII`, `LENGTH`, `UPPER` or a regular expression with a constant pattern goes before it, so `s::INT > 1 AND LENGTH(s) < 2` runs here. Snowflake converts first and fails with `100038` ([casts](casts.md)).
- Recorded on Snowflake, but not followed: `UPPER('a') OVER ()` fails with `002060` and runs here; `DEFAULT PUBLIC.FOO(1)` fails with `002141` at `CREATE TABLE`, here at the first `INSERT`; `NTH_VALUE(x, '1.5')` reads 2; and `LAST_VALUE` with the frame `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW` fails with `002303`.
- `REGEXP_INSTR` is a `NUMBER(38,0)`, on Snowflake `NUMBER(18,0)`.
- With a NULL text, a position or occurrence below 1 that is a constant still fails with `100050` in `REGEXP_SUBSTR_ALL`; Snowflake gives NULL (recorded 2026-12-26).
- Collations aren't supported, so `STARTSWITH`, `ENDSWITH` and `CONTAINS` compare as written. Snowflake follows the collation of the values.
- `REGEXP_REPLACE('baaac', 'a*', 'x', 1, 3)` is `baaaxc`. Snowflake gave `baaaxb` (recorded 2026-12-26), where the last character isn't one of the text at that place.
- `OVER (ORDER BY RANDOM(1))` twice in one select list can give two orders, as the second reads the rows in the order of the first. Not recorded on Snowflake.
- The message for a quoted name that isn't one of a function shows it in upper case and without quotes.
- `NTH_VALUE … FROM LAST` is a syntax error (`001003`), and a position such as `1 + 1` fails with `SNOWMOCK-0001`. `NTH_VALUE(id)` without a position and an `OVER` fails with `002064`, on Snowflake with `000938`.
- `LIKE` with a number or boolean as pattern isn't supported (#384), also with `ANY` or `ALL`.
- **`LIKE ANY`, `ILIKE ANY`, `LIKE ALL`** differ from Snowflake in four ways: patterns from a subquery are `SNOWMOCK-0001` (Snowflake's answers there aren't consistent with a list's); so is more than one pattern where the value or the `ESCAPE` has a `?` or changes each time it is computed (`UUID_STRING()`), or where the value has a `LIKE` itself; the syntax errors of `NOT LIKE ANY`, `NOT LIKE ALL` and `ILIKE ALL` have the code but not the position; and a bind variable that is `NULL` counts as a computed `NULL` (what Snowflake does with one isn't recorded).
- **`LIKE … ESCAPE`** with another character than the backslash works for constant and column patterns (recorded 2026-12-26, #555; `crates/service/tests/recorded/like_escape.txt`): the character makes `%`, `_` or itself plain, is dropped before any other, and a backslash is plain text. A pattern that ends in the escape character fails with `SNOWMOCK-0001`, and so does one in which a non-ASCII escape character escapes itself; Snowflake gives an answer for some such patterns and an error (`100142`, `100049`) for others. `like_escape.rs` writes the pattern with backslashes.
- A `TIMESTAMP_LTZ` or `TIMESTAMP_TZ` as text in `POSITION`, `ASCII`, `STARTSWITH`, `ENDSWITH`, `CONTAINS`, `EDITDISTANCE` and the regular expression functions fails with `SNOWMOCK-0001`; write `::VARCHAR` around a `TIMESTAMP_LTZ`.
- `FACTORIAL` of a `VARIANT` that is no number names `REAL` in its `100071`, on Snowflake `FIXED`.
- Errors that quote an argument (`001015`, `002064`) show an expression in the engine's form.
- A function that Snowflake has and snowmock lacks fails with `002139` too, and is named instead of the unknown one around it. An unknown table function (`TABLE(FOO(1))`) fails with `SNOWMOCK-0001`, on Snowflake with `002142`.

## Try it

```sql
SELECT POSITION('b', 'abcb', 3);                          -- 4
SELECT REGEXP_LIKE('abc', 'b'), 'abc' RLIKE '.*b.*';      -- FALSE, TRUE
SELECT REGEXP_REPLACE('ab', '(a)(b)', '\\2\\1');          -- ba
SELECT REGEXP_SUBSTR('abcabd', 'a(b)(.)', 1, 2, 'e', 2);  -- d
SELECT EDITDISTANCE('kitten', 'sitting');                 -- 3
SELECT x, IFF(x > 0, LN(x), NULL) FROM VALUES (1), (0) AS t (x);
SELECT x, LAST_VALUE(x) OVER (ORDER BY x) FROM VALUES (1), (2) AS t (x);  -- 2, 2
SELECT LN(0);                                             -- 100043
```
