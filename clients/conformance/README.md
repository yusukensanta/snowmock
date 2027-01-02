# Conformance cases

Statements with the answers Snowflake gave, and a runner that compares snowmock with them. [ADR 0021](../../docs/adr/0021-conformance-cases.md) has the form of the files and says when a case passes.

- `cases/<suite>/<area>.txt`: the cases. Only the suite `core` counts for the milestones.
- `failing.txt`: the cases that fail, in groups that [compatibility.md](../../docs/compatibility.md#conformance-cases-that-fail) explains.

The answers are recorded. Don't edit them by hand; [scripts/record](../../scripts/record/README.md#conformance-cases) says how to record more. `REC_DB` and `REC_SCHEMA` stand for the database and the schema of the recording.

```sh
cargo test -p snowmock-service --test it conformance
# What differs in the cases that fail:
SNOWMOCK_CONFORMANCE=print cargo test -p snowmock-service --test it conformance -- --nocapture
```
