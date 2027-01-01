# Answers in bulk

Recorded on 2027-01-01 on Snowflake 10.44.109 (#1700): about 18,000 expressions over
one table of three rows, and about 1,700 `CREATE` and `ALTER` statements with a word
at their end. `scripts/record/bulk/` made and recorded them. The account they came
from ends in January 2027, so they can't be recorded again.

A line is `<expression> => <answer>`:

- `["3","-","-2"] NUMBER(38,0)`: the value as text for each row, by `id`, with `-` for
  NULL, and the type that `SYSTEM$TYPEOF` gives without the way it is stored. In
  `aggregates.txt` there is one value.
- `ERR <code> <SQLSTATE> <text>`: the place of an error is cut out. An expression whose
  first row fails has no values of the others.
- In `ddl.txt`, `ok` or the error. They ran in their order, each line of one kind of
  object after the other, over `base (id INT, v VARCHAR)` and `changed`, its copy. Nine
  statements that the recording role had no privilege for are left out.

The table and the session are in `setup.sql`; `TIMEZONE` was `America/Los_Angeles`.

`tests/it/recorded_bulk.rs` runs them against snowmock and compares values, types,
codes and SQLSTATEs, not the texts of errors. `known.txt` has the number of lines of
each file that snowmock answers differently. The test fails when there are more; when
there are fewer, write the new number there. To see them:

```sh
SNOWMOCK_RECORDED=print cargo test -p snowmock-service --test it recorded_bulk -- --nocapture
```

Each difference begins with its kind:

| Kind | Snowflake | snowmock |
|---|---|---|
| `value` | a value | another value |
| `type` | a value | the same value of another type |
| `answered` | an error | a value |
| `refused` | a value | an error |
| `unsupported` | a value | a `SNOWMOCK-` code |
| `code` | an error | an error with another code or SQLSTATE |

`HASH` and `HASH_AGG` are among the `value` ones: how Snowflake computes them isn't
published. The order in an array of distinct values isn't fixed and isn't compared.
