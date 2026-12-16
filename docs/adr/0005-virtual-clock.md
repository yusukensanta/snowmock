# ADR 0005: A virtual clock for all time-dependent behaviour

Status: accepted (2026-12-05)

## Context

Time Travel retention, task schedules, resource-monitor resets and ACCOUNT_USAGE latency all depend on time; tests must not sleep.

## Decision

All code reads time through `snowmock_core::Clock`. Clippy forbids `SystemTime::now`, `Instant::now`, `chrono::Utc::now` and `chrono::Local::now` elsewhere. Tests and `SYSTEM$SNOWMOCK_ADVANCE_TIME` move a `VirtualClock`.

## Consequences

Month-long behaviour is testable in milliseconds. Cost: every time read must be threaded through a clock handle.
