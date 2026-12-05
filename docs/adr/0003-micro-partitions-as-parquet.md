# ADR 0003: Micro-partitions stored as Parquet files

Status: accepted (2026-12-05)

## Context

Snowflake stores tables as immutable, columnar micro-partitions with per-column statistics in metadata.

## Decision

Each micro-partition is one immutable Parquet file in an object store (`object_store` crate); statistics are copied into the metadata store at write time. Default target size is small (16 MB) so pruning is visible on test data.

## Consequences

Parquet gives columnar layout and statistics for free and is readable with standard tools when debugging. Snowflake's own format is proprietary; we do not mimic its bytes.
