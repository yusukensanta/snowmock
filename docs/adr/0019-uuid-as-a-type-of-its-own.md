# ADR 0019: A `UUID` is a type of its own, held as 16 bytes in a one-field struct

Status: accepted (2026-12-31)

## Context

Snowflake has a [`UUID`](https://docs.snowflake.com/en/sql-reference/data-types-uuid) type (#1447). It is neither text nor binary (recorded 2026-12-30 and 2026-12-31):

- It reads only the form with 8-4-4-4-12 hexadecimal digits, in either case, and prints it in lower case. `SYSTEM$TYPEOF` says `UUID[SB16]`, `DESCRIBE TABLE` says `UUID`, without a length.
- It orders by its bytes. Text beside it is read as a `UUID`, so the other case is equal and other text fails (`260024`); an empty text is NULL there, but fails in an `INSERT`.
- There is no cast from or to `BINARY` or a number. `MIN`, `MAX` and `SUM` refuse it.
- A driver gets it as text, with `text` as the column's type.
- In a `VARIANT` it keeps its type: `TYPEOF` is `UUID`, and it isn't equal to the same text.

snowmock refuses all of it. A column of the type changes what a data directory holds, so three things had to be chosen first: the type in the catalog, the value in the engine and in a partition's file, and what an older version does with both.

Ways that were looked at for the catalog:

- **`BINARY(16)` or `VARCHAR(36)` with a mark beside it.** An older version ignores a mark it doesn't know. It would show the first in hexadecimal digits and take any bytes, and take any text for the second. It also drops the mark when it writes the table's columns again. Both are wrong without a sign of it.
- **A type name of its own.** An older version doesn't know the name and fails.

And for the engine and the file:

- **A bare `FixedSizeBinary(16)`.** Taken: that is a `TIMESTAMP_NTZ` ([ADR 0016](0016-timestamps-of-every-year.md)).
- **Text or `Binary` with the type in the field's metadata.** Metadata is lost in `CASE`, `COALESCE`, `UNION` and joins ([ADR 0012](0012-semi-structured-values-as-json-text.md)).
- **Parquet's own `UUID` annotation in the file.** Better for other tools that read the file, which nothing asks for. It needs a conversion on each read and write.

## Decision

- **In the catalog** the type is `SfType::Uuid`, written `UUID`.
- **In the engine** a value is a struct with one nullable field, named `uuid`, of `FixedSizeBinary(16)`: the bytes in the order in which they are printed. SQL NULL is a NULL struct. This is how `TIMESTAMP_TZ` and the semi-structured types are held, and for the same reason: the engine carries the type through every expression and doesn't mix it with another.
- **In a micro-partition** the column is that struct, written by Parquet as it is. As for a `VARIANT`, only the count of NULLs is kept, so a filter on a `UUID` skips no partition. The smallest and largest value can be added later without a change to a file.
- **Comparing, ordering, grouping and joining** are the engine's own, on the struct. A `VARIANT` needs a key made from its value for them; a `UUID` doesn't. Tried on DataFusion 56.1 with bytes on both sides of `80`, equal values and NULL: `=`, `<`, `IN`, `BETWEEN`, `IS DISTINCT FROM`, `ORDER BY`, `GROUP BY`, `DISTINCT`, `COUNT(DISTINCT)`, joins, subqueries, set operations, `CASE`, `COALESCE`, `NULLIF`, `GREATEST`, `PARTITION BY`, `LAG` and `FIRST_VALUE` give the right rows, in the order of unsigned bytes that Snowflake has. Three things need code of our own:
  - The engine refuses a struct beside text or a number. For text, the rewrite of the query makes a `UUID` of it first; for the rest, the error becomes Snowflake's.
  - `MIN` and `MAX` answer in the engine, but Snowflake refuses them (`002016`).
  - A window with `ORDER BY` and no frame, such as `RANK() OVER (ORDER BY id)`, fails in the engine. It needs the bytes as its key, or a refusal.
- **An expression that no rule covers is refused** with `SNOWMOCK-0001`, as for a `VARIANT`, never left to the engine.
- **To a driver** the value goes as text of 36 characters, with the type `text`.
- **In a `VARIANT`** the value is a typed word in the stored text, as a date or a binary value is: `@u` and the 32 digits. It orders after JSON `null`, last of all kinds, as recorded.
- **`UUIDV7()`** takes its time from `snowmock_core::Clock` ([ADR 0005](0005-virtual-clock.md)). A test's clock can stand still, so a counter in the bits behind the milliseconds keeps the values in order ([RFC 9562](https://www.rfc-editor.org/rfc/rfc9562), section 6.2).

## What an older version does

Tried with the released v0.23.0 on data directories in which the catalog's type and the stored word were changed to what is decided above. Each pull request that writes such data tries it again with what it writes.

| In v0.23.0 | What happens |
| --- | --- |
| Opening the directory | Works, and changes nothing in the metadata |
| Any statement about a table with a `UUID` column: `SELECT` (also of its other columns), `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `ALTER`, `DESCRIBE`, `CLONE`; a view that reads it | Fails: `000013`, `unknown type UUID` |
| `SHOW TABLES`, `SHOW OBJECTS` and `SHOW COLUMNS` of its schema, its database or the account (also without `IN`), `INFORMATION_SCHEMA.TABLES` and `COLUMNS` of its database, a clone of its schema or database | Fail the same way, also about other tables |
| Other tables and views, new tables, the same listings of another schema or database, `SHOW VIEWS`, `SHOW SCHEMAS`, `SHOW DATABASES` | Work |
| `DROP TABLE` of the table, `DROP SCHEMA` | Work; the listings then work again |
| `UNDROP TABLE` of it | Says that it failed, but the table is back, and so are the failing listings |
| A `VARIANT` column with a `UUID` in it | A statement that reads the values fails: `000013`, `stored VARIANT is not canonical`. One that doesn't, such as `COUNT(*)` or a `DELETE` by another column, works and keeps the value as it is |
| A column whose default is `UUIDV7()` | An `INSERT` that needs the default fails with `002139` |
| A function with a `UUID` argument | A call fails with `002040` |

So nothing is read wrongly and nothing is damaged: after an upgrade everything is there again. The price is the listings, which one such table breaks for its schema, its database and the account. Releases that are out can't be changed; that a later version should let an unknown type fail only its own table is a question of its own.

A **newer version** has nothing to convert, as no data directory has a column of the type. But v0.23.0 takes `UUID` in the definition of a function, a procedure or a view without looking at it. Most of these fail when they are used and will work. A function that only *returns* a `UUID` runs today, and its type is ignored: `RETURNS UUID AS 'x'` gives the number `x`. The pull request that gives such a function the type compares it with Snowflake and says in its upgrade notes what changes.

## Not in scope

- `HASH` and `HASH_AGG` of a `UUID`: their values can never change once they are out ([ADR 0018](0018-hash-values-are-snowmocks-own.md)), so the form is chosen there. Refused until then.
- Skipping partitions by a filter on a `UUID`.
- `UUID_STRING()`, which stays text, as on Snowflake.
- `UUID` in the columns of external, dynamic and Iceberg tables, whose definitions snowmock only keeps.
- A change to how v0.23.0 or a later version lists tables with a type it doesn't know.

## Consequences

- A data directory with a `UUID` in it can't go back to v0.23.0 without the failures above. The release says so under *Not Readable By Older Versions*.
- The pull requests that write the type, and the one for `VARIANT`, should be in one release, so that this happens once.
- Every function that takes a value of any type has to know the struct or refuse it.
- Tools that read the partition files find a group with 16 plain bytes, not a column marked as a `UUID`.
