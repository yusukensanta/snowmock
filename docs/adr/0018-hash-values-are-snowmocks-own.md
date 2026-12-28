# ADR 0018: `HASH` and `HASH_AGG` give snowmock's own values

Status: accepted (2026-12-28)

## Context

People compare two tables, or find changed rows, with `HASH` and `HASH_AGG`. Snowflake doesn't publish the algorithm behind them. Until now snowmock refused both, as other values than Snowflake's are wrong without a sign of it. But such uses only compare hashes with each other, and a refusal stops the whole statement.

## Decision

Both work, with values of snowmock's own.

- **Which values hash alike** follows Snowflake, as recorded: numbers, booleans, dates, times and timestamps are one number (a date its days, a time or a timestamp its seconds since 1970); strings and binary values are their bytes; a `VARIANT`'s number or string is as outside, and its boolean, `null` or date is not; NULL is a value; the order of the arguments counts.
- **The result** is a `NUMBER(19,0)` that holds a signed 64-bit number and is never NULL.
- **`HASH`** is the first 8 bytes, low byte first, of the SHA-256 of `snowmock:hash:1`, the number of arguments in 8 bytes, and each argument as `crates/exec/src/hash.rs` writes it.
- **`HASH_AGG`** adds up, wrapping, such a hash of each row under `snowmock:hash_agg:1`. So the order of the rows doesn't count, equal rows count each time (once with `DISTINCT`), no rows give 0, and `HASH_AGG` of one row isn't its `HASH`.

**The values never change.** Users store them in tables and compare them later. SHA-256 is a published standard, without a seed; the encoding is snowmock's own code, and tests pin a value for each type. A change to either breaks stored hashes: it needs a new ADR and is a breaking change.

## Consequences

- A hash from snowmock never equals one from Snowflake: `HASH(1)` is `-5806783875256254102` here and `-4730168494964875235` on Snowflake. A test that expects a hash it got from Snowflake fails.
- SHA-256 costs more than a hash made for speed. Nothing measured says it matters for an emulator's amounts of data.
- A new type has to be given a form before it can be hashed; until then it fails with `SNOWMOCK-0001`.
