# Answers in bulk

Recorded on 2027-01-01 on Snowflake 10.44.109 (#1700): 18,240 expressions over
one table of three rows, and 1,687 `CREATE` and `ALTER` statements with a word
at their end. `scripts/record/bulk/` made and recorded them. The account they came
from ends in January 2027, so they can't be recorded again.

A line is `<expression> => <answer>`:

- `["3",null,"-2"] NUMBER(38,0)`: the value as text for each row, by `id`, and the type that
  `SYSTEM$TYPEOF` gives without the way it is stored. In `aggregates.txt` there is one
  value. The text is a cast to `VARCHAR`, but for these, which such a cast cuts:
  - `TIME` and timestamps with nine digits of a second, and the offset of `TIMESTAMP_LTZ`
    and `TIMESTAMP_TZ`;
  - a `VARIANT` as its `TYPEOF` and its `TO_JSON`: `INTEGER 12`, `VARCHAR "12"`, and
    `NULL_VALUE null` for a JSON null, where SQL's NULL is `null`.
- `ERR <code> <SQLSTATE> <text>`: the place of an error is cut out. An expression that
  fails for any row has only the error.
- In `ddl.txt`, `ok` or the error. They ran in their order, each line of one kind of
  object after the other, over `base (id INT, v VARCHAR)` and `changed`, its copy. Nine
  statements that the recording role had no privilege for are left out.

The table and the session are in `setup.sql`; `TIMEZONE` was `America/Los_Angeles`.

`tests/it/recorded_bulk.rs` runs them against snowmock and compares values, types,
codes and SQLSTATEs, not the texts of errors. `known/<file>.txt` has the
number of lines of a file that snowmock answers differently, and the test fails at any
other number.
After a fix, look at the list before and after, and write the new number there when no
new line is in it: the number alone doesn't tell one mistake from another. To see them:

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

A `FLOAT` is compared loosely, because of how it was recorded: in a session of the SQL API,
which writes 17 digits (`0.33333333333333331`). A driver's session writes 10 to 15, and so
does snowmock (`0.3333333333`; [casts](../../../../docs/internals/casts.md), #394). The test
takes the recorded number, or that number rounded to a driver's digits, each to 1e-14 of its
size. So a mistake behind a driver's last digit isn't seen where snowmock writes the short
form, and from 1e5 on, where a driver gets 15 digits, one in the last digit isn't either.
`NaN`, infinities, and numbers in columns of other types have to be the same text.

`HASH` and `HASH_AGG` are among the `value` ones: how Snowflake computes them isn't
published. Not compared are the order in an array of distinct values, and the value of
`ANY_VALUE`, `MODE` (each value is there once) and `LISTAGG(DISTINCT …)`, which may be
any. `VARCHAR` and `VARCHAR(134217728)`, the greatest length, count as one type. Seventeen
aggregates that Snowflake answered with an internal error (`603`) are left out.
