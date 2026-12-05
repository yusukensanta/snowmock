# ADR 0002: DataFusion as the query engine, not DuckDB

Status: accepted (2026-12-05)

## Context

A wrapper around DuckDB would give wide SQL coverage quickly, but DuckDB owns its storage, so micro-partitions, pruning, Time Travel and clone could not be built — and building them is a main goal.

## Decision

Use Apache DataFusion, extending it with a custom `TableProvider` (storage layer), optimizer rules (pruning, metadata-only answers) and Snowflake functions.

## Consequences

The internals can be built for real. Cost: less SQL out of the box, so the rewrite and function crates carry more work; the first useful release arrives later.
