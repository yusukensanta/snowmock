# ADR 0009: Partitions match table columns by column id

Status: accepted (2026-12-15)

## Context

A partition is an immutable Parquet file holding the columns its table had when the file was written. `ALTER TABLE … ADD COLUMN` and `DROP COLUMN` change only the catalog, as on Snowflake, so a table's current columns and an older partition's columns drift apart. A scan must still give every row of every partition the table's current columns (#153).

Recorded on Snowflake: rows written before an `ADD COLUMN` read the column's DEFAULT (or NULL), and a column that is dropped and then added again with the same name reads NULL in old rows. The old data doesn't come back. Matching a file's columns to the table's by name can't tell those two columns apart, and matching by position breaks after any drop.

## Decision

- Each catalog column has an id (`ColumnDef::id`), unique within its table and never reused while any partition still holds it. CREATE TABLE numbers its columns `1..=n`, and `ADD COLUMN` takes one more than the largest id in the table or any of its partitions, also those in the log of the streams (ADR 0020) and in that of its changes (ADR 0022).
- An INSERT writes each column's id as its Parquet field id (`PARQUET:field_id`), and the partition's statistics record the same ids.
- A scan matches the table's columns to a file's by field id. A column the file doesn't have reads the column's DEFAULT, which `ADD COLUMN` only accepts as a literal of a fitting type, as on Snowflake (`002263`, `002023`), or NULL. A query computes that value only for the columns it reads, so a default the engine can't evaluate fails only those queries. Pruning looks up statistics the same way, so a partition without the column keeps unknown statistics and is never pruned on it.
- The ids stay off the schema the engine plans with: the field ids exist only in the files and statistics, so they never meet in a join or a union.
- Data written before ids existed has none: tables load with ids `1..=n` in column order, and files without field ids are matched by name.

## Consequences

- `ADD COLUMN` and `DROP COLUMN` stay metadata-only, and old partitions are never rewritten.
- A table whose data predates the ids, and that already had a column dropped and added again, can still show the dropped column's data. Only tables changed after this ADR get exact behaviour.
- A file's own columns become the source of truth for what it holds, so a partition whose statistics are missing still reads correctly.
- Old rows read the column's *current* DEFAULT. That is the value `ADD COLUMN` set, because snowmock can't change a default yet. When `ALTER COLUMN … SET DEFAULT` arrives, the added value has to be kept separately, since on Snowflake the existing rows keep the value they were given when the column was added.
