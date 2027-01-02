# ADR 0021: Conformance cases are text files with Snowflake's answers

Status: accepted (2027-01-02)

## Context

M3 is done when 60% of the core conformance cases pass, and there are no cases and no runner (#1701). The trial account the answers come from ends about 2027-01-12. After that a case can't be recorded again, so the file has to hold everything a later comparison may need.

The repository has recorded answers already, mainly in two forms:

- `crates/service/tests/recorded/*.txt`: a script of statements with the rows as JSON. It is easy to read and to review. It holds no types, loses the order of the columns, and writes numbers without their scale. Where snowmock differs, its answer stands in the same file and the test passes, so the files can't give a pass rate.
- `recordings/*.jsonl` from `scripts/record/`: complete, with one long line per statement. It needs a connection of the maintainer's, and nobody can review a change to it.

## Decision

**A case file** is `clients/conformance/cases/<suite>/<area>.txt`. It keeps the script form of `recorded/` and gives the whole answer:

```
# What the file is about.
@recorded 2027-01-01T18:00:00Z 10.44.109 REC_DB.REC_SCHEMA

== joins.left_outer
+ CREATE OR REPLACE TABLE ~l (id INT, v VARCHAR(10))
+ INSERT INTO ~l VALUES (1, 'a'), (2, NULL)
> SELECT id, v
  FROM ~l ORDER BY id
columns [["ID","NUMBER(38,0)",true],["V","VARCHAR(10)",true]]
row ["1","a"]
row ["2",null]
> SELECT nope FROM ~l
error ["904","42000","SQL compilation error: error line 1 at position 7\ninvalid identifier 'NOPE'"]
```

| Line | Meaning |
|---|---|
| `# ` | a comment, before the first case or between two cases |
| `@recorded <time> <version> <database>.<schema>` | once, before the first case: when and where the answers were given, by which version of Snowflake. The runner starts its clock at this time and makes this schema |
| `== <area>.<name>` | starts a case; the id is unique in all suites, and `<area>` is the file's name |
| `+ <statement>` | setup: it has to succeed, and its answer isn't kept. A case whose setup fails in snowmock fails |
| `> <statement>` | a statement whose answer is compared |
| two spaces | the next line of the statement above; an empty line of a statement is two spaces |
| an empty line | nothing; it ends a statement |
| `columns <JSON>` | the result's columns: name, type as `DESCRIBE` writes it, whether it can be NULL |
| `row <JSON>` | one row: each value as text, or `null` |
| `error <JSON>` | code without leading zeros, SQLSTATE, message |
| `@unordered` | before a statement: the order of its rows isn't fixed |
| `@any <JSON>` | before a statement: the values of the columns with these names aren't compared, such as `["created_on","schema_name"]` |
| `@session <name>` | before a statement, setup included: it runs in this session of the case. Without it, statements run in the first one |

`~` stands for `<database>.<schema>.` of the header, in statements and in answers. The header has the placeholders `REC_DB.REC_SCHEMA` and not the real names, which a position in the text of an error still counts. `~` has no escape: a case with a real one can't be written. The schema isn't the current one, so a case qualifies its names. A database or schema name alone, as `SHOW` gives it, goes under `@any`. A session parameter that a case needs is set in its setup; all others have Snowflake's default, except `TIMEZONE`, which is `UTC`.

A case makes what it needs, and no case depends on another one. The recorder drops what a case made and sets the session back before the next one runs, and each recording session has a schema of its own.

**A value is text** in one fixed form, which session parameters don't change except inside JSON (below):

| Type | Text | Example |
|---|---|---|
| `NUMBER` | with all digits of its scale | `1.50` |
| `FLOAT` | as a cast to `VARCHAR` gives it, up to 17 digits | `0.30000000000000004`, `1.0000000000000001e+300`, `NaN`, `inf`, `-inf` |
| `VARCHAR` | as it is | `it's` |
| `BOOLEAN` | | `true`, `false` |
| `DATE` | | `2024-02-29` |
| `TIME` | nine digits of a second | `01:02:03.000000000` |
| `TIMESTAMP_NTZ` | nine digits of a second | `2024-01-02 03:04:05.678000000` |
| `TIMESTAMP_TZ`, `TIMESTAMP_LTZ` | the same, and the offset after a space; `TIMESTAMP_LTZ` in the session's time zone | `2024-01-02 03:04:05.000000000 +0530`, and `Z` for an offset of zero |
| `BINARY` | hexadecimal, upper case | `ABCD` |
| `VARIANT`, `OBJECT`, `ARRAY` | `TO_JSON` of it | `{"a":[1,2]}`; the string `1` is `"1"`, and a missing element is `undefined` |

The recorder refuses a column of any other type. Two floats are equal when they differ by at most 1e-14 of the larger one.

The JSON of a semi-structured value doesn't tell a date in it from a string, and writes it in the session's output format. A case about such a value selects its `TYPEOF` too.

**A case passes** when every `>` statement gives the recorded answer: the names and types of the columns and the rows, or the code and the SQLSTATE of the error. The text of an error is kept and isn't compared, since a different text is a known difference and not a wrong answer. Whether a column can be NULL is compared and reported on its own, and fails no case.

**Files hold Snowflake's answers only.** The cases that fail are in `clients/conformance/failing.txt`, each group under a short name:

```
== sum-of-text
aggregates.sum_types
```

The section "Conformance cases that fail" in `docs/compatibility.md` has an entry `**sum-of-text**` that explains the group, and `cargo xtask registry check` looks for it. The runner fails when a case fails that isn't listed, and when a listed one passes. So the list can't go stale, and the pass rate follows from the files without running anything.

**Suites.** `core` holds what somebody who uses a driver writes first, and only `core` counts for M3 and v1.0. Recordings for later milestones (#1700) go into suites of their own (`time_travel`, `streams`, `tasks`, …) in the same form. They are replayed in the same way and counted apart.

**The runner** is a test of `snowmock-service` and runs without a network, each case in a fresh service. `cargo xtask registry coverage` writes the pass rate of each area into `docs/coverage.md`. This and the recording procedure come in pull requests after the one of the runner (#1701).

**Recording** is a stored procedure, which `scripts/record/` holds. It takes the text of a case file without answers and gives all answers in one call. It runs with the caller's rights, since it sets session parameters. It replaces the schema's name with `~` and cuts the sentence of an error that names a role.

A procedure has one session, and a transaction begun in it ends in it. So a case with `@session`, or one that turns `AUTOCOMMIT` off, needs a script with a connection for each session (#1700). That script writes the same form, and turns values into text with the same expressions.

`crates/service/tests/recorded/` stays as it is. Those files pin details, error texts included, that a pass rate shouldn't weigh.

## Alternatives

- **Add types to `recorded/`.** Every file there would have to be recorded again before the trial ends, and its differences are part of the file.
- **JSON Lines or YAML.** Both need escapes in the SQL, which is the part that a reviewer reads.
- **Compare through a driver.** That checks the protocol too, which the end-to-end suites do already. It is slower, and each driver turns values into types of its own language, which hides the scale and the type.
- **Compare the error texts.** Most would fail for a word, and the rate would say little about answers.

## Consequences

- A case costs a few lines and needs no code.
- Several people can record at the same time, each in a schema of their own.
- The form doesn't say how long a statement waits. A case about lock waits needs an addition to this table.
- After the trial, cases can be split or removed, and no new answer can be added.
