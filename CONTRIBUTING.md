# Contributing to snowmock

Thanks for helping. snowmock is a learning-driven project, so explanations are as welcome as code.

## Setup

- Install Rust with [rustup](https://rustup.rs); `rust-toolchain.toml` selects the version.
- Optional: `cargo install cargo-nextest cargo-deny`.
- Docker with Buildx for image work.

## Everyday commands

| Task | Command |
| --- | --- |
| Build and run | `cargo run -- --log-format pretty` then `curl localhost:8080/healthz` |
| Tests | `cargo ci-test` (nextest) or `cargo test --workspace` |
| Driver e2e (Node.js) | `cargo build -p snowmock-server && cd clients/node && corepack pnpm install && corepack pnpm test` (`SF_LOG=DEBUG` shows the driver's own log) |
| Driver e2e (JDBC) | `cargo build -p snowmock-server && clients/jdbc/run.sh` (needs Java 17; `JDBC_VERSION` tries another 4.x) |
| Driver e2e (Go) | `cargo build -p snowmock-server && cd clients/go && go test ./...` |
| Lints | `cargo fmt --all && cargo clippy --workspace --all-targets --all-features -- -D warnings` |
| Layering | `cargo xtask check-layers` |
| Registry | `cargo xtask registry coverage` after every registry change, `cargo xtask registry check`, `cargo xtask registry stats` |
| Image | `docker buildx bake -f docker/docker-bake.hcl slim` (or `dev`, `record`, `ci`) |

## How work flows

1. Every change starts as an issue. Upstream Snowflake changes become issues automatically ([release watcher](scripts/release-watch/README.md)).
2. Pick an issue, or add the `claude` label to hand it to Claude Code (owner only).
3. Branch `<type>/<issue>-<slug>`, open a PR with a Conventional Commit title, fill in the checklist.
4. CI must be green and the CODEOWNER must approve. PRs are squash-merged.

## Fidelity levels

Every Snowflake feature has a level in `registry/features.yaml`: L0 rejected clearly, L1 accepted and stored, L2 behaviour emulated (needs an internals note), L3 verified against real Snowflake (needs conformance cases). Raising a level is the usual unit of work.

## Reporting differences from Snowflake

Use the "Behaviour differs from Snowflake" issue form with the SQL, Snowflake's output and snowmock's output.
