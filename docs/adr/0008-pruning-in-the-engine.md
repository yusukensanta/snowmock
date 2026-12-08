# ADR 0008: Partition pruning lives at the engine boundary

Status: accepted (2026-12-08)

## Context

In Snowflake, partition pruning is cloud-services work. The compiler compares filters with partition metadata before a warehouse runs anything. snowmock mirrors the layers in its crates, and the `snowmock-optimizer` placeholder (rank 2) was meant to hold pruning.

But pruning needs the filters as *typed, resolved* expressions: which column a name refers to, the column's type, and literals already coerced to it (`price > 10` on `NUMBER(10,2)` compares decimals). In snowmock that knowledge first exists inside DataFusion, in `snowmock-exec` (rank 3), after planning. A rank-2 crate cannot see it. Re-deriving it from the SQL syntax tree would duplicate DataFusion's name resolution and type coercion, and any disagreement between the two would be a correctness bug: a wrongly pruned partition silently drops rows.

DataFusion already has a pruning predicate that turns physical filters into checks on min/max/NULL-count statistics. Its Parquet reader uses the same machinery for row groups, so it is well tested.

## Decision

- Prune in `snowmock-exec`. `SnowTable`, a DataFusion `TableProvider`, takes pushed-down filters as *inexact*, evaluates DataFusion's pruning predicate against the catalog's partition statistics, and reads only the partitions that can match.
- The statistics stay cloud-services data: written by `snowmock-storage`, kept in `snowmock-catalog`, and handed to the engine by `snowmock-service` with each table.
- Pruning still happens before any partition is read, which is what matters for behaviour and cost.
- `snowmock-optimizer` keeps the rules that work on catalog metadata alone, such as metadata-only `COUNT(*)`/MIN/MAX and the result cache.

## Consequences

- Pruning agrees exactly with how the engine evaluates filters, because it is the same engine.
- Pruning can never change a result: filters stay inexact, and unknown statistics keep the partition.
- The code doesn't follow the layer split here. `docs/internals/pruning.md` explains the mapping to Snowflake's layers.
