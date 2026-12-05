# ADR 0004: SQLite for the metadata store

Status: accepted (2026-12-05)

## Context

The catalog needs transactions and must survive restarts when a data directory is set; tests need an in-memory store.

## Decision

Use SQLite (rusqlite, bundled) behind a `MetadataStore` trait, with an in-memory implementation for tests.

## Consequences

Zero setup and inspectable with any SQLite tool. Snowflake uses FoundationDB; the trait leaves room to try it later.
