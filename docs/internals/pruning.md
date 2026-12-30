# Partition pruning (fidelity L2)

## How Snowflake does it

Snowflake has no indexes. What it has instead is metadata about every micro-partition, kept by the cloud services layer: for each column, the smallest and largest value and the number of NULLs.

When a query has a filter such as `WHERE order_date >= '2024-03-01'`, the compiler checks each partition's range for that column *before* any warehouse is involved. A partition whose `order_date` maximum is in February cannot contain a matching row, so it is never downloaded or scanned. This is *pruning*.

- **It is conservative.** Metadata can only prove that a partition has *no* matches. Partitions that survive are still scanned and filtered row by row.
- **It depends on data layout.** Pruning works well when values that are queried together are stored together, which is what natural load order (by date, say) or a clustering key gives. On randomly ordered data every partition's range covers almost everything, and nothing is pruned.
- **You can see it.** The query profile's table-scan operator reports *Partitions scanned* against *Partitions total*. The ratio is the first thing to look at in a slow query.

References: [Micro-partitions & data clustering](https://docs.snowflake.com/en/user-guide/tables-clustering-micropartitions), [Query profile](https://docs.snowflake.com/en/user-guide/ui-query-profile), [Clustering keys](https://docs.snowflake.com/en/user-guide/tables-clustering-keys).

## How snowmock does it

1. **Statistics.** `snowmock-storage` computes each partition's min, max and NULL count per column when it writes the Parquet file, and `snowmock-catalog` stores them with the partition (see [micro-partitions](micro-partitions.md)). Bounds are kept as text, so the catalog doesn't need to know Arrow types.
2. **Hand-off.** `snowmock-service` loads a table's current partitions, statistics included (`PartitionMeta`), and passes them to the engine in `TableInput`.
3. **`SnowTable`** (`crates/exec/src/table.rs`) is the DataFusion `TableProvider` for one table version. Nothing is read when it is registered.
   - `supports_filters_pushdown` accepts every filter as **inexact**. DataFusion gives the filters to `scan` *and* keeps its own filter on the scan's output, so pruning can only skip work, never change a result. An expression that would fail on a skipped row doesn't fail, though.
   - `scan` joins the filters with `AND` and turns them into a physical expression against the table schema. DataFusion's `PruningPredicateBuilder` rewrites it into a test on statistics: `id >= 5` becomes "the partition's max of `id` is at least 5", `price IS NOT NULL` becomes "not every row of `price` is NULL", and `OR`, `BETWEEN` and `IN` lists are handled too. A comparison of a `CASE`, which `COALESCE` and `NVL` become, says nothing about a column's range, so `scan` replaces it with `true` first: to say so itself, the builder writes the whole `CASE` into a message, and the text of nested ones doubles at each level (#379). The builder takes a NULL test of a bare column only, so `scan` first removes the widening casts that set operations put around their number columns.
   - `PartitionStatistics` serves that test. It decodes the catalog's text bounds into the column's Arrow type, one entry per partition. The bounds of a `BINARY` column are hexadecimal. A bound that is missing or doesn't parse becomes NULL, meaning unknown, and an unknown bound keeps the partition.
   - A `TIMESTAMP_TZ` column is its instant to the pruner. A comparison of one converts it to a `TIMESTAMP_LTZ` ([casts](casts.md)), and `scan` puts the column's instant in the place of that conversion. A filter that reads the column in another way, such as `tz::DATE = …`, prunes nothing (#221).
   - A conversion between `TIMESTAMP_LTZ` and a `DATE` or `TIMESTAMP_NTZ` is a function that knows the session zone, which the pruner doesn't read. `scan` gives the pruner bounds of the stored column instead (`ltz_pruning.rs`, #302): `l::date = D` is `l` between the first and last instants that can be on `D` in the zone, taken from the smallest and largest offset the zone has within three days, so a skipped or repeated time, or a skipped day, is inside. It works for `=`, `<`, `<=`, `>`, `>=`, `BETWEEN` and `IN` lists of up to 20 constants, on either side, under `AND` and `OR`. `!=`, `NOT IN`, casts to `TIME` or text, and conditions between two columns prune nothing.
   - Only partitions that pass are read from the object store. Their rows go to a `MemTable` scan, which applies the projection and limit.
4. **Numbers.** Each scan adds its partitions total and scanned to a counter shared by the statement. They reach `QueryResult.scan` (and `Inserted.scan` for `INSERT … SELECT`), then `QueryOutcome.scan`. The server logs them on the `query ok` line as `partitions_scanned` and `partitions_total`.

A condition on a `GROUP BY` key goes below the aggregate, so it prunes too. Nothing goes below an aggregate that returns a row over no input (no `GROUP BY`, or `ROLLUP`, `CUBE` and grouping sets with `()`): the engine moved conditions without a column there, such as `HAVING (SELECT MAX(v) FROM t) > 100`, which emptied the input and returned a total over no rows. `grand_totals.rs` keeps them above (#330).

Why in `snowmock-exec` and not `snowmock-optimizer`: see [ADR 0008](../adr/0008-pruning-in-the-engine.md).

## Differences

- **Statistics are min, max and NULL count only.** Snowflake also keeps distinct counts and other metadata. There's no Bloom-filter-style membership test (`contained` returns unknown), so `IN` lists prune only through their min/max.
- **Filters the pruner can't express prune nothing.** Examples: `id % 2 = 0`, most functions on the column (`REGEXP_LIKE` prunes by the plain text its pattern starts with, see [functions](functions.md)), comparisons between two columns. Snowflake's compiler has more rewrites.
- **Partitions are rows, not megabytes.** `rows_per_partition` (100 000 by default) decides the partition size, so pruning ratios on small data won't match Snowflake's.
- **Zone conversions prune in some forms only.** A filter that converts between `TIMESTAMP_LTZ` and another type prunes nothing with `!=`, `NOT IN`, a `NOT` around it, a cast to `TIME` or text, a column on both sides, an `IN` list of more than 20, a constant before 1677 or after 2262, or after the first 100 conversions of a query's filters.
- **No clustering.** Partitions follow insert order: each `INSERT` writes its own partitions, and nothing reclusters them. Data loaded in order prunes well; shuffled data doesn't, just as in Snowflake without a clustering key.
- **No join or `LIMIT` pruning.** Snowflake can also prune at run time from join results and stop reading early for `LIMIT`. snowmock prunes only from a table's own filters.
- **Where to see it.** The numbers are in the server log, not yet in a query profile or `GET_QUERY_OPERATOR_STATS` (part of #21).

## Try it

```sql
CREATE DATABASE shop;
CREATE TABLE orders (id INT, day DATE);
-- Each INSERT writes its own partition: three partitions with separate id ranges.
INSERT INTO orders VALUES (1, '2024-01-01'), (2, '2024-01-02');
INSERT INTO orders VALUES (3, '2024-02-01'), (4, '2024-02-02');
INSERT INTO orders VALUES (5, '2024-03-01'), (6, '2024-03-02');
SELECT * FROM orders WHERE id >= 5;                 -- server log: partitions_scanned=1 partitions_total=3
SELECT * FROM orders WHERE day < '2024-02-15';      -- 2 of 3
SELECT * FROM orders WHERE id % 2 = 0;              -- 3 of 3: nothing to prune with
```
