# VARIANT, OBJECT and ARRAY values (fidelity L2)

## How Snowflake does it

- **Three types.** A `VARIANT` holds one value of any kind: a number, a string, a boolean, JSON `null`, an array, an object, and also a date, time, timestamp or binary value with its type. `OBJECT` and `ARRAY` are a key-value map and a list whose values are `VARIANT`s. Snowflake stores them in a binary form and keeps the paths that many rows share as hidden columns of their own.
- **JSON `null` is not SQL NULL.** `PARSE_JSON('null')` is a value, and `IS NULL` is false for it. A cast of it to a scalar type gives NULL.
- **`PARSE_JSON`** reads JSON text. NULL, an empty string and a string of only white space give NULL. A key that an object has twice is an error unless the second argument is `'d'`, which keeps the last value. A number written as a plain decimal stays exact; one with an exponent, or outside the range of `NUMBER`, is a double.
- **`TO_JSON`** writes a value as JSON text with no extra white space. The order of the keys is not the order they were written in.
- **`TO_VARIANT` and `::VARIANT`** wrap a value of another type. A string becomes a `VARIANT` string: it is not parsed. A cast calls the function of the same name (`TO_VARIANT`, `TO_OBJECT`, `TO_ARRAY`), so the function's rules are the cast's.
  - `TO_OBJECT` returns the object inside a `VARIANT`, NULL for JSON `null`, and fails for any other kind.
  - `TO_ARRAY` returns the array inside a `VARIANT`, NULL for JSON `null`, and wraps any other value as an array of one element.
- **A cast from a `VARIANT`** depends on the value inside it. A string inside a `VARIANT` prints with its quotes, and the cast to `VARCHAR` removes them.
- **Drivers** get all three as JSON text, with the type's name in the column's `rowtype`.
- **`INSERT … VALUES`** can't call `PARSE_JSON` or `TO_VARIANT`; such a value is written with `INSERT … SELECT`.

- **Paths.** `v:a.b`, `v['a']` and `v[0]` read into a value, and `GET` and `GET_PATH` are the functions behind them. Keys are case-sensitive, indexes count from 0, and the result is a `VARIANT`, or NULL when the path leads nowhere.

- **Constructors.** `ARRAY_CONSTRUCT` and `OBJECT_CONSTRUCT` build values from SQL ones, `ARRAY_AGG` collects a group into an array, and `TYPEOF` and the `IS_…` functions tell which kind a `VARIANT` holds.

- **`FLATTEN`** is a table function that gives a row for each element of an array or attribute of an object, with the columns `SEQ`, `KEY`, `PATH`, `INDEX`, `VALUE` and `THIS`. After `LATERAL`, or in `TABLE(…)` beside another table, it reads that table's row.

