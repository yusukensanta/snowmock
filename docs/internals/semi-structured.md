# VARIANT, OBJECT and ARRAY values (fidelity L2)

## How Snowflake does it

- **Three types.** A `VARIANT` holds one value of any kind: a number, a string, a boolean, JSON `null`, an array, an object, and also a date, time, timestamp or binary value with its type. `OBJECT` and `ARRAY` are a key-value map and a list whose values are `VARIANT`s. Snowflake stores them in a binary form and keeps the paths that many rows share as hidden columns of their own.
- **JSON `null` is not SQL NULL.** `PARSE_JSON('null')` is a value, and `IS NULL` is false for it. A cast of it to a scalar type gives NULL.
- **`PARSE_JSON`** reads JSON text, and more than JSON (recorded 2026-12-25; the test table is `variant/json_recorded.rs`). NULL, an empty string, white space and `undefined` give NULL; a comma alone is JSON `null`. Keys can be names or strings in single quotes (`{a: 'x'}`), a missing element is `undefined` (`[1,,2]`), an object can end with a comma, words can have any case, `NaN` and `Infinity` are numbers, and so are `.5`, `+1`, `007` and `0x1F`; any character can follow a backslash. A key that an object has twice is an error unless the second argument is `'d'`, which keeps the last value. A number without an exponent is exact up to 128 bits and 37 places; any other is a double, and one too large is `Infinity`. The errors (`100069`, `22P02`) name the place as the bytes read so far, and the line from the second on.
- **`TO_JSON`** writes a value as JSON text with no extra white space. The order of the keys is not the order they were written in.
- **`TO_VARIANT` and `::VARIANT`** wrap a value of another type. A string becomes a `VARIANT` string: it is not parsed. A cast calls the function of the same name (`TO_VARIANT`, `TO_OBJECT`, `TO_ARRAY`), so the function's rules are the cast's.
  - `TO_OBJECT` returns the object inside a `VARIANT`, NULL for JSON `null`, and fails for any other kind (`100071`); a value of another type fails while the statement is compiled (`001007`).
  - `TO_ARRAY` returns the array inside a `VARIANT`, NULL for JSON `null`, and wraps any other value as an array of one element.
