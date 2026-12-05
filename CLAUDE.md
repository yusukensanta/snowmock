# CLAUDE.md

Instructions for Claude Code working in this repository. Read this before changing anything.

## What snowmock is

A local Snowflake emulator in Rust with two purposes: let unmodified Snowflake clients (drivers, Snowflake CLI, Terraform) run without an account, and model how Snowflake works inside. It copies Snowflake's three layers:

- **Cloud services**: `catalog`, `sql`, `optimizer`, `txn`, `governance`, `telemetry`, `service`
- **Compute**: `exec`, `functions`, `warehouse`, `scheduler`
- **Storage**: `storage` (immutable micro-partitions as Parquet in an object store)
- **Interface**: `protocol`, `server`, `node`; **Foundation**: `core`

## Hard rules

1. Respect `layers.toml`: a crate depends only on lower-ranked crates. Run `cargo xtask check-layers`.
2. Never read the system clock. Use `snowmock_core::Clock` (clippy enforces this).
3. No `unwrap()` outside tests. Every user-visible failure is an `SfError` with Snowflake's error code and SQLSTATE where one exists; snowmock-only conditions use `SNOWMOCK-xxxx`.
4. Never edit `fixtures/` by hand; they are recorded from real Snowflake traffic.
5. Do not copy Snowflake documentation text into the repo. Link to it and describe behaviour in your own words.
6. Change only what the issue asks. Open a follow-up issue instead of widening a PR.

## Workflow for an issue

1. Read the issue, the related registry entries (`registry/features.yaml`) and any internals note (`docs/internals/`).
2. Write the failing test first: snapshot test, unit test, or conformance case (`clients/conformance/cases/`) for behaviour that must match Snowflake.
3. Implement.
4. Update the registry level and the internals note when behaviour changes (L2+ needs a note; L3 needs conformance cases).
5. Run before pushing:
   - `cargo fmt --all`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
   - `cargo ci-test` (or `cargo test --workspace`)
   - `cargo xtask check-layers`
   - `cargo xtask registry check`
6. Commit with Conventional Commits, scope = crate or area: `feat(storage): copy-on-write DELETE`. PR title uses the same format. Fill in the PR template checklist.

## Where things are

- Design document: linked from README; crate responsibilities are in each crate's `lib.rs` doc comment.
- `docs/adr/`: architecture decisions. Add one for any decision that would surprise a newcomer.
- `docker/`: Dockerfile with `WITH_*` build-arg toggles, `docker-bake.hcl` variants.
