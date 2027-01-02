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

- [uv](https://docs.astral.sh/uv/). The three scripts that connect name their one dependency,
  `snowflake-connector-python`, in their header, pinned: `record.py` and
  `milestones.py` to 5.4.0, the version `clients/python` tests with, `driver.py`
  to 4.x ([why](#put-get-typed-binds-parameters-and-grants-between-roles)).
  `uv run` installs it into a cache; nothing is installed into the repo. Without
  uv: `pip install snowflake-connector-python==5.4.0` (`"snowflake-connector-python>=4,<5"`
  for `driver.py`) and run the script with `python`.
- A Snowflake user with the role, and for `record.py` and `driver.py` the
  warehouse, that [every run on the account](#every-run-on-the-account) needs.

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
A `private_key_file` of a named connection that begins with `~` is read from the home directory; the
scripts put it in, since connector 5 doesn't.
A connection with `private_key_file` whose key is encrypted needs its
passphrase, which the connector does not ask for ("Password was not given but
private key is encrypted"). Rather than writing it into the file, set it for the
shell: `read -rs PRIVATE_KEY_PASSPHRASE && export PRIVATE_KEY_PASSPHRASE` (the
name the Snowflake CLI reads; `SNOWFLAKE_PRIVATE_KEY_FILE_PWD` works too). A
passphrase set this way goes before one written in the file.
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

## Every run on the account

This holds for `record.py`, `driver.py` and `milestones.py`. The conformance cases
are recorded in [another way](#conformance-cases).

| | `record.py` | `driver.py` | `milestones.py` |
| --- | --- | --- | --- |
| **Records** | statements and their answers | what SQL alone can't reach | several sessions, roles, waits |
| **Role** | may create a database | may create databases, and roles for the part `grants` (`ACCOUNTADMIN`) | may create databases, warehouses and roles (`ACCOUNTADMIN`) |
| **Warehouse** | the connection's | the connection's | one of its own, X-Small, never the connection's |
| **Makes** | one database | one database; two roles in the part `grants`; two more databases in the part `rest` | databases, warehouses, roles and a resource monitor |
| **Signs in again** | to clean up, if the connection is lost | for the part `session`; to clean up, if something failed | for each further session and to clean up |
| **Prints the `DROP` statements** | before it drops, and again if that fails | before it makes anything, and again if they fail | before it makes anything, and again if something is left |
| **File** | `recordings/<UTC date>-round<N>.jsonl` | `recordings/<UTC date>-driver.jsonl` | `recordings/<UTC date>-<milestone>.jsonl` |

**Names.** Everything a run makes outside its database is named
`SNOWMOCK_RECORD_<8 random hex digits>` or that and an ending. A run changes nothing
it didn't make, no setting of the account, and session parameters only in its own sessions.

**Warehouse.** For `record.py` and `driver.py` the connection names one that exists,
is **X-Small** and may be used by the user. They never create, resize or resume a
warehouse by hand. They refuse to start when the connection has none, when it is
larger than X-Small or its size can't be read (`--any-warehouse-size` overrides
both), or when it can't run one small query. That query is sent before anything is
created, and a suspended warehouse with `AUTO_RESUME` resumes for it.

**Clean-up.** What a run made is dropped at the end, also after Ctrl-C, SIGTERM, a
lost connection or an error of the script. If something is left, the last lines
printed say how to drop it, and the exit code is 2 (1 when `record.py` or
`driver.py` ended in an error of its own; the traceback then follows those lines).

- When the terminal is closed, only `milestones.py` is sure to clean up. `record.py`
  doesn't, and `driver.py` may drop nothing either
  ([#1812](https://github.com/yusukensanta/snowmock/issues/1812)).
- When the process is killed or the computer goes off, nothing is dropped. Run the
  printed statements; `record.py` has printed none before its clean-up. Without them,
  look for the names: `SHOW DATABASES LIKE 'SNOWMOCK_RECORD_%'`, and the same for
  `WAREHOUSES`, `ROLES`, `USERS`, `RESOURCE MONITORS` and `INTEGRATIONS`. After `milestones.py` do it at once: its
  warehouse [can keep running](#milestones-several-sessions-roles-waits).
- A login in the browser is asked for each time a script signs in again.

**The file.** Each line is written as soon as its answer is there, so an
interrupted run still leaves what it got. A file that exists is not
overwritten: name another one with `--out`, or, for `record.py`, pass `--force`.

**Before you commit the file,** look through it for names of the account, of
people and of other objects. Then commit it as it is and don't edit it; only
`milestones.py` can ask for a change. (`fixtures/` is for recorded driver traffic
and is not touched.)

- `record.py` replaces no names. Its cases are made so that few come up
  ([what is in the output](#what-is-in-the-output)).
- `driver.py` replaces the names it knows, and writes of credentials only the length.
  The payloads of the part `arrow` can't be read by eye and need
  [a search of their own](#arrow-results).
- `milestones.py` replaces the names it knows and lists the lines where one is
  left. [That list must be empty](#milestones-several-sessions-roles-waits).

## Recording

From the repo root:

```sh
uv run scripts/record/record.py --dry-run             # lists the cases, connects nowhere
uv run scripts/record/record.py --connection trial    # round 1
```

Round 2 is a smaller starter list for VARIANT/OBJECT/ARRAY, `FLATTEN`,
`PARSE_JSON`, transactions, Time Travel after a change, grants
(`40_grants`: privileges on the throwaway database's objects, granted to
`PUBLIC`, so no role is created), the `INFORMATION_SCHEMA` views, sequences and
identity columns. It is not part of the default run:

```sh
uv run scripts/record/record.py --connection trial --round 2
```

In its database a run has one schema per case file, with the tables and views of the cases.

Round 1 is about 2,300 statements, one round trip each, and has not been timed
against a real account yet: expect ten to twenty minutes. Most statements are
constant expressions or touch a handful of rows, so an X-Small warehouse is
idle most of the time; the whole run should cost a fraction of one credit.
Progress is printed per case.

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

It takes a few hundred statements. `--part arrow`, `--part slow`, `--part stages`, `--part session`,
`--part binds`, `--part typed-binds`, `--part staged-binds`, `--part grants` and `--part rest` record one part alone.

The answer to a `PUT` holds temporary credentials and an encryption key. Of
that answer, the script writes only strings it knows to be harmless and the
length of all others. The same goes for session parameters, except formats and
the time zones that say nothing about the account; of an error of the driver
itself, only its kind. In rows and Snowflake's own messages it replaces the
names of the account, the organization, the user, the warehouse and the user's
roles.

It uses the Python connector 4.x: from 5.0 on, a native core reads the answers
and a script can't see them. That version can't upload to snowmock, so with
`--host` the part `stages` is of no use.

### Slow statements and resent requests

The `slow` part takes about four minutes. It records every HTTP answer to a
statement that runs for longer than Snowflake holds a request, run at once and
asynchronously, and to a request
that is sent again with the same `requestId`, while it runs and after (#1257).
Of an answer only the fields in `KEPT` of `slow_requests.py` are written, with
query ids replaced, and of a URL only its path and the names of its parameters.

### The REST API

The `rest` part sends requests about databases, schemas, tables, views, stages,
tasks and warehouses (a warehouse only read) to `/api/v2` with the session token
and writes, of each answer, the status, the headers that page a list and the
fields in `KEPT` of `rest_requests.py`, with ids and the host taken out (#1214).

### Arrow results

The `arrow` part writes each answer with its `queryResultFormat`, the Arrow stream of `rowsetBase64` and the chunks as they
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

### Milestones: several sessions, roles, waits

`milestones.py` records what M4 to M7 of `docs/design.md` need (#1700). Its cases
are SQL files as above, in `cases/m4`, `cases/m5`, …, with more marks:

| Mark | Meaning |
| --- | --- |
| `--@ session=b` | run the statement in another session; without it, in the session `a` |
| `--@ background=yes` | don't wait for its end; the next statement of its session does |
| `--@ wait=5` | wait five seconds before it |
| `--@ until=90` | run it again every few seconds until it gives a row, at most 90 seconds |

```sh
uv run scripts/record/milestones.py m4 --dry-run             # lists the cases, connects nowhere
uv run scripts/record/milestones.py m4 --connection trial    # writes recordings/<UTC date>-m4.jsonl
```

| Run | Statements | Takes about | Credits, about |
| --- | --- | --- | --- |
| `m4`: standard streams, retention, isolation, locks | 560 | 10 minutes | 0.2 |
| `m5`: missing privileges, owner's rights, masking, row access, tags, `SHOW GRANTS` | 670 | 12 minutes | 0.3 |
| `m6`: tasks, warehouse states, dynamic tables, alerts | 280 | 30 minutes, 50 at most | 0.6, 1 at most |
| `m7`: table functions, query history, columns of `ACCOUNT_USAGE` | 130 | 4 minutes | 0.1 |

The times are estimates from the same statements run one by one, not from a run
of the script. The higher numbers for `m6` are for a run in which no task, alert or
refresh comes before its wait is over.

**If the process is killed or the computer goes off**, a task of `m6` that runs
every ten seconds keeps the warehouse up at about one credit an hour. So keep the
`DROP` statements that the run prints first, with its real names, and run them at
once. A resource monitor of the run (`REC_RM`) suspends `REC_WH` at 2 credits; only `ACCOUNTADMIN` can make
one, and a run without it says so and goes on. `SHOW WAREHOUSES` names it in the
row of `REC_WH`, which an account without a monitor doesn't.

The clean-up looks for the name of the run among the databases, warehouses, roles,
users, resource monitors and integrations, and drops what it finds.

Close other worksheets first: `SHOW LOCKS` and `SHOW TRANSACTIONS` list those of
all sessions of the user, with the names of their databases.

A case writes `REC_DB`, `REC_WH` and `REC_ROLE_A` for the names of the run,
`OWNER_ROLE` for the role of the connection and `THE_USER` for its user, and the
output has the same words. The names of the account and the organization, the
connection's warehouse and the user's names and e-mail address are replaced too,
query ids are numbered (`<id 3>`), and the values of columns such as
`client_ip` and `session_id` are `<hidden>`. If a name is left somewhere, or the
name of another database, role or warehouse of the account comes up, the script
lists the lines and exits with 2. **The list after `!!!` must be empty before the file is
committed**: change the lines, or leave them out. The user's first, last and display
name are looked for and not replaced, since `MAX` is a name too.
`seconds` in a line says how long the statement took.

The cases run against snowmock too (`--host 127.0.0.1 --out …`), and
`record.py --compare` reads the two files. There, `--quick` takes no wait.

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

## Conformance cases

The cases in `clients/conformance/cases/` ([ADR 0021](../../docs/adr/0021-conformance-cases.md)) are recorded with one statement that holds a procedure of its own. Any client of the **SQL API** can send it. Don't use a driver: `SELECT 0.1::FLOAT::VARCHAR` is `0.10000000000000001` in a session of the SQL API and `0.1` in a driver's, and a file made with a driver would lose those digits.

> **Not run on an account yet.** The tests use a stand-in. Start with one small case, then one with a column of each type, and look at the account after each.

1. Make a database for this alone, with a name that starts with `SNOWMOCK_`, and a role for it with these rights and no other, above all none on the account (like every role it also has what `PUBLIC` has):

   ```sql
   CREATE DATABASE SNOWMOCK_TRIAL;
   CREATE ROLE SNOWMOCK_RECORDER;
   GRANT USAGE, CREATE SCHEMA ON DATABASE SNOWMOCK_TRIAL TO ROLE SNOWMOCK_RECORDER;
   GRANT USAGE ON WAREHOUSE <an X-Small one> TO ROLE SNOWMOCK_RECORDER;
   GRANT ROLE SNOWMOCK_RECORDER TO USER <you>;
   ```

   The role owns the schemas that it makes, so it needs nothing for them. It can't drop the database.

   Your other roles must not count beside it. A `USE SECONDARY ROLES NONE` in a request of its own doesn't last until the next one, so switch them off for the user while you record, and note the old value first (`DESCRIBE USER <you>`): `ALTER USER <you> SET DEFAULT_SECONDARY_ROLES = ()`. The recorder stops when it finds a secondary role, or a calling role whose name doesn't start with `SNOWMOCK_`. It can't see what that role may do, so that is yours to keep small.

   Nothing else bounds how long a case runs and what it costs, so set a limit for the user too, after noting its old value (`SHOW PARAMETERS LIKE 'STATEMENT_TIMEOUT_IN_SECONDS' FOR USER <you>`): `ALTER USER <you> SET STATEMENT_TIMEOUT_IN_SECONDS = 600`.
2. Write the cases without answers, under a line `@recorded <time> <CURRENT_VERSION()> REC_DB.REC_SCHEMA`.
3. Print the statement for all cases of a file or for those named, send it, and save the one value that comes back as `answers.json`:

   ```sh
   python3 scripts/record/conformance.py ask clients/conformance/cases/core/joins.txt SNOWMOCK_TRIAL joins.left
   python3 scripts/record/conformance.py fill clients/conformance/cases/core/joins.txt answers.json
   ```

4. Run the runner, and read the file through before you commit it.
5. With the role `SNOWMOCK_RECORDER`, look whether a schema is left in the database (see below). Then drop the database and the role, and give your user its secondary roles and its timeout back.

What the statement does on the account (`conformance.js`):

- **Starts** only when the name of the role starts with `SNOWMOCK_` and no secondary role is on, the name of the schema is one that `ask` made and no schema has it, and the database is empty: no schema but `PUBLIC` and `INFORMATION_SCHEMA`, and no table, view, sequence, stage, function or procedure, as far as the role can see.
- **Creates** for each case a schema `SNOWMOCK_RECORD_<8 random hex digits>` in the database, and in it the tables, views and sequences of the case.
- **Checks** after that that the session is in the new schema, so that a name without a schema can't mean another one; if not, it runs no case.
- **Drops** that schema after the case, also when something fails, and no other one. The first case that fails ends the run.
- **Takes** only these statements, and refuses all others before it sends anything:
  - `SELECT` and `WITH … SELECT`; `SET` and `UNSET` of a variable; `BEGIN`, `COMMIT`, `ROLLBACK`
  - `INSERT`, `UPDATE`, `DELETE`, `MERGE` and `TRUNCATE` of `~name`
  - `CREATE`, `ALTER`, `DROP` and `UNDROP` of a table, a view or a sequence `~name`; `COMMENT ON` one of them or a column
  - `DESCRIBE TABLE` and `VIEW` of `~name`; `SHOW TABLES`, `VIEWS`, `COLUMNS`, `SEQUENCES` and `OBJECTS` in the schema or in `~name`
  - `ALTER SESSION` with one of the parameters in the list `PARAMETERS`
- **Session:** before each case and at the end it unsets the variables and parameters of its session, and sets `TIMEZONE` to `UTC`.

It doesn't take code in a string, as reading can't tell what that does: `EXECUTE IMMEDIATE`, functions and procedures. So the cases of `scripting`, those with a function and a few about missing schemas and `USE` can't be recorded again with it. Name the others to `ask`.

**When the connection drops, or the statement is cancelled or runs into a timeout,** the schema of the one case that ran can stay, with what the case made. Nothing else can. `SHOW SCHEMAS LIKE 'SNOWMOCK_RECORD%' IN DATABASE SNOWMOCK_TRIAL` shows it, and `DROP SCHEMA SNOWMOCK_TRIAL.SNOWMOCK_RECORD_…` removes it. Do both with the role `SNOWMOCK_RECORDER`, which owns it: another one may not even see it. Until then the recorder doesn't start again. Time Travel and the query history keep what they keep of every schema and statement.

The check of the statements reads their text. The empty database and the role are what protects the account.

It stops, and gives no answers at all, at an answer with the name of the user, the role, the warehouse, the account or the organization, at a value it can't read, at a type without a form, and at a parameter that the account or the user sets to another value than Snowflake's default. It doesn't know other names, so read the answers before you commit them. A message of the recorder itself can hold the name of a role, a database or a schema: don't paste it into an issue. The files say `REC_DB` and `REC_SCHEMA` for the database and the schema. While it records, the schema is the current one, which it isn't in the runner: write every name with `~`.

The tests: `node scripts/record/conformance_test.js` and `python3 scripts/record/conformance_test.py`.

A `$$` can't stand in a case. A case must not turn a `FLOAT` or a `TIMESTAMP_TZ` into text itself (`f::VARCHAR`, `'a' || f`): snowmock writes the text that a driver's session gets ([casts](../../docs/internals/casts.md)).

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