- **A cast from a `VARIANT`** depends on the value inside it. A string prints with its quotes, and the cast to `VARCHAR` removes them. What can't be converted fails with `100071`, which names the `VARIANT`: `Failed to cast variant value "abc" to FIXED`. A number is no `BOOLEAN`, not even 0 or 1.
- **Comparison and order** (recorded 2026-12-25). A `VARIANT` compares with a number or a boolean as a `VARIANT`: the string `"12"` is not 12, and nothing fails. With a string it compares as a `VARCHAR`. The order is booleans, numbers by value (NaN last), timestamps (`LTZ`, `NTZ`, `TZ`), times, dates, strings, binary, objects, arrays, JSON `null`. Two values of different kinds are never equal, also two timestamps of one moment; two `TIMESTAMP_TZ` are equal when they are the same instant. Arrays compare element by element. Of two objects, the one whose first different key is *later* in the alphabet comes first; with equal keys the values decide. `1`, `1.0` and `1e0` are one group, which shows its first value. `COUNT(DISTINCT v)` leaves JSON `null` out.
- **Dates, times, timestamps and binary** keep their type in a `VARIANT`, an array or an object (recorded 2026-12-25). `TYPEOF` names it, `IS_DATE`, `IS_TIMESTAMP_NTZ` and the like ask for it, and `AS_DATE` and the like give the value or NULL. They print as strings (`"2024-02-29"`, `"00FF"`), so `PARSE_JSON(TO_JSON(v))` holds strings. A `VARIANT` isn't compared or mixed with a `BINARY` (`001038`, `001044` for `||`).
- **Set operations.** The first branch that isn't NULL decides about a column (`UNION`, `EXCEPT` and `INTERSECT` alike, recorded 2026-12-25). A `VARIANT` after a string, a boolean, a date, a time or a timestamp is cast to that type. After an object or an array it is cast to `OBJECT` or `ARRAY`. After a number, or with numbers, booleans, objects and arrays after it, the column is a `VARIANT`. A `VARIANT` before a string, a date or a `BINARY`, and after a `BINARY`, is refused (`001790`). Only the three kinds of timestamp are cast to each other; every other cast to another type but `VARCHAR` fails with `100071`, even a `DATE` to a timestamp.
- **A `TIMESTAMP_LTZ` in a value** is printed in the time zone of the session that reads it, also inside an array or object, in `TO_JSON`, `ARRAY_TO_STRING`, `SPLIT`, the key of an `OBJECT_INSERT` and a cast to `VARCHAR` (recorded 2026-12-26).
- **`SPLIT_TO_TABLE` and `STRTOK_SPLIT_TO_TABLE`** give `SEQ`, the number of the input row, `INDEX`, that of the part from 1, and `VALUE`. A NULL string or delimiter gives no row. They are written for the engine as `FLATTEN` is (`variant/split_to_table.rs`), and what a `FLATTEN` can't have beside it, they can't either (recorded 2026-12-26).
- **`AS_NUMBER` and `AS_DECIMAL`** round an exact number half away from zero to their scale, and give NULL for a double and any other kind (recorded 2026-12-26).
- **Other types beside a `VARIANT`.** Arithmetic and functions of numbers read it as a `FLOAT`, `||`, `LIKE` and functions of strings as a `VARCHAR`. `COALESCE`, `NVL`, `IFF` and `CASE` give a `VARCHAR` when one result is a string, a date when one is a date, and a `VARIANT` when the others are numbers. The results are joined in pairs from the last to the first, as `IFNULL(a, IFNULL(b, c))`. In a pair, an `ARRAY` or `OBJECT` that comes first casts a `VARIANT` to its type and refuses anything else (`001038`), a `VARIANT` that comes first takes the other in, and a number or string first refuses an `ARRAY` or `OBJECT` (recorded 2026-12-26).
- **`GREATEST` and `LEAST`** join the types from the first to the last instead, and compare in the order of `ORDER BY`; of equal values the first is the result, and a NULL makes it NULL (recorded 2026-12-26).
- **`ROLLUP`, `CUBE` and `GROUPING SETS`** group values like `GROUP BY`: `1` and `1.0` are one group, JSON `null` and SQL NULL are two. `GROUPING` tells the NULL of a total from the other one (recorded 2026-12-26).
- **Drivers** get all three as JSON text, with the type's name in the column's `rowtype`.
- **`INSERT`** into a `VARIANT` column takes semi-structured values, numbers and booleans. A string, date or timestamp fails with `002023` (`expecting VARIANT but got VARCHAR(4)`), though `::VARIANT` converts it. A string constant (`'[1]'`, `'[1]'::VARCHAR`) in the `SET` of an `UPDATE`, in either clause of a `MERGE` and in a `DEFAULT` is read as JSON instead. In an `UPDATE` or a `MERGE` it can be JSON of any kind even for an `OBJECT` column; a `DEFAULT` of another kind fails when it is used (`100106`, `Not an object: '[1]'`, or `100107`). Any other string there fails with `002023` too, and so does the keyword `DEFAULT` in a `VALUES` list for a string, because it is replaced by the text. An `OBJECT` or `ARRAY` column takes its own type or a `VARIANT`, and a `VARIANT` goes into a column of any type it can be cast to. `INSERT … VALUES` can't call `PARSE_JSON` or `TO_VARIANT` (`002014`); such a value is written with `INSERT … SELECT`.
- **`FLATTEN`** reads the tables before it. Snowflake refuses a condition on it (`JOIN LATERAL FLATTEN(t.v) f ON …`, `000002`), a `LATERAL FLATTEN` before a `CROSS` or outer join (`001072`), and one in a subquery of an expression that reads the outer row (`002031`). `LEFT JOIN LATERAL FLATTEN(t.v)` without a condition works, and still drops the rows without elements.

- **Paths.** `v:a.b`, `v['a']` and `v[0]` read into a value, and `GET` and `GET_PATH` are the functions behind them. Keys are case-sensitive, indexes count from 0, and the result is a `VARIANT`, or NULL when the path leads nowhere.

- **Constructors.** `ARRAY_CONSTRUCT` and `OBJECT_CONSTRUCT` build values from SQL ones, `ARRAY_AGG` collects a group into an array, and `TYPEOF` and the `IS_…` functions tell which kind a `VARIANT` holds.