References: [FLATTEN](https://docs.snowflake.com/en/sql-reference/functions/flatten), [ARRAY_CONSTRUCT](https://docs.snowflake.com/en/sql-reference/functions/array_construct), [OBJECT_CONSTRUCT](https://docs.snowflake.com/en/sql-reference/functions/object_construct), [ARRAY_AGG](https://docs.snowflake.com/en/sql-reference/functions/array_agg), [ARRAY_SIZE](https://docs.snowflake.com/en/sql-reference/functions/array_size), [OBJECT_KEYS](https://docs.snowflake.com/en/sql-reference/functions/object_keys), [IS_…](https://docs.snowflake.com/en/sql-reference/functions/is), [TRY_PARSE_JSON](https://docs.snowflake.com/en/sql-reference/functions/try_parse_json), [querying semi-structured data](https://docs.snowflake.com/en/user-guide/querying-semistructured), [GET](https://docs.snowflake.com/en/sql-reference/functions/get), [GET_PATH](https://docs.snowflake.com/en/sql-reference/functions/get_path), [semi-structured data types](https://docs.snowflake.com/en/sql-reference/data-types-semistructured), [PARSE_JSON](https://docs.snowflake.com/en/sql-reference/functions/parse_json), [TO_JSON](https://docs.snowflake.com/en/sql-reference/functions/to_json), [TO_VARIANT](https://docs.snowflake.com/en/sql-reference/functions/to_variant), [TO_OBJECT](https://docs.snowflake.com/en/sql-reference/functions/to_object), [TO_ARRAY](https://docs.snowflake.com/en/sql-reference/functions/to_array), [TYPEOF](https://docs.snowflake.com/en/sql-reference/functions/typeof), [data type conversion](https://docs.snowflake.com/en/sql-reference/data-type-conversion), [considerations for semi-structured data](https://docs.snowflake.com/en/user-guide/semistructured-considerations).

## How snowmock does it

The representation and the reasons for it are in [ADR 0012](../adr/0012-semi-structured-values-as-json-text.md). In short:

1. **The value.** `snowmock-exec` (`variant/json.rs`) has the value model `Json` and its three texts.
   - The *stored* text is canonical: no white space, sorted and unique keys, exact numbers in plain digits without trailing fractional zeros (`1.50` is `1.5`, `1.0` is `1`), and doubles in exponent form with every digit they need (`1.912e2`). It reads back to the same value.
   - The *compact* text is what `TO_JSON` and a cast to `VARCHAR` give: the same, with a double as Snowflake prints one, with 15 fractional digits (`1.912000000000000e+02`).
   - The *pretty* text is the compact one with one element or attribute on each line and two spaces of indentation.
2. **In the engine** a value is a struct with one string field that holds the canonical text. The field's name (`variant`, `object`, `array`) is the type, so the engine tells the three apart and never takes one for a string (`variant/mod.rs`). SQL NULL is a NULL struct.
3. **In a micro-partition** the column is that struct. `snowmock-storage` keeps its NULL count and no min/max ([micro-partitions](micro-partitions.md)).
4. **Functions** (`variant/functions.rs`): `parse_json`, `to_json`, `to_variant`, `to_object`, `to_array`. `snowmock-sql` (`query.rs`) rewrites `x::VARIANT`, `x::OBJECT` and `x::ARRAY`, and `CAST(x AS …)`, to the last three.
5. **`INSERT` and `UPDATE`** (`store`). A value written to a `VARIANT` column is converted as `TO_VARIANT` converts it. An `OBJECT` or `ARRAY` column takes a value of its own type, or a `VARIANT` that holds an object or an array (or JSON `null`, which becomes NULL); anything else is refused, where the cast would wrap it in an array or fail. `INSERT … VALUES` normally hands every value over as text ([casts](casts.md)); a value for a semi-structured column keeps its type instead, wrapped as `snowmock_cell(…)`, because the number `1` and the string `'1'` are different `VARIANT`s.
6. **Casts from a value** (`variant/rewrite.rs`). A pass over the plan puts `snowmock_variant_scalar(v, target)` under each cast of a semi-structured value. It reads the value as text, and the cast the statement wrote converts that text like any string:

   | Value inside | `VARCHAR` | number, `FLOAT` | `BOOLEAN` | `DATE`, `TIME`, timestamps |
   | --- | --- | --- | --- | --- |
   | string | its content | converted as a string | converted as a string | converted as a string |
   | exact number | its digits | the number | false for 0, else true | refused |
   | double | the text of a `FLOAT`: `0.3`, `1e+15` (recorded 2026-12-25 in a task, #394) | the number | false for 0, else true | refused |
   | boolean | `true`, `false` | refused | the boolean | `100071` |
   | JSON `null` | NULL | NULL | NULL | NULL |
   | array, object | the compact text | `100071` | `100071` | `100071` |

   An `OBJECT` or `ARRAY` casts only to `VARCHAR`.
7. **Path access** (`variant/path.rs`). `snowmock-sql` rewrites `v:a.b`, `v['a']` and `v[0]` to one call of `get` for each step, `get(get(v, 'a'), 'b')`, before it puts names in canonical form, so a key keeps the case it is written in. `get(v, key)` gives the attribute of an object for a string and the element of an array for a whole number, counted from 0, as a `VARIANT`. A key that isn't there, an index outside the array, a value of the other kind and a place that holds a SQL NULL give NULL. `get_path(v, 'a.b[0]')` does the same for a constant path of names, `[index]` and `['name']` steps, separated by `.` or `:`.
8. **Comparison with a scalar** (`variant/rewrite.rs`, `Planner`). `v:n > 1` is planned as `snowmock_variant_compare(v:n, 1) > 0`. The function compares the value inside with the scalar by the scalar's type, as a cast to that type would read it, but without a type's rounding or length:

   | Scalar | Value inside the `VARIANT` |
   | --- | --- |
   | number | a number by its value, exactly where both are exact; a string is read as a number (`100038` if it isn't one); a boolean is refused; an array or object fails with `100071` |
   | string | a string by its content; anything else by its compact text |
   | boolean | a boolean; a string or number is refused; an array or object fails with `100071` |

   JSON `null`, a missing key and NULL compare as NULL. Strings compare by code point.
9. **Building values and asking what they hold** (`variant/construct.rs`).
   - `array_construct(x, …)` makes an `ARRAY` of its arguments, each converted as `TO_VARIANT` converts it. A SQL NULL takes a place, which prints as `undefined`, reads as NULL, and is not JSON `null`.
   - `object_construct('k', x, …)` makes an `OBJECT`. A pair whose key or value is SQL NULL is left out; JSON `null` stays.
   - `array_size` counts an array's elements, and is NULL for a `VARIANT` that holds something else. `object_keys` gives an object's keys as an `ARRAY`.
   - `typeof` names the kind: `INTEGER`, `DECIMAL`, `DOUBLE`, `VARCHAR`, `BOOLEAN`, `NULL_VALUE`, `ARRAY`, `OBJECT`, and NULL for NULL. `is_array`, `is_object`, `is_boolean`, `is_varchar` (`is_char`), `is_integer`, `is_decimal`, `is_double` (`is_real`) and `is_null_value` ask for one kind. An integer is also a decimal, and every number is also a double.
   - `try_parse_json` is `parse_json` with NULL for text that isn't JSON.
   - `array_agg(x)` is an aggregate that replaces the engine's, which makes a list. It leaves out SQL NULLs and gives an empty array for no rows. `snowmock-sql` moves `WITHIN GROUP (ORDER BY …)` into the call, and the accumulator keeps each value with its order key and sorts when the group ends, because the engine can sort a group's input for one order only, and not at all when it collects a group in parts.
10. **Everything else is refused.** The pass over the plan fails, with `SNOWMOCK-0001`, any expression over a semi-structured value except those functions, `IS [NOT] NULL`, `COUNT`, a `CASE` (so `IFF`) whose results are all of one of the three types, and the SELECT list itself; and `ORDER BY`, `GROUP BY`, `DISTINCT`, a join key and a set operation over one. A statement without a semi-structured column or function is not looked at.
11. **`FLATTEN`** (`variant/flatten.rs`, `variant/lateral.rs`). The engine has no table function that reads the row beside it, so `FLATTEN` is made of two things it has.
   - `snowmock-sql` turns `FLATTEN(INPUT => v, …)` in a `FROM` clause, also inside `TABLE(…)` and after `LATERAL`, into a lateral subquery that unnests six lists side by side, one for each output column: `LATERAL (SELECT unnest(snowmock_flatten(v, path, outer, recursive, mode, 'SEQ')) AS "SEQ", … "KEY", "PATH", "INDEX", "VALUE", "THIS")`. The other passes over the statement see a subquery with six named columns.
   - `snowmock_flatten` gives, for each input value, the list of one column's cells. An array gives a row for each element (`INDEX`, and `[i]` in `PATH`), an object a row for each attribute (`KEY`, and the key in `PATH`), anything else none. `PATH => 'a.b'` starts at that place. `OUTER => TRUE` gives one row of NULLs where there would be none. `RECURSIVE => TRUE` follows each element that is an array or object, depth first. `MODE` limits the rows to those of objects or of arrays. `SEQ` numbers the input values from 1; all the `FLATTEN`s of a statement count together.
   - The engine plans a lateral subquery as a join whose right side reads the left one's row, and can't run it. The right side is always the same chain here (projections and an unnest over one row), so a pass over the plan puts the join's left side in the place of that one row and lets its columns pass through. Each left row is then unnested into its own rows. In `t, LATERAL FLATTEN(…) f JOIN u ON …` the `FLATTEN` is joined with `u` first, and in `t, u JOIN LATERAL FLATTEN(t.v) f` it is not beside `t`. Before that, another pass takes the join with `t` first, `(t, f) JOIN u` and `(t, u), f`, however many joins follow; the rows are the same, because `t` is joined without a condition.
12. **Results.** The engine's result conversion turns the struct into the pretty text and the type into `VARIANT`, `OBJECT` or `ARRAY`; `snowmock-server` writes `variant`, `object` or `array` into `rowtype`.

## Differences

- **Only JSON kinds.** A `VARIANT` can't hold a date, a time, a timestamp or a binary value: `TO_VARIANT` of one, and an `INSERT` of one into a `VARIANT` column, fail with `SNOWMOCK-0001`. So does a `FLOAT` that is NaN or infinite.
- **Two values don't compare yet.** `v:a = w:a`, ordering, grouping and joining on a value, `DISTINCT`, and set operations other than `UNION ALL` of one type fail; so do `BETWEEN`, `IN`, `LIKE` and `IS DISTINCT FROM` over a value, a comparison with a date, time or timestamp, and every function not named above (`COALESCE`, `ARRAY_CONTAINS`, `OBJECT_INSERT`, …). All with `SNOWMOCK-0001` (#22).
- **Paths.** `GET` takes a string for an `OBJECT` and a whole number for an `ARRAY`; the other way round, and a key of another type, is refused. `GET_PATH` takes a constant path; an empty one, a backslash in a quoted name and `:['a']` are refused. `GET_IGNORE_CASE` and a slice (`v[0:1]`) are not supported.
- **Constructors.** `OBJECT_CONSTRUCT` with an odd number of arguments, a key that isn't a string or a key twice, `OBJECT_CONSTRUCT(*)`, `OBJECT_KEYS` of a `VARIANT` that holds no object, `TYPEOF` and `IS_…` of a value that isn't semi-structured, `ARRAY_AGG(DISTINCT …)`, `ARRAY_AGG` as a window function (`OVER`) and `ARRAY_AGG` ordered by a semi-structured value are refused (`SNOWMOCK-0001`), whatever Snowflake's own error is. `IS_DATE`, `IS_TIME`, `IS_TIMESTAMP_…` and `IS_BINARY` don't exist here, as a `VARIANT` can't hold such a value. The `[1, 2]` and `{'a': 1}` constants are not supported. `ARRAY_AGG` without an order gives the values as the engine read them. `ARRAY_SIZE` is a `NUMBER(38,0)`. `TRY_PARSE_JSON` takes one argument, not the `'d'` or `'s'` of `PARSE_JSON`.
- **`FLATTEN`.** It reads the rows of the tables before it after a comma, in a `CROSS JOIN` and in an `INNER JOIN` (with or without `ON`). Inner joins can follow, with tables or with another `FLATTEN` that reads this one. Refused where a `FLATTEN` reads another table's row:
  - `t LEFT JOIN LATERAL FLATTEN(t.v)` (write `OUTER => TRUE`). Snowflake takes it without an `ON`, and then a row without elements still disappears.
  - `t, LATERAL FLATTEN(t.v) f LEFT JOIN u …`. Snowflake refuses it too (`001072`, "Lateral View cannot be on the left side of join"); `t CROSS JOIN LATERAL FLATTEN(t.v) f LEFT JOIN u …` works on both.
  - in a subquery of an expression (`(SELECT COUNT(*) FROM TABLE(FLATTEN(t.v)))`), and in joins between parentheses.

  An `ON` after a `FLATTEN` that reads another table works here; Snowflake refuses it (`000002`, `0A000`). These rules were recorded on 2026-12-25.

  Its options must be constants. Refused as well, because each of the six columns gets a copy of the arguments: a `?` bind variable or a subquery in them (a numbered bind, `:1`, and a session variable work), and an input that changes each time it is read (`RANDOM()`). New names for the columns (`f(a, b, …)`) are refused, and so is a `KEY`, `PATH`, `VALUE` or `THIS` column of more than 1 GiB for one batch of input rows (`THIS` repeats the whole value in every row). `SEQ` counts the input values of the statement from 1 and is unique for each, which is all Snowflake promises; the numbers themselves differ. The rows of one value come in the order of its elements, and an object's in the order of its keys. A key that isn't a plain name is written `['a b']` in `PATH`. The engine evaluates the input once for each of the six columns.
- **Refused because nothing settles the result:** a boolean inside a `VARIANT` compared with a number, and a string or number compared with a boolean; `PARSE_JSON` of a value that isn't a string; a second argument of `PARSE_JSON` that isn't the constant `'d'` or `'s'`; `TRY_CAST` to or from a semi-structured type; a cast of a `VARIANT` to `BINARY` or `TIMESTAMP_TZ`; a cast of a number inside a `VARIANT` to a date, time or timestamp, and of a boolean to a number; a cast of an `OBJECT` or `ARRAY` to anything but `VARCHAR`; a value that isn't a `VARIANT` or `OBJECT` as an `OBJECT` (`'x'::OBJECT`); a semi-structured value written to a column of another type without a cast; a value that is neither an object nor a `VARIANT` holding one written to an `OBJECT` column, and the same for `ARRAY`; a struct made by another function (`NAMED_STRUCT`); a recursive CTE with a semi-structured column; `VARIANT`, `OBJECT` and `ARRAY` bind variables.
- **`VALUES` lists.** Any `VALUES` list that calls `PARSE_JSON`, `TO_JSON`, `TO_VARIANT`, `TO_OBJECT` or `TO_ARRAY`, or casts to one of the three types, fails with `002014`. The message names the function and not the whole expression.
- **The error for text that isn't JSON** has Snowflake's code and SQLSTATE (`100069`, `22P02`) and starts with `Error parsing JSON:`, but the reason and the position after it are snowmock's own.
- **JSON nested deeper than 1,000 levels** fails with `100069`, and `TO_ARRAY` of a value that is 1,000 levels deep with `SNOWMOCK-0001`.
- **A double prints with 16 digits,** as on Snowflake, but keeps all of its digits: `PARSE_JSON('0.30000000000000004e0')::FLOAT` is that number. Whether Snowflake keeps them is not known.
- **Nullability.** Every result of these functions is reported nullable.
- **`ALTER TABLE … ADD COLUMN v VARIANT DEFAULT …`** on a table with rows: reading the column in those rows fails with `SNOWMOCK-0001`. Without a `DEFAULT` they hold NULL.
- **No statistics.** A semi-structured column has no min/max, so nothing is pruned on it.

## Not verified against Snowflake

No account was at hand. Each line is a statement to run and what snowmock answers today. The statements are also in `scripts/record/cases/round2/10_semi_structured.sql`.

How values print (what a driver receives):

- [ ] `SELECT PARSE_JSON('{"b": [1, "x", null], "a": {}}')`. snowmock: seven lines, two spaces of indentation, `"key": value`, keys sorted by code point, `{}` and `[]` for empty ones. Check the line breaks, the indentation, the key order (`"B"` before `"a"`? `"é"`?) and the empty forms.
- [ ] `SELECT PARSE_JSON('1.50'), PARSE_JSON('1.0'), PARSE_JSON('-0'), PARSE_JSON('1e3'), PARSE_JSON('1.912e2'), PARSE_JSON('1E-3')`. snowmock: `1.5`, `1`, `0`, `1.000000000000000e+03`, `1.912000000000000e+02`, `1.000000000000000e-03`. Only the fifth is documented.
- [ ] `SELECT PARSE_JSON('12345678901234567890123456789012345678'), PARSE_JSON('123456789012345678901234567890123456789'), PARSE_JSON('1E400')`. snowmock: the 38 digits, `1.234567890123457e+38`, and `100069` for the last.
- [ ] `SELECT 1.50::VARIANT, 1.5::FLOAT::VARIANT, TO_VARIANT(1.50::NUMBER(10,2)), 3::FLOAT::VARIANT`. snowmock: `1.5`, `1.500000000000000e+00`, `1.5`, `3.000000000000000e+00`.
- [ ] `SELECT PARSE_JSON('"a\\u0001b\\/c é \\ud83d\\ude00"'), TO_JSON(PARSE_JSON('"a\\u0001b\\/c é"'))` (the backslashes are doubled for the SQL string). snowmock writes the control character as the escape `\u0001`, and `/`, `é` and the emoji as they are.
- [ ] `SELECT TO_JSON(PARSE_JSON('{"b":1,"a":[1,null,{"c":true}]}')), TO_JSON(PARSE_JSON('null')), TO_JSON(PARSE_JSON('"s"')), TO_JSON(1.5::FLOAT::VARIANT)`. snowmock: `{"a":[1,null,{"c":true}],"b":1}`, `null`, `"s"`, `1.500000000000000e+00`.

`PARSE_JSON`:

- [ ] The messages of `SELECT PARSE_JSON('{a: 1}')`, `('{''a'': 1}')`, `('[1, 2')`, `('nonsense')`, `('1 2')`, `('[1,]')`, `('{"a": 1, "a": 2}')`. snowmock: `100069` with its own reason and a byte position; for the last, `duplicate object attribute "a", pos 12`, where the position is the end of the second key (Snowflake's documented example gives a position without saying what it counts).
- [ ] `SELECT PARSE_JSON(1), PARSE_JSON(TRUE), PARSE_JSON('1', 'x'), PARSE_JSON('1', NULL)`. snowmock refuses each.
- [ ] `SELECT PARSE_JSON('[1,,2]'), PARSE_JSON('undefined'), PARSE_JSON('NaN'), PARSE_JSON('-1e-400')`. snowmock: `100069` for the first three, `-0.000000000000000e+00` for the last.
- [ ] JSON nested 1,001 arrays or objects deep. snowmock: `100069`; 1,000 are read.
- [ ] `SELECT PARSE_JSON('01'), PARSE_JSON('-00.5')`, and a string with a raw tab or line break in it. snowmock: `100069` for each, as the JSON grammar says.
- [ ] `SELECT PARSE_JSON('0.30000000000000004e0')::FLOAT = 0.1::FLOAT + 0.2::FLOAT, PARSE_JSON('1.7976931348623157e308')`. snowmock: true, and `1.797693134862316e+308`.

Conversions to a semi-structured type:

- [ ] `CREATE TABLE vi (v VARIANT, o OBJECT, a ARRAY)`, then `INSERT INTO vi (v) VALUES (1)`, `VALUES ('text')`, `VALUES (1.50), ('x')`, `VALUES (TRUE)`, `VALUES (NULL)`, and `INSERT INTO vi (v) SELECT 1`, `SELECT 'text'`, `SELECT '{"a": 1}'`. snowmock: the number `1`, the string `"text"`, `1.5` and `"x"`, `true`, NULL; and from the `SELECT`s the number, the string, and the string `"{\"a\": 1}"` (not parsed).
- [ ] `INSERT INTO vi (v) VALUES (PARSE_JSON('1'))`, `VALUES (TO_VARIANT(1))`, `VALUES ('x'::VARIANT)`, and `SELECT * FROM VALUES (PARSE_JSON('1'))`. snowmock: `002014` (`22000`), `Invalid expression [PARSE_JSON(...)] in VALUES clause`, for all four. Check the code, the text inside the brackets, and whether the last two fail at all.
- [ ] `INSERT INTO vi (v) SELECT DATE '2024-02-29'`, `SELECT TO_VARIANT(CURRENT_TIMESTAMP)`, `SELECT TO_VARIANT(TO_BINARY('00'))`, `SELECT 'NaN'::FLOAT::VARIANT`. snowmock refuses each.
- [ ] `SELECT PARSE_JSON('[1]')::OBJECT`, `SELECT PARSE_JSON('1')::OBJECT`. snowmock: `100071` (`22000`), `Failed to cast variant value [1] to OBJECT`. The code and the text are from memory of similar errors.
- [ ] `SELECT 'x'::OBJECT, 1::OBJECT`. snowmock refuses.
- [ ] `SELECT 1::ARRAY, 'x'::ARRAY, PARSE_JSON('{"a": 1}')::ARRAY, PARSE_JSON('null')::ARRAY, PARSE_JSON('null')::OBJECT`. snowmock: the one-element arrays `[1]`, `["x"]`, `[{"a": 1}]`, then NULL and NULL.
- [ ] Into the columns: `INSERT INTO vi (o) SELECT PARSE_JSON('{"a": 1}')` and `INSERT INTO vi (a) SELECT PARSE_JSON('[1]')` (snowmock: stored), and `INSERT INTO vi (o) SELECT PARSE_JSON('[1]')`, `INSERT INTO vi (o) SELECT '{"a": 1}'`, `INSERT INTO vi (a) SELECT 'x'`, `INSERT INTO vi (a) VALUES (1)`, `INSERT INTO vi (a) SELECT PARSE_JSON('{"a": 1}')` (snowmock refuses each; Snowflake may fail them with `002023`, or convert).
- [ ] `INSERT INTO t (id) SELECT PARSE_JSON('1')` into a `NUMBER` column, and into a `VARCHAR` column. snowmock refuses both.
- [ ] `SELECT TRY_CAST('1' AS VARIANT), TRY_CAST(PARSE_JSON('1') AS INT)`. snowmock refuses both.

Casts from a `VARIANT`:

- [ ] `SELECT PARSE_JSON('"Ada"')::VARCHAR, PARSE_JSON('1.50')::VARCHAR, PARSE_JSON('true')::VARCHAR, PARSE_JSON('null')::VARCHAR, PARSE_JSON('{"k": [1, "x"]}')::VARCHAR, PARSE_JSON('1.5e0')::VARCHAR`. snowmock: `Ada`, `1.5`, `true`, NULL, `{"k":[1,"x"]}`, `1.5` (the last one is recorded, 2026-12-25).
- [ ] `SELECT PARSE_JSON('1.5')::INT, PARSE_JSON('"12"')::INT, PARSE_JSON('"1.5"')::INT, PARSE_JSON('2.5e0')::NUMBER(5,1), PARSE_JSON('null')::INT, PARSE_JSON('"1e2"')::FLOAT`. snowmock: `2`, `12`, `2`, `2.5`, NULL, `100`.
- [ ] `SELECT PARSE_JSON('"abc"')::INT`. snowmock: `100038`, `Numeric value 'abc' is not recognized`.
- [ ] `SELECT PARSE_JSON('[1]')::INT`, `PARSE_JSON('{"a":1}')::BOOLEAN`, `PARSE_JSON('true')::DATE`. snowmock: `100071`, `Failed to cast variant value [1] to FIXED` (`… to BOOLEAN`, `… to DATE`).
- [ ] `SELECT PARSE_JSON('0')::BOOLEAN, PARSE_JSON('2')::BOOLEAN, PARSE_JSON('"yes"')::BOOLEAN, PARSE_JSON('0.0e0')::BOOLEAN`. snowmock: false, true, true, false.
- [ ] `SELECT PARSE_JSON('true')::INT`, `PARSE_JSON('1700000000')::TIMESTAMP`, `PARSE_JSON('1')::DATE`, `PARSE_JSON('"00"')::BINARY`, `PARSE_JSON('"2024-02-29 01:02:03 +01:00"')::TIMESTAMP_TZ`. snowmock refuses each.
- [ ] `SELECT PARSE_JSON('"abc"')::VARCHAR(2)`. snowmock: `100078`, as for the string `'abc'`.
- [ ] `SELECT PARSE_JSON('[1]')::ARRAY::INT`, `PARSE_JSON('{"a":1}')::OBJECT::VARCHAR`, `PARSE_JSON('[1,2]')::ARRAY::VARCHAR`. snowmock: refused, `{"a":1}`, `[1,2]`.

Paths and comparisons (most are in the case `variant.paths_and_casts` already):

- [ ] `SELECT GET(PARSE_JSON('[1,2]'), -1), GET(PARSE_JSON('[1,2]'), 1.0), GET(PARSE_JSON('[1,2]'), 1.5), GET(PARSE_JSON('[1,2]'), '0'), GET(PARSE_JSON('{"0":1}'), 0), GET(PARSE_JSON('{"a":1}')::OBJECT, 0), GET(PARSE_JSON('[1]')::ARRAY, 'a')`. snowmock: NULL, `2` (the constant `1.0` is the number 1), refused, NULL, NULL, refused, refused.
- [ ] `SELECT GET_PATH(v, ''), GET_PATH(v, 'a..b'), GET_PATH(v, '["a b"].c'), GET_PATH(v, 'a:b')`. snowmock refuses the first two and reads the others as two steps.
- [ ] The name of the result column of `SELECT v:a.b, v['a'], v[0] FROM t`. snowmock: the text as written, in upper case (`V:A.B`, `V['A']`, `V[0]`).
- [ ] With `j` holding `{"name": "Ada", "n": 1.5, "s": "12", "t": true}`: `WHERE j:name = 'Ada'`, `j:n > 1`, `j:n = 1.50`, `j:s = 12`, `j:n = '1.5'`, `j:t = TRUE` (snowmock: all true), `j:name = 1` (snowmock: `100038`, `Numeric value 'Ada' is not recognized`), `j:t = 1` and `j:n = TRUE` (snowmock refuses), `j:missing = 1` (snowmock: NULL).
- [ ] `WHERE j:name = j:name`, `ORDER BY j:n`, `GROUP BY j:name`, `j:n BETWEEN 1 AND 2`, `j:n IN (1, 2)`, `j:name LIKE 'A%'`. snowmock refuses each.

Constructors (most are in the case `object_array.construct` already):

- [ ] `SELECT ARRAY_CONSTRUCT(1, NULL, 'a', 1.50, TRUE, PARSE_JSON('null'))`. snowmock: `[1, undefined, "a", 1.5, true, null]` on eight lines. Check how `undefined` prints and whether `1.50` keeps its zero.
- [ ] `SELECT OBJECT_CONSTRUCT('a'), OBJECT_CONSTRUCT(1, 2), OBJECT_CONSTRUCT('a', 1, 'a', 2), OBJECT_CONSTRUCT(NULL, 1)`. snowmock refuses the first three and gives `{}` for the last.
- [ ] `SELECT ARRAY_SIZE(OBJECT_CONSTRUCT()), ARRAY_SIZE('x'), OBJECT_KEYS(PARSE_JSON('1')), OBJECT_KEYS(PARSE_JSON('null'))`. snowmock refuses the first three and gives NULL for the last. And the type of `ARRAY_SIZE` (snowmock: `NUMBER(38,0)`).
- [ ] `SELECT TYPEOF(PARSE_JSON('1.0')), TYPEOF(PARSE_JSON('1e2')), TYPEOF(1::VARIANT), TYPEOF(1.5::VARIANT), TYPEOF(NULL::VARIANT), TYPEOF(ARRAY_CONSTRUCT()), TYPEOF(1)`. snowmock: `INTEGER`, `DOUBLE`, `INTEGER`, `DECIMAL`, NULL, `ARRAY`, and refused.
- [ ] `SELECT IS_DECIMAL(PARSE_JSON('1')), IS_DOUBLE(PARSE_JSON('1')), IS_INTEGER(PARSE_JSON('1.0')), IS_ARRAY(NULL), IS_NULL_VALUE(PARSE_JSON('')), IS_ARRAY(1)`. snowmock: true, true, true, NULL, NULL, and refused. The documentation says both NULL and false for a NULL argument.
- [ ] `SELECT ARRAY_AGG(n) FROM t WHERE FALSE`, `ARRAY_AGG(n) WITHIN GROUP (ORDER BY n DESC)` with NULLs in `n`, `ARRAY_AGG(DISTINCT n)`, and two `ARRAY_AGG` with different orders in one SELECT. snowmock: `[]`, the values that aren't NULL in that order, refused, and each in its own order.
- [ ] `INSERT INTO t (a) VALUES (ARRAY_CONSTRUCT(1))`. snowmock: `002014`.

`FLATTEN` (the statements are in `scripts/record/cases/round2/11_flatten.sql`):

- [ ] `SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[10, "a", null, [1, 2], {"k": 1}]')))`. snowmock: `SEQ` 1, `KEY` NULL, `PATH` `[0]` to `[4]`, `INDEX` 0 to 4, the elements, and the whole array in `THIS`. Check the column types (snowmock: `NUMBER(38,0)`, `VARCHAR(16777216)`, `VARCHAR(16777216)`, `NUMBER(38,0)`, `VARIANT`, `VARIANT`).
- [ ] The same with `OUTER => TRUE` over `'1'`, `'[]'`, `'{}'` and NULL. snowmock: one row, with NULL in `KEY`, `PATH`, `INDEX`, `VALUE` and `THIS`.
- [ ] `RECURSIVE => TRUE` over `{"a": [1, {"b": 2}], "c": {"d": 3}}`. snowmock: `a`, `a[0]`, `a[1]`, `a[1].b`, `c`, `c.d`, in that order. And with `MODE => 'OBJECT'`: only `a`, because an array is not entered.
- [ ] `PATH` of a key that isn't a plain name, `{"a b": 1, "1x": 2, "é": 3}`. snowmock: `['a b']`, `['1x']`, `['é']`.
- [ ] `MODE => 'NONSENSE'`, `NONSENSE => TRUE`, `OUTER => 1`, `FLATTEN(INPUT => 'x')`, `FLATTEN(INPUT => 1)`. snowmock refuses each.
- [ ] `SELECT value FROM TABLE(FLATTEN(INPUT => PARSE_JSON(?)))` with a bind, and `SELECT f.k FROM t, LATERAL FLATTEN(INPUT => t.j) f(s, k, p, i, val, th)`. snowmock refuses both.

Types and nullability in a result:

- [ ] `DESCRIBE RESULT` (or the driver's `description`) of `SELECT PARSE_JSON('1') AS pj, TO_VARIANT(1) AS tv, 1::VARIANT AS cv, PARSE_JSON('{}')::OBJECT AS o, PARSE_JSON('[]')::ARRAY AS a, TO_JSON(PARSE_JSON('1')) AS tj, IFF(TRUE, PARSE_JSON('1'), NULL) AS i`. snowmock: `VARIANT` three times, `OBJECT`, `ARRAY`, `VARCHAR(16777216)`, `VARIANT`, all nullable.

## Try it

```sql
CREATE TABLE events (id INT, payload VARIANT, tags ARRAY);
INSERT INTO events SELECT 1, PARSE_JSON('{"user": "ada", "n": 1.50}'), PARSE_JSON('["a", "b"]');
INSERT INTO events (id, payload) VALUES (2, 'just text'), (3, 7);

SELECT id, payload, TO_JSON(payload), tags FROM events ORDER BY id;
-- 1  {                    {"n":1.5,"user":"ada"}   [
--      "n": 1.5,                                     "a",
--      "user": "ada"                                 "b"
--    }                                             ]
-- 2  "just text"          "just text"              NULL
-- 3  7                    7                        NULL

SELECT payload::VARCHAR, payload::INT FROM events WHERE id = 3;   -- 7, 7
SELECT payload:user, payload['n'] FROM events WHERE payload:n > 1; -- "ada", 1.5
SELECT payload:user FROM events ORDER BY payload:n;               -- SNOWMOCK-0001: not yet; ORDER BY payload:n::FLOAT works
SELECT e.id, t.index, t.value FROM events e, LATERAL FLATTEN(INPUT => e.tags) t;  -- (1, 0, "a"), (1, 1, "b")
```
