# ADR 0012: A `VARIANT`, `OBJECT` or `ARRAY` value is canonical JSON text in a one-field struct

Status: accepted (2026-12-25)

## Context

Snowflake has three semi-structured types. A `VARIANT` holds a value of any kind: a number, a string, a boolean, JSON `null`, an array, an object. `OBJECT` and `ARRAY` are the last two kinds with a type of their own. A driver receives all three as JSON text, with `variant`, `object` or `array` as the column's type in `rowtype`.

DataFusion, the engine ([ADR 0002](0002-datafusion-not-duckdb.md)), has no such types, and a micro-partition is a Parquet file ([ADR 0003](0003-micro-partitions-as-parquet.md)). So four things had to be chosen: what a value is in the engine, what it is in a file, how it reaches a driver, and how casts to and from it are made.

Ways that were looked at for the engine:

- **A string column, marked as a `VARIANT` in the field's metadata.** The simplest to store. But the engine's type of an expression is then `Utf8`, and metadata is lost in most expressions (`CASE`, `COALESCE`, a `UNION`, a join). A `VARIANT` would silently become a `VARCHAR` in the result's `rowtype`, and every string function would run on the JSON text: `UPPER(v)` would answer instead of failing.
- **The Parquet `VARIANT` encoding** (a binary value with a dictionary of keys, and optionally "shredded" columns), which the Arrow project has crates for. It is the closest to what Snowflake does inside. The engine doesn't plan with it yet, each function would have to decode it anyway, and nothing in snowmock needs its speed (performance is not a goal).
- **The engine's own nested types** (`Struct`, `List`, `Map`). They need one schema for all rows, and a `VARIANT` column has a different shape in every row.
- **A struct with one string field.** The engine carries a struct's type through every expression, and refuses to mix it with a string or to pass it to a function that takes one. `TIMESTAMP_TZ` is already held that way (`timestamp_tz.rs`).

## Decision

- **In the engine** a value is a struct with one nullable `Utf8` field. The field's name is the type: `variant`, `object` or `array`. So the three are three different engine types, and each is different from a string. SQL NULL is a NULL struct. JSON `null` is a value whose text is `null`.
- **The field holds canonical JSON text,** with words of its own for the kinds JSON doesn't have (dates, times, timestamps, binary; `variant/typed.rs`)**:** no white space, object keys sorted by code point and unique, an exact number in plain digits without trailing fractional zeros, and a double in exponent form with the fewest digits that give the same double back (`1.912e2`). A number therefore says by its form which of Snowflake's two kinds it is, and the text reads back to the value it was written from. The place of a SQL NULL in an array is the word `undefined`, as Snowflake prints it. Two equal values have the same text, with a few exceptions: an exact number and a double of the same value, the doubles `0` and `-0`, and two timestamps of one instant with different offsets.
- **What is printed is made from that text,** not stored. Snowflake prints a double inside a `VARIANT` with 15 fractional digits and an exponent (`1.912000000000000e+02`), which is one digit less than a double can need. `TO_JSON`, a cast to `VARCHAR` and a result print that form; the stored text keeps every digit, so `x::VARIANT::FLOAT` is `x`.
- **In a micro-partition** the column is that struct, written by Parquet as it is. No min/max statistics are kept for it, so a filter never prunes on one; the NULL count is kept.
- **To a driver** the value goes as text, with one element or attribute on each line and two spaces of indentation, under the type name that `ColumnMeta::semi_structured` writes.
- **A cast to one of the three types** is an engine function: the query rewrite in `snowmock-sql` turns `x::VARIANT`, `x::OBJECT` and `x::ARRAY` into `to_variant(x)`, `to_object(x)` and `to_array(x)`, the same functions a statement can call by name. What a column of these types takes from an `INSERT` or `UPDATE` is narrower, and in [the note](../internals/semi-structured.md).
- **A cast from one of them** to `VARCHAR`, a number, `BOOLEAN`, a date, a time or a timestamp is made in two steps. A pass over the plan (`variant/rewrite.rs`) puts `snowmock_variant_scalar(v, target)` under the cast, which reads the value as text: the content of a string, the digits of a number, NULL for JSON `null`. The cast the statement wrote then converts that text as it converts any string. So a `VARIANT` casts with the rounding and the errors that [casts](../internals/casts.md) already have.
- **Comparing, ordering, grouping and joining use a key.** The pass puts bytes made from the value (`variant/compare.rs`) in its place, because the engine would otherwise compare the structs by their text.
- **Every other use fails.** The same pass refuses, with `SNOWMOCK-0001`, any expression, grouping or set operation over a semi-structured value that is not on a list of ones known to give Snowflake's answer. A later feature takes its case off that list when it implements it.

## Consequences

- A result's `rowtype` is right through any expression, because the type is the engine's own and not a mark that an expression can drop.
- A use nobody has implemented is an error, not the engine's own answer. The cost is that the list of allowed uses has to grow with each feature, and a harmless expression (`GREATEST` of two `VARIANT`s) fails until someone adds it.
- A value is parsed again by every function that reads it. A statement over a large `VARIANT` column is slow compared with Snowflake, which stores common paths as columns of their own. If that matters one day, the struct's field can hold the Parquet `VARIANT` encoding instead: the functions and the rewrite keep their interfaces, and old partitions would need converting.
- JSON text has no way to say that a value is a date, a time, a timestamp or binary, which a Snowflake `VARIANT` holds with its type (`TYPEOF` answers `DATE`). The stored text has words of its own for them (`@d19782`), so it isn't JSON where a value has one; what is printed still is.
- Equality of two values is not always equality of their text (`1` and `1.0e0`, or one instant at two offsets), and Snowflake's order is not the text's. Comparison, grouping and ordering therefore go through a key, bytes made from the value (`variant/compare.rs`), which the engine compares as it does any binary value.
- Loading JSON files (`COPY INTO`) can hand each record's text to `PARSE_JSON`, or build a `Json` value itself and write its canonical text (`snowmock_exec::variant::json`).
- How Snowflake prints, converts and compares values was recorded on 2026-12-25; what is left to check is in [the semi-structured note](../internals/semi-structured.md#not-verified-against-snowflake).
