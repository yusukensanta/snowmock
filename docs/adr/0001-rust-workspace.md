# ADR 0001: Rust workspace of small, layered crates

Status: accepted (2026-12-05)

## Context

snowmock needs to ship as a static binary, a Node addon and later a Python wheel, start fast in CI, and be a vehicle for learning Rust.

## Decision

Write snowmock in Rust as one Cargo workspace of crates grouped by Snowflake layer, with ranks in `layers.toml` enforced by `cargo xtask check-layers`.

## Consequences

One core serves every distribution channel. Layering keeps each crate replaceable and testable alone. Cost: more crates to manage, and longer first builds.
