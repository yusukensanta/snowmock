# ADR 0021: Conformance cases are text files with Snowflake's answers

Status: proposed (2027-01-01)

## Context

M3 is done when 60% of the core conformance cases pass, and there are no cases and no runner (#1701). The trial account the answers come from ends about 2027-01-12. After that a case can't be recorded again, so the file has to hold everything a later comparison may need.

The repository has two forms of recorded answers:

- `crates/service/tests/recorded/*.txt`: a script of statements with the rows as JSON. It is easy to read and to review. It holds no types, loses one of two columns with the same name, and writes numbers without their scale. Where snowmock differs, its answer stands in the same file and the test passes, so the files can't give a pass rate.
- `recordings/*.jsonl` from `scripts/record/`: complete, with one long line per statement. It needs a connection of the maintainer's, and nobody can review a change to it.

## Decision

**A case file** is `clients/conformance/cases/<suite>/<area>.txt`. It keeps the script form of `recorded/` and gives the whole answer:

```
# What the file is about, and when it was recorded.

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
| `== <area>.<name>` | starts a case; the id is unique in all suites, and `<area>` is the file's name |
| `+ <statement>` | setup: it has to succeed, and its answer isn't kept |
| `> <statement>` | a statement whose answer is compared |
| two spaces | the next line of the statement above |
| `columns <JSON>` | the result's columns: name, type as `DESCRIBE` writes it, whether it can be NULL |
| `row <JSON>` | one row: each value as text, or `null` |
| `error <JSON>` | code without leading zeros, SQLSTATE, message |
| `@unordered` | before a statement: the order of its rows isn't fixed |
| `@any <column>` | before a statement: the values of this column aren't compared, such as `created_on` |
| `@session <name>` | before a statement, setup included: it runs in this session of the case. Without it, statements run in the first one |

`~` stands for the schema of the recording with its dot. A case makes what it needs, and no case depends on another one.

**A value is text** in one fixed form that no session parameter changes:

| Type | Text |
|---|---|
| `NUMBER` | with all digits of its scale |
| `FLOAT` | 17 digits; compared as a number, and equal when 14 digits agree |
| `BOOLEAN` | `true`, `false` |
| `DATE`, `TIME`, `TIMESTAMP_*` | ISO form with nine digits of a second, and the offset where the type has one; the session's `TIMEZONE` is `UTC` |
| `BINARY` | hexadecimal |
| `VARIANT`, `OBJECT`, `ARRAY` | compact JSON, as `TO_JSON` gives it; so the string `1` and the number 1 differ |

**A case passes** when every `>` statement gives the recorded answer: the names and types of the columns and the rows, or the code and the SQLSTATE of the error. The text of an error is kept and isn't compared, since a different text is a known difference and not a wrong answer. Whether a column can be NULL is compared and reported on its own, and fails no case.

**Files hold Snowflake's answers only.** The cases that fail are in `clients/conformance/failing.txt`, under the explanation of each, which stands in `docs/compatibility.md`. The runner fails when a case fails that isn't listed, and when a listed one passes. So the list can't go stale, and the pass rate follows from the files without running anything.

**Suites.** `core` holds what somebody who uses a driver writes first, and only `core` counts for M3 and v1.0. Recordings for later milestones (#1700) go into suites of their own (`time_travel`, `streams`, `tasks`, …) in the same form. They are replayed in the same way and counted apart.

**The runner** is a test of `snowmock-service` and runs without a network, each case in a fresh service. `cargo xtask registry coverage` writes the pass rate of each area into `docs/coverage.md`.

**Recording** is a stored procedure, which `scripts/record/` holds. It takes the text of a case file without answers and gives all answers in one call. It is the one place that knows how a value becomes text. It replaces the schema's name with `~` and cuts the sentence of an error that names a role.

`crates/service/tests/recorded/` stays as it is. Those files pin details, error texts included, that a pass rate shouldn't weigh.

## Alternatives

- **Add types to `recorded/`.** Every file there would have to be recorded again before the trial ends, and its differences are part of the file.
- **JSON Lines or YAML.** Both need escapes in the SQL, which is the part that a reviewer reads.
- **Compare through a driver.** That checks the protocol too, which the end-to-end suites do already. It is slower, and each driver turns values into types of its own language, which hides the scale and the type.
- **Compare the error texts.** Most would fail for a word, and the rate would say little about answers.

## Consequences

- A case costs a few lines and needs no code.
- The answers of a case can be recorded in any order and by several sessions, as long as each uses the same procedure.
- The form doesn't say how long a statement waits. A case about lock waits needs an addition to this table.
- After the trial, cases can be split or removed, and no new answer can be added.
