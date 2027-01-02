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
| Registry | `cargo xtask registry coverage` after every change to the registry or the conformance cases, `cargo xtask registry check`, `cargo xtask registry stats` |
| Image | `docker buildx bake -f docker/docker-bake.hcl slim` (or `dev`, `record`, `ci`) |

## How work flows

1. Every change starts as an issue. Upstream Snowflake changes become issues automatically ([release watcher](scripts/release-watch/README.md)).
2. Pick an issue, or add the `claude` label to hand it to Claude Code (owner only).
3. Branch `<type>/<issue>-<slug>`, open a PR with a Conventional Commit title, fill in the checklist.
4. CI must be green and the CODEOWNER must approve. PRs are squash-merged.


## Issues and labels

The labels are in `.github/labels.yml`. An open issue has:

- one `type:` label (`bug`, `fidelity`, `feature`, `chore`, `docs`, `epic`);
- one or more `area:` labels;
- one label that says what happens next:

| Label | Meaning |
|---|---|
| `status:ready` | can be worked on now, nothing to decide first |
| `status:in-progress` | somebody, or a Claude session, is working on it |
| `status:needs-recording` | waits for answers recorded from a real account |
| `status:blocked` | waits for another issue or for a design (ADR) |
| `needs-maintainer` | waits for a decision or for access only the maintainer has |
| `status:close-candidate` | proposed to close as not planned |
| `needs-triage` | not looked at yet |

A tracking issue has `type:epic` and needs no status; its work is in the issues it lists. An issue the release watcher opens comes with `release-watch`, a `source:` label and `needs-triage`; it gets its type and area when somebody reads it.

Whoever takes an issue changes `status:ready` to `status:in-progress`, and back when they stop without finishing. The `issue-labels` workflow adds `needs-triage` to a new issue that lacks a type or a status.

Open an issue for a wrong answer, a leak, a crash, or a feature somebody plans to build. A different error text, or a statement that snowmock refuses with a clear error, goes into the **Differences** section of the internals note and `docs/compatibility.md`, not into an issue. Search first; add to an open issue where one covers it.

Issues are swept from time to time: one with `status:close-candidate` is closed with the reason in a comment, and so is one that merged work has finished. Closing loses nothing: reopen an issue when it is needed after all. A reopened issue loses `status:close-candidate` and gets `needs-triage`.

## Fidelity levels

Every Snowflake feature has a level in `registry/features.yaml`: L0 rejected clearly, L1 accepted and stored, L2 behaviour emulated (needs an internals note), L3 verified against real Snowflake (needs conformance cases). Raising a level is the usual unit of work.

## Reporting differences from Snowflake

Use the "Behaviour differs from Snowflake" issue form with the SQL, Snowflake's output and snowmock's output. That is for another answer than Snowflake's; for another error text see "Issues and labels" above.
