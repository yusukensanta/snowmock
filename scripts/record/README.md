# record

Runs a fixed list of SQL statements against a real Snowflake account and writes
down what came back: column names and types, rows, row counts, or the error
code, SQLSTATE and message. The output file is the ground truth that the next
snowmock features are built and checked against (UPDATE, DELETE, MERGE,
TRUNCATE, views, CTAS, `CREATE TABLE … LIKE`, `INSERT OVERWRITE`, a set of
common functions, `SAMPLE`, and the errors of `AT`/`BEFORE`).

The same statements run against a local snowmock, and `--compare` prints where
the two answers differ.

## What it needs

- [uv](https://docs.astral.sh/uv/). `record.py` names its one dependency,
  `snowflake-connector-python`, in its header, pinned to the version
  `clients/python` tests with, and `uv run` installs it into a cache. Nothing
  is installed into the repo. Without uv: `pip install
  snowflake-connector-python==5.4.0` and run the script with `python`.
- A Snowflake user who may create a database, and an existing **X-Small**
  warehouse that the user may use. The script never creates, resizes or resumes
  a warehouse by hand; it refuses to start when the connection has no warehouse,
  when the warehouse is larger than X-Small or its size can't be read
  (`--any-warehouse-size` overrides both), or when the warehouse can't run one
  small query. That query is sent before anything is created, and a suspended
  warehouse with `AUTO_RESUME` resumes for it.

## Pointing it at the account

Credentials are read by the connector, never from the command line, and are
never written to the output.

The way that leaves nothing in the shell history is the connector's own
`connections.toml`. Create it with an editor, not with `echo`:

```sh
mkdir -p ~/.snowflake && chmod 700 ~/.snowflake
${EDITOR:-vi} ~/.snowflake/connections.toml
chmod 600 ~/.snowflake/connections.toml
```

```toml
[trial]
account = "ORGNAME-ACCOUNTNAME"
user = "YOUR_USER"
warehouse = "COMPUTE_WH"   # must exist and be X-Small
role = "ACCOUNTADMIN"      # or any role that may create a database
# One of:
authenticator = "PROGRAMMATIC_ACCESS_TOKEN"
token = "..."              # a programmatic access token made in Snowsight
# password = "..."         # a plain password, where the account still allows one
# authenticator = "externalbrowser"   # sign in through the browser, no secret in the file
```

The file is outside the repo (set `SNOWFLAKE_HOME` to keep it somewhere else).
Pick the connection with `--connection trial`, or set
`SNOWFLAKE_DEFAULT_CONNECTION_NAME=trial`.

Without a `connections.toml`, the script reads `SNOWFLAKE_ACCOUNT`,
`SNOWFLAKE_USER`, `SNOWFLAKE_WAREHOUSE`, `SNOWFLAKE_ROLE`, and one of
`SNOWFLAKE_PASSWORD`, `SNOWFLAKE_TOKEN` (with
`SNOWFLAKE_AUTHENTICATOR=PROGRAMMATIC_ACCESS_TOKEN`) or
`SNOWFLAKE_PRIVATE_KEY_FILE` (with `SNOWFLAKE_AUTHENTICATOR=SNOWFLAKE_JWT`, and
`SNOWFLAKE_PRIVATE_KEY_FILE_PWD` for an encrypted key). To set a secret without
it reaching the history:

```sh
read -rs SNOWFLAKE_TOKEN && export SNOWFLAKE_TOKEN
```

## Recording

From the repo root:

```sh
uv run scripts/record/record.py --dry-run             # lists the cases, connects nowhere
uv run scripts/record/record.py --connection trial    # round 1
```

That writes `recordings/<UTC date>-round1.jsonl`. Commit that file as it is;
don't edit it. (`fixtures/` is for recorded driver traffic and is not touched.)
A second run on the same day needs `--force` or `--out`.

Round 2 is a smaller starter list for VARIANT/OBJECT/ARRAY, `FLATTEN`,
`PARSE_JSON`, transactions, Time Travel after a change, grants
(`40_grants`: privileges on the throwaway database's objects, granted to
`PUBLIC`, so no role is created), the `INFORMATION_SCHEMA` views, sequences and
identity columns. It is not part of the default run:

```sh
uv run scripts/record/record.py --connection trial --round 2
```

What a run does to the account:

- creates one database, `SNOWMOCK_RECORD_<8 random hex digits>`, and inside it
  one schema per case file and the tables and views of the cases;
- changes session parameters of its own session only;
- drops the database at the end, also after Ctrl-C, a lost connection (it
  reconnects to drop) or a crash of the script. The `DROP DATABASE` statement
  is printed before the drop starts, so it is on the screen even if the drop is
  interrupted too. If the drop fails, the last lines printed give it again, and
  the exit code is 2.

Nothing else is created, and no account-level setting is changed.

Round 1 is about 2,300 statements, one round trip each, and has not been timed
against a real account yet: expect ten to twenty minutes. Most statements are
constant expressions or touch a handful of rows, so an X-Small warehouse is
idle most of the time; the whole run should cost a fraction of one credit.
Progress is printed per case. Each line is written to the file as soon as the
statement returns, so an interrupted run still leaves what it got.

`--only GLOB` (repeatable) runs the cases whose id or file stem matches, e.g.
`--only 12_merge` or `--only 'dateadd.*'`. Later cases in a file sometimes read
tables that an earlier case made, so a whole file is the safe unit.

### `PUT`, `GET`, typed binds, parameters and grants between roles

`record.py` sends SQL only. `driver.py` records what that can't reach (#407):
the answers to `PUT` and `GET`, for which a driver has to move files, values
bound as `VARIANT`, `OBJECT`, `ARRAY`, `DATE`, `TIME`, `BINARY`, a timestamp or
an untyped NULL, whose type is in the driver's request,
the session parameters in the server's answers, and grants that need roles of
their own.

```sh
uv run scripts/record/driver.py --connection trial
```

It takes a few hundred statements and writes
`recordings/<UTC date>-driver.jsonl`. It creates one database and two roles
with a random `SNOWMOCK_RECORD_…` name and drops them at the end, also after
Ctrl-C, SIGTERM or a lost connection. The statements that do so are printed
first, and again if they fail. The role of the connection must be allowed to
create roles and databases (`ACCOUNTADMIN`), and the warehouse is checked as
`record.py` does. `--part arrow`, `--part slow`, `--part stages`, `--part session`,
`--part binds`, `--part typed-binds`, `--part staged-binds`, `--part rest` and `--part grants` record one part alone; only the last creates
roles, and only `rest` a second database. The part `session` connects a second time, so a login in the browser is
asked for twice.

The answer to a `PUT` holds temporary credentials and an encryption key. Of
that answer, the script writes only strings it knows to be harmless and the
length of all others. The same goes for session parameters, except formats and
the time zones that say nothing about the account; of an error of the driver
itself, only its kind. In rows and Snowflake's own messages it replaces the
names of the account, the organization, the user, the warehouse and the user's
roles. Look through the file before you commit it all the same.

It uses the Python connector 4.x: from 5.0 on, a native core reads the answers
and a script can't see them. That version can't upload to snowmock, so with
`--host` the part `stages` is of no use.

### Slow statements and resent requests

The `slow` part (`--part slow` runs it alone, in about four minutes, with no
role) records every HTTP answer to a statement that runs for longer than
Snowflake holds a request, run at once and asynchronously, and to a request
that is sent again with the same `requestId`, while it runs and after (#1257).
Of an answer only the fields in `KEPT` of `slow_requests.py` are written, with
query ids replaced, and of a URL only its path and the names of its parameters.

### The REST API

The `rest` part (`--part rest` runs it alone, in about two minutes) sends about
150 requests to `/api/v2`, as the package `snowflake.core` and `snow object
create` do, with the session token of the connection (#1214): databases,
schemas, tables, views and stages are listed, read, made, altered and dropped,
also in ways that fail, and one table is made by a query of 60 seconds. It
writes the status, the names of the headers and the answer of each request, and
goes on when one gets no answer. After 15 minutes it leaves out the rest.

It makes a second database, `SNOWMOCK_RECORD_…_REST`, dropped at the end too. Of
the account's own objects it writes nothing: databases are listed with a filter
for the names of the run, tables of the account only counted, and a warehouse and a
role asked for under a name that isn't there. The text of a field or header
that `SHOWN` and `HEADERS` of `rest_requests.py` don't name is written as its
length. A message is free text: the known names, hosts, e-mail and IP addresses
are replaced in it, but **read the messages that the script prints at the end of
the part before you commit the file**.

snowmock serves only a part of the API
([REST API](../../docs/internals/rest-api.md)), so with `--host` many answers are errors.

### Arrow results

The `arrow` part (`--part arrow` runs it alone) writes each answer with its
`queryResultFormat`, the Arrow stream of `rowsetBase64` and the chunks as they
were downloaded, in base64: a column of each type, an empty and a large result,
and one statement of each kind (#880). It takes the Python connector's login
only. A JDBC or Go login can't be recorded by these scripts.

Before committing the output, check it. The payloads can't be read by eye:

- When the part ends, the script prints how many payloads were withheld for
  holding an account, organization, user, warehouse or role name, and how many
  chunk downloads failed. Both should be 0. A withheld payload is in
  `~/snowmock-withheld-<time>.jsonl`: look at it, and do not commit it.
- Decode the payloads and search them again for your names, also for any that
  the script doesn't know (a full name, an e-mail address):

  ```sh
  python3 - recordings/<file>.jsonl <<'EOF'
  import base64, gzip, json, sys
  for line in open(sys.argv[1], encoding="utf-8"):
      entry = json.loads(line)
      for p in [entry.get("rowsetBase64"), *[c.get("payload") for c in entry.get("chunks", [])]]:
          if p and not p.startswith("<"):
              raw = base64.b64decode(p)
              raw = gzip.decompress(raw) if raw[:2] == b"\x1f\x8b" else raw
              if b"yourname" in raw.lower():
                  print("found in", entry["sql"])
  EOF
  ```

- No line holds a URL, a `qrmk` or the value of a chunk header.

### What is in the output

One JSON object per line.

- The first line (`"kind": "meta"`) has the target, the round, the start time,
  `CURRENT_VERSION()`, the warehouse size, the name of the throwaway database,
  and the connector and Python versions.
- One line per statement (`"kind": "statement"`) with `id`
  (`<case id>#<statement number>`, and `.<column number>` when a SELECT was
  split, see below), `case`, `file`, `sql`, and either
  - `result`: `columns` (name, type, precision, scale, internal_size,
    display_size, nullable), `rows`, `rowcount`, and `reprs`, or
  - `error`: `errno`, `sqlstate`, `message`, `class`.
- The last line (`"kind": "summary"`) has the counts and `dropped_database`:
  `true` when the `DROP DATABASE` statement succeeded, `false` when it didn't,
  `null` when the run ended before `CREATE DATABASE` was sent. Lines with `"kind": "runner"` appear only when a statement of
  the runner itself failed (creating a schema, resetting the session).

Values in `rows` are text: strings as they are, numbers in plain decimal form,
dates and timestamps in ISO form, binary as hex, booleans as `true`/`false`,
NULL as `null`. `reprs` has the Python `repr` of every value that is not a
string, in the same positions. The connector hands over timestamps as Python
`datetime`, which stops at microseconds; cases that care about nanoseconds
print them with `TO_VARCHAR`.

Not in the output: the account, the user, passwords or tokens. A few `SHOW`
statements return the name of the owning role, and error messages name the
throwaway database. The query id the driver adds to every error is left out,
but the Time Travel cases pass query ids of their own statements, and an error
message can quote one.

An error is a recorded answer like any other; many cases exist to get one. The
run never stops at a failing statement.

## Running the same cases against snowmock

Start snowmock (`cargo run -p snowmock-server`, or the Docker image), then:

```sh
uv run scripts/record/record.py --host 127.0.0.1 --port 8080 --out /tmp/snowmock-round1.jsonl
uv run scripts/record/record.py --compare recordings/<date>-round1.jsonl /tmp/snowmock-round1.jsonl
```

`--host` switches to the connection the Python end-to-end tests use (account
`snowmock`, user `tester`, any password, `--protocol http` by default). No
Snowflake credentials are read in this mode, and `--out` is required so that a
snowmock answer never lands in `recordings/`.

`--compare` prints each statement whose outcome differs, with both sides, and
exits 1 if there is any. An id whose `sql` is not the same in the two files is
reported as "different SQL under the same id" and its outcomes are not
compared: one of the files was recorded from other case files. It leaves out
what can't be equal:

- the name of the throwaway database, and anything shaped like a UUID (query
  ids, `UUID_STRING()`), are masked;
- columns that hold the time something happened (`created_on` and the like)
  are masked in the output of `SHOW` and `DESCRIBE` statements;
- for statements marked `--@ volatile` only the columns and the number of rows
  are compared;
- rows of statements marked `--@ unordered` are compared sorted.

`--ignore message` compares errors by code and SQLSTATE only, which is the
useful view while snowmock's message texts still differ. `--ignore` also takes
`errno`, `sqlstate`, `rowcount` and the column fields (`nullable`,
`internal_size`, …), separated by commas or repeated.

## Case files

`cases/round1/*.sql` and `cases/round2/*.sql`, one file per area, run in file
name order. Each file gets its own schema (`10_delete.sql` runs in `S_DELETE`),
and every case starts with that schema in use, `TIMEZONE = 'UTC'`, and any
session parameter an earlier case set put back.

```sql
-- case: delete.null_in_where
-- What the case is about, in our own words.
CREATE OR REPLACE TABLE d2 (id INT, v VARCHAR);
DELETE FROM d2 WHERE v <> 'a';
--@ volatile
SELECT CURRENT_TIMESTAMP();
```

- `-- case: <id>` starts a case. Ids are lower-case words joined by dots and
  must be unique in a round. Statements are numbered within their case, so add
  new statements at the end of a case, or add a new case, to keep the ids of
  recorded statements stable.
- Every statement of a case is recorded, setup included.
- A `SELECT` that is nothing but a list of expressions (no `FROM`, `WHERE`, …)
  is run one expression at a time. One expression that fails then doesn't hide
  the answers of its neighbours. `--@ together` before the statement keeps it
  whole. A list whose items refer to each other's aliases (`SELECT 1 AS a,
  a + 1`) needs `--@ together`, because each item is run alone.
- `--@ volatile` marks a statement whose values depend on the time or on
  chance; `--@ unordered` one whose row order is not fixed.
- `{{DB}}` in a statement stands for the throwaway database.
- Describe the behaviour under test in your own words. Don't paste text from
  Snowflake's documentation (CLAUDE.md, hard rule 5).

Round 1 areas:

| File | Area |
| --- | --- |
| `00_session` | version, session parameters in force |
| `10_delete` | DELETE: NULL in WHERE, subqueries, USING, counts, errors |
| `11_update` | UPDATE: counts, casts and overflow on assignment, NOT NULL, FROM with one and several matches |
| `12_merge` | MERGE: result columns, conditions, duplicate source rows with the nondeterminism parameter on and off |
| `13_truncate` | TRUNCATE, and the status text of DDL |
| `14_insert` | INSERT counts, INSERT OVERWRITE |
| `20_ctas` | CTAS: column types of expressions, column lists, conflicts |
| `21_create_like` | CREATE TABLE … LIKE |
| `22_views` | views over changed and dropped tables, column lists, name resolution, writes |
| `30_dateadd`, `31_datediff` | DATEADD, DATEDIFF, LAST_DAY: every part, month ends, leap years, summer time |
| `32_to_number` | TO_NUMBER, TO_DECIMAL, TRY_TO_NUMBER |
| `33_to_char` | TO_VARCHAR / TO_CHAR with number and date formats |
| `34_to_date` | TO_DATE, TO_TIMESTAMP, TO_TIME with and without formats |
| `35_null_functions` | ZEROIFNULL, NVL and relatives |
| `36_aggregates` | LISTAGG, COUNT_IF, ARRAY_AGG |
| `37_strings` | SPLIT, HASH, MD5, UUID_STRING, STARTSWITH, ENDSWITH, CONTAINS |
| `40_sample` | SAMPLE / TABLESAMPLE |
| `41_time_travel` | AT / BEFORE on a fresh table |
