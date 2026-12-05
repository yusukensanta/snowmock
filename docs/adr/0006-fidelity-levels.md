# ADR 0006: Fidelity levels and the feature registry

Status: accepted (2026-12-05)

## Context

"Emulate every Snowflake feature" never finishes and cannot be measured without structure.

## Decision

Every command, function, object, view and parameter gets a level in `registry/features.yaml`: L0 rejected clearly, L1 accepted and stored, L2 behaviour emulated (needs an internals note), L3 verified against Snowflake (needs conformance cases). `cargo xtask registry check` enforces the proof.

## Consequences

Coverage is published and honest; L1 makes tools like Terraform work early; work is chosen by raising levels.
