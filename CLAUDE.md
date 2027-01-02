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
7. An issue you open has a `type:` label, an `area:` label and a label that says what happens next (`status:ready` when nothing waits), and you open one only for a wrong answer, a leak, a crash or planned work; the rules are in `CONTRIBUTING.md` ("Issues and labels"). Set `status:in-progress` on the issue you take.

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
6. Commit with Conventional Commits, scope = crate or area: `feat(storage): copy-on-write DELETE`. PR title uses the same format. Fill in the PR template checklist, and the notes for upgrading when there are any (see below).
7. Merge the PR yourself. In this repo the maintainer has given standing permission ("explicitly asked", for the merge rule in their global instructions) for Claude to branch, commit, push, open a PR and merge it without asking. This covers only PRs Claude opened. Merge only when both hold:
   - every required check is green (`gh pr checks <n> --required`), and so are the end-to-end jobs (`build`, `e2e-*`) when they ran; they are not required checks, so look at the full `gh pr checks <n>`. Never merge on red or pending.
   - a fresh-context review of the diff found nothing left to fix.

   Then run `gh pr merge <n> --squash --admin --delete-branch`. `--admin` bypasses the whole `main` ruleset, required checks included, so only the first condition keeps a red PR out of `main`. Afterwards remove the worktree and its `target/`, delete the local branch, and `git pull --ff-only` on `main`.

   Never merge release-please PRs (`chore(main): release …`) or Renovate PRs; leave those to the maintainer.

## Notes for upgrading

A release tells its users what they must know before they upgrade, in sections of their own. release-please writes them from the body of the merged PR, so a PR that does one of these says so in its body, under `## Notes for upgrading`:

| Type | Section | When |
|---|---|---|
| `security` | Security | a leak or an exposure is fixed, or is known and not fixed: say which versions, and what the user must do |
| `deletes` | Deletes Data | the version removes or rewrites something stored when it opens a data directory |
| `unreadable` | Not Readable By Older Versions | it writes data that the last release can't read: say what the old version does with it |
| `answers` | Changed Answers | a statement that ran in the last release gives another answer |
| `refused` | Statements Refused Now | a statement that ran in the last release fails: give the error code |

The block replaces the commit message for the changelog, so its first line repeats the PR title with the PR number, and each note follows after an empty line, on one line, with the scope:

```
BEGIN_COMMIT_OVERRIDE
fix(storage): a staged Parquet file has a limit on what it gives (#1177)

refused(storage): a Parquet file in a stage that gives more than 1 GiB when read (SNOWMOCK-0002). --max-staged-file-size sets the limit (#1177)
END_COMMIT_OVERRIDE
```

Write a note for the user of the last release: what they see, not what the code does. A statement that failed and now runs needs no note. A note forgotten can be added to the body of the merged PR until the release PR is merged; release-please reads it at the next push to `main`.

release-please drops notes without an error when the block is malformed, so keep to the form: the title first (with its `!` when it has one; without the title the change itself leaves the changelog and the version may not rise), every note on one line of its own with `type(scope): `, an empty line between them, and nothing else in the block. After the merge, look for the note in the release PR. Whoever merges checks that the block is there when the PR says an answer changes. Don't write the two marker lines anywhere else in a PR body.

## Where things are

- `README.md` and `README.ja.md`: the same text in English and in Japanese. Change both in the same PR, section for section; the English one leads.
- `docs/design.md`: goals, architecture, state of each milestone, order of work. Update it when one of them changes. Crate responsibilities are in each crate's `lib.rs` doc comment.
- `docs/coverage.md`: state of every command and function and the pass rate of the conformance cases, generated. After a change to the registry, the cases or `failing.txt`, run `cargo xtask registry coverage`.
- `docs/compatibility.md`: known differences from Snowflake and recorded findings, summarising the internals notes.
- `docs/adr/`: architecture decisions. Add one for any decision that would surprise a newcomer.
- `docker/`: Dockerfile with `WITH_*` build-arg toggles, `docker-bake.hcl` variants.