- **`FLATTEN`** is a table function that gives a row for each element of an array or attribute of an object, with the columns `SEQ`, `KEY`, `PATH`, `INDEX`, `VALUE` and `THIS`. After `LATERAL`, or in `TABLE(…)` beside another table, it reads that table's row.

References: [FLATTEN](https://docs.snowflake.com/en/sql-reference/functions/flatten), [ARRAY_CONSTRUCT](https://docs.snowflake.com/en/sql-reference/functions/array_construct), [OBJECT_CONSTRUCT](https://docs.snowflake.com/en/sql-reference/functions/object_construct), [ARRAY_AGG](https://docs.snowflake.com/en/sql-reference/functions/array_agg), [ARRAY_SIZE](https://docs.snowflake.com/en/sql-reference/functions/array_size), [OBJECT_KEYS](https://docs.snowflake.com/en/sql-reference/functions/object_keys), [IS_…](https://docs.snowflake.com/en/sql-reference/functions/is), [TRY_PARSE_JSON](https://docs.snowflake.com/en/sql-reference/functions/try_parse_json), [querying semi-structured data](https://docs.snowflake.com/en/user-guide/querying-semistructured), [GET](https://docs.snowflake.com/en/sql-reference/functions/get), [GET_PATH](https://docs.snowflake.com/en/sql-reference/functions/get_path), [semi-structured data types](https://docs.snowflake.com/en/sql-reference/data-types-semistructured), [PARSE_JSON](https://docs.snowflake.com/en/sql-reference/functions/parse_json), [TO_JSON](https://docs.snowflake.com/en/sql-reference/functions/to_json), [TO_VARIANT](https://docs.snowflake.com/en/sql-reference/functions/to_variant), [TO_OBJECT](https://docs.snowflake.com/en/sql-reference/functions/to_object), [TO_ARRAY](https://docs.snowflake.com/en/sql-reference/functions/to_array), [TYPEOF](https://docs.snowflake.com/en/sql-reference/functions/typeof), [data type conversion](https://docs.snowflake.com/en/sql-reference/data-type-conversion), [considerations for semi-structured data](https://docs.snowflake.com/en/user-guide/semistructured-considerations).

## How snowmock does it

The representation and the reasons for it are in [ADR 0012](../adr/0012-semi-structured-values-as-json-text.md). In short:

1. **The value.** `snowmock-exec` (`variant/json.rs`) has the value model `Json` and its three texts.
   - The *stored* text is canonical: no white space, sorted and unique keys, exact numbers in plain digits without trailing fractional zeros (`1.50` is `1.5`, `1.0` is `1`), doubles in exponent form with every digit they need (`1.912e2`), and the words `NaN` and `Infinity`. It reads back to the same value.
   - A date, a time, a timestamp or binary is a word that JSON doesn't have, `@d19782` for a `DATE` in days since 1970 (`variant/typed.rs`). Only the reader of stored text knows these words; `PARSE_JSON` refuses them. A `TIMESTAMP_LTZ` has the offset of the session that wrote it beside it, for messages. What prints the value puts the offset of the reading session in its place (`Json::show_in`): the rows of a result, `snowmock_variant_scalar(x, type, zone)`, and `snowmock_variant_ltz(x, zone)`, which the pass over the plan wraps around the arguments of `TO_JSON`, `SPLIT`, `ARRAY_TO_STRING` and the other functions that can make text of a value; it hands a column without a `TIMESTAMP_LTZ` on as it is.
   - The *compact* text is what `TO_JSON` gives, and a cast of an array or object to `VARCHAR`: the same, with a double as Snowflake prints one, with 15 fractional digits (`1.912000000000000e+02`). A double alone is cast to `VARCHAR` as a `FLOAT` is in a driver's session: 9 digits after the point, 10 to 15 in all (`191.2`, `1e+22`).
   - The *pretty* text is the compact one with one element or attribute on each line and two spaces of indentation.
2. **In the engine** a value is a struct with one string field that holds the canonical text. The field's name (`variant`, `object`, `array`) is the type, so the engine tells the three apart and never takes one for a string (`variant/mod.rs`). SQL NULL is a NULL struct.
3. **In a micro-partition** the column is that struct. `snowmock-storage` keeps its NULL count and no min/max ([micro-partitions](micro-partitions.md)).
4. **Functions** (`variant/functions.rs`): `parse_json`, `to_json`, `to_variant`, `to_object`, `to_array`. `snowmock-sql` (`query.rs`) rewrites `x::VARIANT`, `x::OBJECT` and `x::ARRAY`, and `CAST(x AS …)`, to the last three.
5. **`INSERT` and `UPDATE`** (`store`, `variant/cells.rs`). A value is converted, or refused by its type, as above. `INSERT … VALUES` normally hands every value over as text ([casts](casts.md)); a value for a semi-structured column keeps its type instead, wrapped as `snowmock_cell(x, column, type, table)`. The pass over the plan gives each column of the list one type as Snowflake does (a string beside numbers has to be a number, a number beside booleans becomes one) and takes the calls away.
6. **Casts from a value** (`variant/rewrite.rs`). A pass over the plan puts `snowmock_variant_scalar(v, target)` under each cast of a semi-structured value. It reads the value as text, and the cast the statement wrote converts that text like any string:

   | Value inside | `VARCHAR` | number, `FLOAT` | `BOOLEAN` | `DATE`, `TIME` | timestamps |
   | --- | --- | --- | --- | --- | --- |
   | string | its content | converted, else `100071` | converted, else `100071` | converted, else `100071` | converted, else `100071` |
   | number | its digits; a double as a `FLOAT` | the number | `100071` | `100071` | seconds since 1970, in the session's zone |
   | boolean | `true`, `false` | 1, 0 | the boolean | `100071` | `100071` |
   | date, time | its text | `100071` | `100071` | only its own type, else `100071` | `100071` |
   | timestamp | its text | `100071` | `100071` | `100071` | each kind to each |
   | binary | its hexadecimal digits | `100071` | `100071` | `100071` | `100071` |
   | JSON `null` | NULL | NULL | NULL | NULL | NULL |
   | array, object | the compact text | `100071` | `100071` | `100071` | `100071` |

   A string is read as a date, a time or a timestamp by the rules for any string ([casts](casts.md)): `"12/25/2026"` is a `DATE`, and `"1700000000"` counts seconds in UTC, while the number `1700000000` is shown in the session's zone.

   To `BINARY`, a string of hexadecimal digits and a binary value are cast; anything else is `100071`.

   An `OBJECT` or `ARRAY` casts only to `VARCHAR` (`001007`), and `TRY_CAST` takes none of the three (`001065`).
7. **Path access** (`variant/path.rs`). `snowmock-sql` rewrites `v:a.b`, `v['a']` and `v[0]` to one call of `get` for each step, `get(get(v, 'a'), 'b')`, before it puts names in canonical form, so a key keeps the case it is written in. `get(v, key)` gives the attribute of an object for a string and the element of an array for a whole number, counted from 0 and rounded, as a `VARIANT`. A key that isn't there, an index outside the array, a value of the other kind and a place that holds a SQL NULL give NULL. `get_path(v, 'a.b[0]')` does the same for a constant path of names, `[index]` and `['name']` steps, separated by `.` or `:`.
8. **Comparison, order and implicit casts.**
   - `snowmock_variant_key(x)` (`variant/compare.rs`) gives a value a string of bytes. Equal values have equal bytes, and the bytes order as Snowflake orders the values. Comparisons, `IN`, `BETWEEN`, join keys, `ORDER BY`, `PARTITION BY`, `GROUP BY`, `DISTINCT` and `COUNT(DISTINCT …)` use the key, so the engine hashes and sorts plain bytes. A `GROUP BY` or `DISTINCT` takes the first value of each group along to show it. `MIN`, `MAX`, `LEAST` and `GREATEST` (`variant/extreme.rs`) keep the value with the best key. In a `ROLLUP`, the key of a column that a row sums over is NULL, and so is the value shown.
   - `variant/implicit.rs` puts the casts where a `VARIANT` meets another type. It is an `ExprPlanner`, because the engine checks the types of a SELECT list before any pass over the plan runs. The engine tells it nothing about the arguments of an aggregate and doesn't ask it about `NOT`, `TRIM` and `IS DISTINCT FROM`. So a statement whose error names the struct of a semi-structured value is planned a second time with those arguments marked (`marked.rs` in `snowmock-sql` writes its text), and the pass over the plan replaces the marks.
9. **Building values and asking what they hold** (`variant/construct.rs`).
   - `[a, b]` and `{'k': a}` are written as calls of the next two by `snowmock-sql`; `OBJECT_CONSTRUCT(*)` gets its arguments from the planner.
   - `array_construct(x, …)` makes an `ARRAY` of its arguments, each converted as `TO_VARIANT` converts it. A SQL NULL takes a place, which prints as `undefined`, reads as NULL, and is not JSON `null`.
   - `object_construct('k', x, …)` makes an `OBJECT`. A pair whose key or value is SQL NULL is left out; JSON `null` stays.
   - `array_size` counts an array's elements, and is NULL for a `VARIANT` that holds something else. `object_keys` gives an object's keys as an `ARRAY`.
   - `typeof` names the kind: `INTEGER`, `DECIMAL`, `DOUBLE`, `VARCHAR`, `BOOLEAN`, `NULL_VALUE`, `ARRAY`, `OBJECT`, `DATE`, `TIME`, `TIMESTAMP_NTZ`, `TIMESTAMP_LTZ`, `TIMESTAMP_TZ`, `BINARY`, and NULL for NULL. `is_array`, `is_object`, `is_boolean`, `is_varchar` (`is_char`), `is_integer`, `is_decimal`, `is_double` (`is_real`) `is_null_value`, `is_date` (`is_date_value`), `is_time`, `is_timestamp_ntz` (`_ltz`, `_tz`) and `is_binary` ask for one kind. An integer is also a decimal, and every number is also a double.
   - `try_parse_json` is `parse_json` with NULL for text that isn't JSON.
   - `array_agg(x)` is an aggregate that replaces the engine's, which makes a list. It leaves out SQL NULLs and gives an empty array for no rows. `snowmock-sql` moves `WITHIN GROUP (ORDER BY …)` into the call, and the accumulator keeps each value with its order key and sorts when the group ends, because the engine can sort a group's input for one order only, and not at all when it collects a group in parts.
   - `object_agg(k, v)` (`variant/object_agg.rs`) makes an object of a group's pairs.
   - The functions that take arrays and objects apart (`ARRAY_CONTAINS`, `ARRAY_SLICE`, `OBJECT_INSERT`, `SPLIT`, `AS_…`, …) are in `variant/arrays.rs`: a table of names and parameter types, and one arm for each function that works on the values of a row.
10. **Everything else is refused.** The pass over the plan fails, with `SNOWMOCK-0001`, any expression over a semi-structured value that is not known to give Snowflake's answer. A new function over one has to be added to `ours()` in `variant/rewrite.rs`. A statement without a semi-structured column or function is not looked at.
11. **`FLATTEN`** (`variant/flatten.rs`, `variant/lateral.rs`). The engine has no table function that reads the row beside it, so `FLATTEN` is made of two things it has.
   - `snowmock-sql` turns `FLATTEN(INPUT => v, …)` in a `FROM` clause, also inside `TABLE(…)` and after `LATERAL`, (`flatten.rs`) into a lateral subquery that unnests six lists side by side, one for each output column: `LATERAL (SELECT unnest(snowmock_flatten(v, path, outer, recursive, mode, 'SEQ')) AS "SEQ", … "KEY", "PATH", "INDEX", "VALUE", "THIS")`. The other passes over the statement see a subquery with six named columns.
   - `snowmock_flatten` gives, for each input value, the list of one column's cells. An array gives a row for each element (`INDEX`, and `[i]` in `PATH`) but the places that hold a SQL NULL, an object a row for each attribute (`KEY`, and the key in `PATH`), anything else none. `PATH => 'a.b'` starts at that place. `OUTER => TRUE` gives one row where there would be none; for an empty array or object it has `PATH` (an empty string) and `THIS`, otherwise only `SEQ`. `RECURSIVE => TRUE` follows each element that is an array or object, depth first. `MODE` limits the rows to those of objects or of arrays. `SEQ` numbers the input values from 1; all the `FLATTEN`s of a statement count together.
   - The engine plans a lateral subquery as a join whose right side reads the left one's row, and can't run it. The right side is always the same chain here (projections and an unnest over one row), so a pass over the plan puts the join's left side in the place of that one row and lets its columns pass through. Each left row is then unnested into its own rows. In `t, LATERAL FLATTEN(…) f JOIN u ON …` the `FLATTEN` is joined with `u` first, and in `t, u JOIN LATERAL FLATTEN(t.v) f` it is not beside `t`. Before that, another pass takes the join with `t` first, `(t, f) JOIN u` and `(t, u), f`, however many joins follow; the rows are the same, because `t` is joined without a condition.
12. **Results.** The engine's result conversion turns the struct into the pretty text and the type into `VARIANT`, `OBJECT` or `ARRAY`; `snowmock-server` writes `variant`, `object` or `array` into `rowtype`.

## Differences

- **`GREATEST` and `LEAST` of a string and a number.** The string has to read as the number's own type: `GREATEST('1.5', 9)` fails with `100038`, and is `9.0` on Snowflake (recorded 2026-12-26).
- **An exact number of more than about 17 digits beside a double.** Snowflake compares the two as doubles (`100000000000000000001 = 1e20::FLOAT` is true); here every digit counts.
- **Not supported** (`SNOWMOCK-0001`): `WHERE v` for a `VARIANT` `v` (Snowflake: `002034`, write `v = TRUE`); an `OBJECT` compared with an `ARRAY`, or either with a scalar (Snowflake: `001038`); `ARRAY_AGG(…) WITHIN GROUP (…) OVER (…)`; `GET_PATH` with a path that isn't constant; `AS_NUMBER` with a precision of 0; `{*}`; `VARIANT`, `OBJECT` and `ARRAY` bind variables; a recursive `UNION` over a value; a struct made by another function (`NAMED_STRUCT`).
- **`FLATTEN`.** Refused here only: `WITHIN GROUP`, `IGNORE NULLS` and parameters on it (a syntax error on Snowflake); an input that changes each time it is read (`RANDOM()`); a subquery in its arguments that has a `FLATTEN` of its own; joins between parentheses; `t, TABLE(FLATTEN(t.v)) f LEFT JOIN u …` (an internal error on Snowflake); and a `KEY`, `PATH`, `VALUE` or `THIS` column of more than 1 GiB for one batch of input rows, because `THIS` repeats the whole value in every row. The engine evaluates the input once for each of the six columns. On Snowflake a `FLATTEN` in a subquery can read the outer row if that row is a constant that it folds; here that is `002031` too.
- **Messages.** The place in a statement is given as `line 0 at position 0`, or left out (`002031`), except for the arguments of `FLATTEN`. The expression in the brackets of `001007`, `001015` and `002014` is close to Snowflake's text but not always equal, and the type of a number is sometimes `NUMBER(38,0)` where Snowflake has `NUMBER(1,0)`.
- **The words of one JSON error.** `PARSE_JSON('01:02:03')` says `misplaced colon, pos 3` on Snowflake, while `12:30` and `1:2` say `garbage after valid input document`, which snowmock says for all three.
- **Calculating with a column that starts as a number.** In `SELECT SUM(r) FROM (SELECT 10 r UNION ALL SELECT v FROM t)` the column is a `VARIANT`, but the engine has planned what is above the `UNION` for a number. Selecting, ordering, grouping, joining, `WHERE r = 10`, `COUNT`, `MIN` and `MAX` of the plain column work. A calculation, a conditional that returns it, a cast to a number, a text function or a comparison in the select list fails with `SNOWMOCK-0001`, a path with `001044` and `FLATTEN` with `001007`. A conditional of it and an `ARRAY` or `OBJECT` fails with `001038`. `SELECT 10::VARIANT r UNION ALL …` works. A cast to a number of a true `VARIANT` column is refused too when it has the same table alias and name as such a column elsewhere in the statement.
- **A split over a recursive CTE.** Snowflake refuses a `SPLIT_TO_TABLE` that reads the CTE it is in (recorded 2026-12-26). snowmock runs it, and `SEQ` counts on across the iterations.
- **A path and a cast of it as two keys.** `GROUP BY v:a, v:a::INT` fails, because the engine gives both one name.
- **`AVG` over a `UNION` with a `VARIANT`.** `AVG` of a number computed from it, such as `AVG(r::INT)` or `AVG(IFF(r > 5, 2, 1))`, fails with `SNOWMOCK-0001`; `SUM` works.
- **Half of a surrogate pair** (`"\ud83d"`) is one replacement character here, U+FFFD. Snowflake keeps its three bytes as a character of `LENGTH` 1, which a client shows as three U+FFFD; `COPY INTO` fails there (`UTF-16 single high surrogate: 0xd83d`), and stores the replacement character here.
- **JSON nested deeper than 1,000 levels** fails with `100069`, and `TO_ARRAY` of a value that is 1,000 levels deep with `SNOWMOCK-0001`. Snowflake reads 1,001 levels.
- **A `DEFAULT` of another type.** Snowflake refuses `v VARIANT DEFAULT 1` in `CREATE TABLE` (`002262`); here it is a value. `ALTER TABLE … ADD COLUMN v VARIANT DEFAULT …` on a table with rows works, but reading the column in those rows fails with `SNOWMOCK-0001`.
- **String constants written as an expression.** Snowflake computes `'[1' || ']'` before it looks at the column, and reads the result as JSON in an `UPDATE`; here it is `002023`. A table with a string `DEFAULT` that its column can't have fails here only where the `DEFAULT` is used; on Snowflake every later statement on the table fails.
- **The length of a `VARCHAR` result** (`TO_JSON`, `TYPEOF`, …) is 16777216; Snowflake reports 134217728.
- **No statistics.** A semi-structured column has no min/max, so nothing is pruned on it.

## Not verified against Snowflake

What the sections above say was recorded on 2026-12-25 over the SQL API (the text of doubles through a task, because API sessions print them differently). Each line here is a statement still to run and what snowmock answers today.

- [ ] `SELECT ARRAY_REPEAT(REPEAT('x', 1000000), 1000)`, more than the 128 MiB a value can have. snowmock: `SNOWMOCK-0001`.
- [ ] A JSON file with U+00A0 between values or an octal escape such as `"\400"`. The parser follows what `PARSE_JSON` gives for each; `COPY INTO` with them isn't recorded.
- [ ] `UPDATE t SET v = ?` with a string bound, the same with `$x`, `(?)` and `?::VARCHAR`. snowmock: reads the first two as JSON, like a constant, and fails with `002023` for the others.
- [ ] `SELECT ARRAY_TO_STRING(ARRAY_CONSTRUCT(PARSE_JSON('null')), ',')`. snowmock: an empty string.
- [ ] `SELECT OBJECT_CONSTRUCT(*) FROM a JOIN b ON …` where both have a column of one name. snowmock: `100103`.
- [ ] The messages of paths other than those in the test of `variant/path.rs`, such as `a['b]`, `a]` and `[1]x`.
- [ ] `PARSE_JSON` of text with a vertical tab between tokens, `+abc`, `"\u` at the end of the text, and a raw line break after a word. snowmock follows the recorded pattern.
- [ ] `SELECT v = CURRENT_DATE` where `v` holds a string that is no date. snowmock: `100071`.
- [ ] A `VALUES` list with a string and a boolean for one `VARIANT` column. snowmock: `002023`.
- [ ] The order of the values that `ARRAY_AGG` without an order, `ARRAY_UNIQUE_AGG` and `OBJECT_KEYS` give for more than one partition.

## Try it

```sql
CREATE TABLE events (id INT, payload VARIANT, tags ARRAY);
INSERT INTO events SELECT 1, PARSE_JSON('{"user": "ada", "n": 1.50}'), PARSE_JSON('["a", "b"]');
INSERT INTO events (id, payload) SELECT 2, 'just text'::VARIANT;
INSERT INTO events (id, payload) VALUES (3, 7);

SELECT id, payload, TO_JSON(payload), tags FROM events ORDER BY id;
-- 1  {                    {"n":1.5,"user":"ada"}   [
--      "n": 1.5,                                     "a",
--      "user": "ada"                                 "b"
--    }                                             ]
-- 2  "just text"          "just text"              NULL
-- 3  7                    7                        NULL

SELECT payload::VARCHAR, payload::INT FROM events WHERE id = 3;   -- 7, 7
SELECT payload:user, payload['n'] FROM events WHERE payload:n > 1; -- "ada", 1.5
SELECT id FROM events ORDER BY payload DESC;                      -- 1, 2, 3: an object is after a string, a string after a number
SELECT e.id, t.index, t.value FROM events e, LATERAL FLATTEN(INPUT => e.tags) t;  -- (1, 0, "a"), (1, 1, "b")
```
