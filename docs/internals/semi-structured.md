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

References: [semi-structured data types](https://docs.snowflake.com/en/sql-reference/data-types-semistructured), [PARSE_JSON](https://docs.snowflake.com/en/sql-reference/functions/parse_json), [TO_JSON](https://docs.snowflake.com/en/sql-reference/functions/to_json), [TO_VARIANT](https://docs.snowflake.com/en/sql-reference/functions/to_variant), [TO_OBJECT](https://docs.snowflake.com/en/sql-reference/functions/to_object), [TO_ARRAY](https://docs.snowflake.com/en/sql-reference/functions/to_array), [TYPEOF](https://docs.snowflake.com/en/sql-reference/functions/typeof), [data type conversion](https://docs.snowflake.com/en/sql-reference/data-type-conversion), [considerations for semi-structured data](https://docs.snowflake.com/en/user-guide/semistructured-considerations).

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
   | double | as it prints (16 digits) | the number | false for 0, else true | refused |
   | boolean | `true`, `false` | refused | the boolean | `100071` |
   | JSON `null` | NULL | NULL | NULL | NULL |
   | array, object | the compact text | `100071` | `100071` | `100071` |

   An `OBJECT` or `ARRAY` casts only to `VARCHAR`.
7. **Everything else is refused.** The same pass fails, with `SNOWMOCK-0001`, any expression over a semi-structured value except those functions, `IS [NOT] NULL`, `COUNT`, a `CASE` (so `IFF`) whose results are all of one of the three types, and the SELECT list itself; and `ORDER BY`, `GROUP BY`, `DISTINCT`, a join key and a set operation over one. A statement without a semi-structured column or function is not looked at.
8. **Results.** The engine's result conversion turns the struct into the pretty text and the type into `VARIANT`, `OBJECT` or `ARRAY`; `snowmock-server` writes `variant`, `object` or `array` into `rowtype`.

## Differences

- **Only JSON kinds.** A `VARIANT` can't hold a date, a time, a timestamp or a binary value: `TO_VARIANT` of one, and an `INSERT` of one into a `VARIANT` column, fail with `SNOWMOCK-0001`. So does a `FLOAT` that is NaN or infinite.
- **No path access yet.** `v:a`, `v['a']`, `v[0]`, `GET` and `GET_PATH` fail; so do comparing, ordering, grouping and joining on a value, `DISTINCT`, set operations other than `UNION ALL` of one type, and every function not named above (`COALESCE`, `TYPEOF`, `OBJECT_CONSTRUCT`, `ARRAY_AGG`, `FLATTEN`, …). All with `SNOWMOCK-0001` (#22).
- **Refused because nothing settles the result:** `PARSE_JSON` of a value that isn't a string; a second argument of `PARSE_JSON` that isn't the constant `'d'` or `'s'`; `TRY_CAST` to or from a semi-structured type; a cast of a `VARIANT` to `BINARY` or `TIMESTAMP_TZ`; a cast of a number inside a `VARIANT` to a date, time or timestamp, and of a boolean to a number; a cast of an `OBJECT` or `ARRAY` to anything but `VARCHAR`; a value that isn't a `VARIANT` or `OBJECT` as an `OBJECT` (`'x'::OBJECT`); a semi-structured value written to a column of another type without a cast; a value that is neither an object nor a `VARIANT` holding one written to an `OBJECT` column, and the same for `ARRAY`; a struct made by another function (`NAMED_STRUCT`); a recursive CTE with a semi-structured column; `VARIANT`, `OBJECT` and `ARRAY` bind variables.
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

- [ ] `SELECT PARSE_JSON('"Ada"')::VARCHAR, PARSE_JSON('1.50')::VARCHAR, PARSE_JSON('true')::VARCHAR, PARSE_JSON('null')::VARCHAR, PARSE_JSON('{"k": [1, "x"]}')::VARCHAR, PARSE_JSON('1.5e0')::VARCHAR`. snowmock: `Ada`, `1.5`, `true`, NULL, `{"k":[1,"x"]}`, `1.500000000000000e+00`.
- [ ] `SELECT PARSE_JSON('1.5')::INT, PARSE_JSON('"12"')::INT, PARSE_JSON('"1.5"')::INT, PARSE_JSON('2.5e0')::NUMBER(5,1), PARSE_JSON('null')::INT, PARSE_JSON('"1e2"')::FLOAT`. snowmock: `2`, `12`, `2`, `2.5`, NULL, `100`.
- [ ] `SELECT PARSE_JSON('"abc"')::INT`. snowmock: `100038`, `Numeric value 'abc' is not recognized`.
- [ ] `SELECT PARSE_JSON('[1]')::INT`, `PARSE_JSON('{"a":1}')::BOOLEAN`, `PARSE_JSON('true')::DATE`. snowmock: `100071`, `Failed to cast variant value [1] to FIXED` (`… to BOOLEAN`, `… to DATE`).
- [ ] `SELECT PARSE_JSON('0')::BOOLEAN, PARSE_JSON('2')::BOOLEAN, PARSE_JSON('"yes"')::BOOLEAN, PARSE_JSON('0.0e0')::BOOLEAN`. snowmock: false, true, true, false.
- [ ] `SELECT PARSE_JSON('true')::INT`, `PARSE_JSON('1700000000')::TIMESTAMP`, `PARSE_JSON('1')::DATE`, `PARSE_JSON('"00"')::BINARY`, `PARSE_JSON('"2024-02-29 01:02:03 +01:00"')::TIMESTAMP_TZ`. snowmock refuses each.
- [ ] `SELECT PARSE_JSON('"abc"')::VARCHAR(2)`. snowmock: `100078`, as for the string `'abc'`.
- [ ] `SELECT PARSE_JSON('[1]')::ARRAY::INT`, `PARSE_JSON('{"a":1}')::OBJECT::VARCHAR`, `PARSE_JSON('[1,2]')::ARRAY::VARCHAR`. snowmock: refused, `{"a":1}`, `[1,2]`.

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
SELECT payload:user FROM events;                                  -- SNOWMOCK-0001: not yet
```
