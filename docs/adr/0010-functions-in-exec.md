# ADR 0010: SQL functions live in the engine crate

Status: accepted (2026-12-24)

## Context

The first plan gave Snowflake's built-in functions a crate of their own, `snowmock-functions` (rank 1). It stayed empty, while the functions were written in `snowmock-exec`.

That happened for a reason. Most functions here are not self-contained. The result type of `COALESCE` or `ROUND` depends on how the engine types numbers, conditional functions must not evaluate a branch that is ruled out, and several functions are rewritten while the query is planned. A separate crate below `exec` couldn't use any of that code. It would either need its own copy, or `exec` would have to be split first.

## Decision

- SQL functions stay in `snowmock-exec`, next to the planning code they use.
- The empty `snowmock-functions` crate is removed.

## Consequences

- No code moves, and there is one place to add a function.
- `snowmock-exec` is the largest crate and will keep growing, so it needs clear modules: a new function belongs in a module for its family, not in `lib.rs`.
- If self-contained functions ever make builds slow, they can move to a crate later without changing behaviour.
