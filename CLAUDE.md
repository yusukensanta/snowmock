# CLAUDE.md

Instructions for Claude Code working in this repository. Read this before changing anything.

## What snowmock is

A local Snowflake emulator in Rust with two purposes: let unmodified Snowflake clients (drivers, Snowflake CLI, Terraform) run without an account, and model how Snowflake works inside. It copies Snowflake's three layers:

- **Cloud services**: `catalog`, `sql`, `optimizer`, `txn`, `governance`, `telemetry`, `service`
- **Compute**: `exec` (with the SQL functions, ADR 0010), `warehouse`, `scheduler`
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
   When a change adds, removes or fixes a difference from Snowflake, update the note's **Differences** section and `docs/compatibility.md` too.
5. Run before pushing:
   - `cargo fmt --all`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
   - `cargo ci-test` (or `cargo test --workspace`)
   - `cargo xtask check-layers`
   - `cargo xtask registry check`
   - the end-to-end clients, on Linux, when the change touches the protocol, server, service or SQL behaviour: CI runs them on pull requests too, but running them first saves a push. Build with `cargo build -p snowmock-server`, then `cd clients/python && uv sync --locked && uv run pytest`, `cd clients/terraform && ./run.sh`, and `cd clients/node && npx -y pnpm@12.26.0 install --frozen-lockfile && npx -y pnpm@12.26.0 test`. Put what you ran in the PR body.
6. Commit with Conventional Commits, scope = crate or area: `feat(storage): copy-on-write DELETE`. PR title uses the same format. Fill in the PR template checklist.
7. Merge the PR yourself. In this repo the maintainer has given standing permission ("explicitly asked", for the merge rule in their global instructions) for Claude to branch, commit, push, open a PR and merge it without asking. This covers only PRs Claude opened. Merge only when both hold:
   - every required check is green (`gh pr checks <n> --required`), and so are the end-to-end jobs (`build`, `e2e-*`) when they ran; they are not required checks, so look at the full `gh pr checks <n>`. Never merge on red or pending.
   - a fresh-context review of the diff found nothing left to fix.

   Then run `gh pr merge <n> --squash --admin --delete-branch`. `--admin` bypasses the whole `main` ruleset, required checks included, so only the first condition keeps a red PR out of `main`. Afterwards remove the worktree and its `target/`, delete the local branch, and `git pull --ff-only` on `main`.

   Never merge release-please PRs (`chore(main): release …`) or Renovate PRs; leave those to the maintainer.

## Where things are

- `README.md` and `README.ja.md`: the same text in English and in Japanese. Change both in the same PR, section for section; the English one leads.
- `docs/design.md`: goals, architecture, state of each milestone, order of work. Update it when one of them changes. Crate responsibilities are in each crate's `lib.rs` doc comment.
- `docs/coverage.md`: state of every command and function, generated from the registry. After a registry change, run `cargo xtask registry coverage`.
- `docs/compatibility.md`: known differences from Snowflake and recorded findings, summarising the internals notes.
- `docs/adr/`: architecture decisions. Add one for any decision that would surprise a newcomer.
- `docker/`: Dockerfile with `WITH_*` build-arg toggles, `docker-bake.hcl` variants.
