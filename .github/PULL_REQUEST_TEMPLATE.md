## What and why

Closes #

## Notes for upgrading

<!-- Keep this section only when the change makes an answer differ from the last release, refuses a statement that ran, deletes stored data, writes data an older version can't read, or fixes a leak. The form of the block is in CLAUDE.md, "Notes for upgrading". Delete the section otherwise. -->

## Definition of done

- [ ] Registry entry updated to the new level (or not applicable)
- [ ] Tests at the right layer (snapshot, model, engine or client)
- [ ] Conformance cases added when claiming L3
- [ ] Internals note added or updated for L2 and above
- [ ] Error codes match Snowflake's for every new failure path
- [ ] Notes for upgrading written, or nothing a user of the last release would notice
- [ ] `cargo xtask check-layers`, `cargo ci-test` and `cargo xtask registry check` pass locally
