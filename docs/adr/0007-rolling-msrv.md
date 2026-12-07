# ADR 0007: Rolling MSRV, three releases behind stable

Status: accepted (2026-12-08)

## Context

snowmock is an application. Most people run the released binary or container image, which is built with the toolchain pinned in `rust-toolchain.toml`. The MSRV (workspace `rust-version`) matters only to people building from source, and no downstream crate inherits it.

Until now the MSRV moved only when a dependency forced it. A DataFusion upgrade then failed the `msrv` CI job in the middle of unrelated work (#64). The version was also written in four places.

DataFusion, the dependency that sets our pace, supports the last four stable Rust minor releases. Its MSRV therefore trails stable by about three releases.

## Decision

- The MSRV is the newest Rust release that is at least 127 days old: three six-week release cycles plus one day, so about stable minus 3, the same window as DataFusion.
- Renovate proposes the bump monthly. A custom regex manager reads rust-lang/rust GitHub releases and applies `minimumReleaseAge: '127 days'`. Cargo maintains its own MSRV with the same mechanism.
- Workspace `rust-version` in `Cargo.toml` is the only copy. Clippy reads it, because `clippy.toml` sets no `msrv`. The CI `msrv` job reads it with `sed` and runs `cargo check` on that toolchain.

## Consequences

- A DataFusion upgrade should not need a newer compiler than our MSRV. If one ever does, the upgrade PR raises `rust-version` itself, as before.
- Contributors building from source need a Rust release about four months old or newer.
- An MSRV bump is a one-line, reviewable PR. Raising the MSRV cannot break code that compiles today, so review only needs to check that CI is green.
