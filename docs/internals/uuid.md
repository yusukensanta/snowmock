# The `UUID` type

## How Snowflake does it

A [`UUID`](https://docs.snowflake.com/en/sql-reference/data-types-uuid) is a type of its own of 16 bytes, neither text nor binary. Recorded on Snowflake 10.44, 2026-12-30 and 2026-12-31:

- **Text to `UUID`.** Only the form 8-4-4-4-12, in either case; it prints in lower case. Other text is `260024`, and NULL under `TRY_CAST`. An empty text is NULL in a cast and a comparison, and fails in an `INSERT`. Another type is `001007`.
- **`UUID` to text.** 36 characters. A cast of a column to a shorter `VARCHAR` is `100078`; a constant keeps its 36 characters there, in the shorter type. `TRY_CAST` to text is `001065`. A column of text takes a `UUID`, with the check of its length. A cast to `BINARY`, a number, `BOOLEAN` or a date is `001007`.
- **Comparison.** By the bytes, unsigned, NULL last. Text beside a `UUID` is read as one; a number is `001038`.
- **`VALUES` of an `INSERT`.** Text in the same column as a `UUID` is read as one, also for a column of text; there an empty text fails.
- **Files.** A CSV file has the text, never in quotes; an empty field is NULL and `""` fails. A Parquet file has the 16 bytes (`FIXED_LEN_BYTE_ARRAY(16)`, without a logical or converted type) and nothing that says they are a `UUID`: `INFER_SCHEMA` and `$1:id` say `BINARY`, also with `BINARY_AS_TEXT = TRUE`, a `UUID` column takes them back, and a `VARCHAR` column gets them as hexadecimal; columns of numbers, dates and the like are `100071`. Text with hyphens in a Parquet file is read as a `UUID` too, and any other value is `100071`.
- **Where the type is lost.** `USING` of `EXECUTE IMMEDIATE` and `GETVARIABLE` give text. So does a `VARIANT`, an `OBJECT` or an `ARRAY` with a `UUID` in it as a variable of a block, a parameter of a procedure or of a function whose body is a block, and in `RESULT_SCAN`: `SELECT v INTO :w … WHERE v = :w` finds no row, and `v <> :w` is true for it. A variable or a column of the type `UUID` keeps it. snowmock does the same.
- **`VARIANT`, `OBJECT`, `ARRAY`.** A `UUID` keeps its type there: `TYPEOF` is `UUID`, it prints as a string, isn't equal to the same text in a `VARIANT`, and orders after everything else, JSON `null` and a missing element of an array too. Beside plain text the `VARIANT` counts as text, so there the case matters. `v::UUID` takes a `UUID` or a text that is one; the rest, an empty text too, is `100071`, and JSON `null` is NULL. Columns of the two types take each other's values the same way.
- **Aggregates.** `MIN`, `MAX` and `MODE` are `002016`, `SUM` and `AVG` `001044`.
- **Names.** `UUID[SB16]` in `SYSTEM$TYPEOF`, `UUID` in `DESCRIBE TABLE` and `INFORMATION_SCHEMA`, `{"type":"UUID","nullable":true}` in `SHOW COLUMNS`, `uuid` in `SHOW VARIABLES`. The SQL API gives a column of it the type `text` with the length 0.
- **`TO_UUID` and `TRY_TO_UUID`** convert as the casts do. `TRY_TO_UUID` of a `NULL` without a type is `001065`, where `TRY_CAST(NULL AS UUID)` is NULL.
- **`UUIDV7()`** is a new value of version 7 for each call and row. All rows of a statement have one time, and their values are in the order of the rows. Two written calls never give one value, also as the arguments of two equal aggregates or window functions or in two equal scalar subqueries; a common table expression read twice has one. A `VALUES` list takes no call (`002014`), nor the keyword `DEFAULT` for a column with such a default; a column that the `INSERT` leaves out gets its value. As a `DEFAULT` it works for a `UUID` column and, with a cast, for a column of text; without one it is `002262` there, and `ADD COLUMN` takes no such default (`002263`).
- **`EXTRACT(EPOCH_MILLISECOND FROM …)`** gives the time of a version 7 value, and NULL for another version or variant. `EPOCH_MILLISECONDS` is the same, and any other part `001008`.
- **Functions.** A parameter takes text. An argument that is a `UUID` goes to a parameter that is one, else a `VARIANT`, else a `VARCHAR`; text goes to a `VARCHAR`, a `BOOLEAN`, then a `UUID`, before a `DATE` or a number.

## How snowmock does it

[ADR 0019](../adr/0019-uuid-as-a-type-of-its-own.md) has the decision. `SfType::Uuid` is the type in the catalog; `uuid_type.rs` in `snowmock-exec` has the rest.

1. **A value** is a struct with one field, `uuid`, of 16 bytes, in the engine and in a partition. No smallest and largest value is kept, so a filter on it skips no partition.
2. **Casts.** `snowmock-sql` writes `x::UUID` and `UUID '…'` as `snowmock_uuid(x)`, and `TRY_CAST` as `snowmock_try_uuid(x)`. A pass over the plan (`rewrite`) makes `snowmock_uuid_text(x)` of a cast to `VARCHAR`.
3. **Comparison.** The engine compares, orders, groups and joins the structs. Text beside one becomes a `UUID` in an `ExprPlanner` for the operators, because the engine checks their types first, and in the pass for `IN` and `BETWEEN`.
4. **Everything else is refused.** The pass knows the expressions that give Snowflake's answer; any other that has a `UUID` in it is `SNOWMOCK-0001`. Add one there only with a recorded answer.
5. **Writing.** `assign.rs` gives a column text and `UUID`s (`stored`), with the errors of an `INSERT`.
A text function, `||` and `LIKE` take a `UUID` as its text, with the types of `id::VARCHAR` (recorded 2026-12-31, #1447): the planner wraps the text arguments of the functions in `text_arguments`, and for `SUBSTR` and `TRIM`, which don't come by it, the pass does.

In a conditional text beside a `UUID` is read as one, and the result is a `UUID` (recorded 2026-12-31, #1447). `NULLIF` of a text and a `UUID` is its text on Snowflake, and is refused here.

6. **In a `VARIANT`** a value is `Typed::Uuid`, stored as the word `@u` and the 32 digits. A comparison of a `UUID` and a `VARIANT` makes a `VARIANT` of the first. `v::UUID` reads the value as text (`snowmock_variant_scalar`), then as any text; a `BINARY` of 16 bytes is one too. `HASH` refuses it in `hash.rs`, so that no value gets fixed ([ADR 0018](../adr/0018-hash-values-are-snowmocks-own.md)). The list `HOLD` has the functions that take a bare `UUID` there.
7. **`UUIDV7()`** (`uuid_v7.rs`) has the milliseconds of the statement's start, from the service's clock. The 26 bits behind the version and the variant count up from a random number. Each statement goes on from its own last value, so its values are in order whatever other statements run meanwhile, and from the last one of all if that has the same millisecond, so statements one after the other are in order under a clock that stands still too; the last 48 bits are random. After 2^25 values at least the time goes on by a millisecond. The calls in an aggregate, a window function or a scalar subquery are numbered, or the engine would compute two equal ones once.
8. **Results.** `value_at` gives the text, and the server the type `text`.

## Differences

- Refused with `SNOWMOCK-0001`, though Snowflake takes them: `HASH` of a `VARIANT`, an `OBJECT` or an `ARRAY` with a `UUID` in it; one as the key of `OBJECT_AGG`; `IFF`, `COALESCE`, `GREATEST`, `LEAST` and set operations of a `UUID` and a `VARIANT`; a text function, `||` or `LIKE` over a `UUID` over a parameter of a lambda, and a function that isn't in `text_arguments`; `NULLIF` of text and a `UUID`; set operations of a `UUID` and text (a `UUID` on Snowflake: the text has to be read as one before the set operation is typed); `HASH`, `HASH_AGG`, and the aggregates but `COUNT`, `LISTAGG`, `ANY_VALUE`, `APPROX_COUNT_DISTINCT`, `HLL`, `MIN_BY` and `MAX_BY`; a cast of a constant to a `VARCHAR` of less than 36 characters; a window ordered by one without a frame of rows, but `RANK`, `DENSE_RANK`, `ROW_NUMBER`, `PERCENT_RANK`, `CUME_DIST` and `NTILE`, which read none.
- `YEAR` and the like of a `UUID` are `SNOWMOCK-0001`; Snowflake says `001008`.
- The values of `UUIDV7()` in one statement are in the order in which the engine makes them, which for a large table need not be that of the rows.
- The message of `001008` for a part of a date shows some parts in capitals, where Snowflake shows them as written, and names `EXTRACT` for `DATE_PART` too. The message of `002014` for `UUIDV7()` in a larger expression shows only the call.
- An `INSERT` of a number says `NUMBER(38,0)` where Snowflake says `NUMBER(1,0)`, as for other column types.
- A number in the same column of an `INSERT`'s `VALUES` as a `UUID` is `260024`; Snowflake says `002013`. In a `VALUES` list of a query, a `UUID` beside text is refused, and so is text beside one in an `INSERT` into a `VARIANT` column, where Snowflake reads it as a `UUID`.
- A function that v0.23.0 stored with `RETURNS UUID` and a body of another type still gives what the body gives. `CREATE FUNCTION` refuses a new one with `090207`, as Snowflake does (recorded 2026-12-31).
- Bytes of another size than 16 for a `UUID`, in a `VARIANT` or a Parquet file, are `SNOWMOCK-0001`; Snowflake fails with an internal error.
- How Snowflake reads 16 bytes that a Parquet file marks as Parquet's own `UUID`, or that are in a list, a struct or a map, isn't recorded. snowmock reads them as any other bytes: as text with `BINARY_AS_TEXT = TRUE`, the default.
- In a `COPY` of a Parquet file into a `UUID` column, a list, a struct or a map, and bytes that are no UTF-8 in a column of another form, are `SNOWMOCK-0001`; Snowflake says `100146` for the second. The `100071` for a `FLOAT` shows `0.10000000149011612` where Snowflake shows `1.000000014901161e-01`.
- What length a driver gets for the column isn't recorded; snowmock says 0, as the SQL API does.

## Try it

```sql
create table t (id uuid, n int);
insert into t values ('0190F3C2-7B1E-7A3C-8F2D-1A2B3C4D5E6F', 1), (null, 2);
select id, system$typeof(id) from t where id = '0190f3c2-7b1e-7a3c-8f2d-1a2b3c4d5e6f';
```
