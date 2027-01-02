#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# # Pinned to the version clients/python tests snowmock with, so that a
# # recording and a snowmock run go through the same driver.
# dependencies = ["snowflake-connector-python==5.4.0"]
# ///
"""Runs the SQL cases in cases/ and writes what the server answered, one JSON line per statement.

Run it against a real Snowflake account to get the ground truth, and against a
local snowmock (--host) to get something to compare with (--compare).
See README.md in this directory.
"""

from __future__ import annotations

import argparse
import datetime as dt
import decimal
import fnmatch
import json
import os
import platform
import re
import secrets
import signal
import sys
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
CASES = HERE / "cases"
FORMAT_VERSION = 1
# Rows kept per statement. No case comes near it; it only bounds a mistake.
MAX_ROWS = 2000
DB_PLACEHOLDER = "{{DB}}"
# This many statements in a row failing without an SQL error end the run.
LOST_LIMIT = 20


# --------------------------------------------------------------------------
# Case files
# --------------------------------------------------------------------------


@dataclass
class Statement:
    sql: str
    line: int
    # Values depend on the moment or on chance; only the shape is compared.
    volatile: bool = False
    # The statement has no ORDER BY that fixes the order; rows are compared sorted.
    unordered: bool = False
    # Place in the case: "03", or "03.02" for the second column of a split SELECT.
    number: str = ""
    # `name=value` marks, which only milestones.py knows.
    options: dict[str, str] = field(default_factory=dict)


@dataclass
class Case:
    id: str
    file: str
    line: int
    statements: list[Statement] = field(default_factory=list)
    # Statements as written in the file, before a SELECT list is split.
    count: int = 0


class CaseFileError(Exception):
    pass


CASE_ID = re.compile(r"^[a-z0-9_]+(\.[a-z0-9_]+)+$")
FLAGS = {"volatile", "unordered", "together"}
# A SELECT with one of these outside parentheses is more than a list of expressions.
CLAUSE_WORDS = {
    "FROM", "WHERE", "GROUP", "HAVING", "QUALIFY", "ORDER", "LIMIT", "FETCH", "OFFSET",
    "UNION", "INTERSECT", "EXCEPT", "MINUS", "INTO", "DISTINCT", "ALL", "TOP",
}  # fmt: skip
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_$]*")


def split_select_list(sql: str) -> list[str]:
    """The expressions of a SELECT that has no FROM or other clause; [] for anything else.

    Such a SELECT is run one expression at a time, so that one expression that
    fails doesn't hide what the others return.
    """
    m = re.match(r"SELECT\b", sql, re.I)
    if not m:
        return []
    items: list[str] = []
    depth, i, start, n = 0, m.end(), m.end(), len(sql)
    while i < n:
        ch = sql[i]
        if ch in "'\"":
            i += 1
            while i < n and sql[i] != ch:
                i += 2 if ch == "'" and sql[i] == "\\" else 1
            i += 1
        elif sql.startswith("--", i):
            end = sql.find("\n", i)
            i = n if end == -1 else end
        elif sql.startswith("/*", i) or sql.startswith("$$", i):
            return []
        elif ch in "([{":
            depth += 1
            i += 1
        elif ch in ")]}":
            depth -= 1
            i += 1
        elif ch == "," and depth == 0:
            items.append(sql[start:i].strip())
            i += 1
            start = i
        elif ch.isalpha() or ch == "_":
            word = WORD.match(sql, i)
            if depth == 0 and word.group().upper() in CLAUSE_WORDS:
                return []
            i = word.end()
        else:
            i += 1
    items.append(sql[start:].strip())
    return items if len(items) > 1 and all(items) else []


def parse_case_file(path: Path, options: frozenset[str] = frozenset()) -> list[Case]:
    """Splits a case file into cases and statements.

    Between statements, `-- case: <id>` starts a case, `--@ <flag> ...` marks
    the next statement, and any other comment is a note for the reader. A
    statement ends at a `;` that is outside quotes, `$$` bodies and comments.
    A SELECT that is only a list of expressions becomes one statement per
    expression unless it is marked `--@ together`. `options` are the marks
    with a value (`--@ session=b`) that the caller understands.
    """
    text = path.read_text(encoding="utf-8")
    cases: list[Case] = []
    pending: set[str] = set()
    values: dict[str, str] = {}
    i, n, line = 0, len(text), 1

    def fail(msg: str, at: int) -> CaseFileError:
        return CaseFileError(f"{path.name}:{at}: {msg}")

    while i < n:
        ch = text[i]
        if ch.isspace():
            line += ch == "\n"
            i += 1
            continue
        if text.startswith("--", i):
            end = text.find("\n", i)
            end = n if end == -1 else end
            comment = text[i + 2 : end].strip()
            if comment.startswith("case:"):
                case_id = comment[5:].strip()
                if not CASE_ID.match(case_id):
                    raise fail(f"bad case id {case_id!r} (want lower case words joined by dots)", line)
                if pending or values:
                    raise fail("--@ flags must be directly before a statement", line)
                cases.append(Case(case_id, path.name, line))
            elif comment.startswith("@"):
                words = comment[1:].split()
                given = dict(w.split("=", 1) for w in words if "=" in w)
                flags = {w for w in words if "=" not in w}
                if not words or flags - FLAGS or given.keys() - options:
                    raise fail(f"unknown flag in {comment!r} (known: {sorted(FLAGS | options)})", line)
                pending |= flags
                values |= given
            i = end
            continue
        # A statement starts here.
        start, start_line = i, line
        while True:
            if i >= n:
                raise fail("statement is not closed with ';'", start_line)
            ch = text[i]
            if ch == ";":
                break
            if ch == "\n":
                line += 1
                i += 1
            elif ch in "'\"":
                i += 1
                while i < n and text[i] != ch:
                    # A backslash escapes the next character in '...' only.
                    if ch == "'" and text[i] == "\\":
                        i += 1
                    if i < n and text[i] == "\n":
                        line += 1
                    i += 1
                if i >= n:
                    raise fail("quote is not closed", start_line)
                i += 1
            elif text.startswith("$$", i):
                end = text.find("$$", i + 2)
                if end == -1:
                    raise fail("$$ is not closed", start_line)
                line += text.count("\n", i, end)
                i = end + 2
            elif text.startswith("--", i):
                end = text.find("\n", i)
                i = n if end == -1 else end
            elif text.startswith("/*", i):
                end = text.find("*/", i + 2)
                if end == -1:
                    raise fail("/* is not closed", start_line)
                line += text.count("\n", i, end)
                i = end + 2
            else:
                i += 1
        sql = text[start:i].strip()
        i += 1
        if not cases:
            raise fail("statement before the first '-- case:' line", start_line)
        marks = {"volatile": "volatile" in pending, "unordered": "unordered" in pending}
        case = cases[-1]
        case.count += 1
        # A statement with options is one step of a play of several sessions.
        items = [] if "together" in pending or values else split_select_list(sql)
        if items:
            for part, item in enumerate(items, start=1):
                case.statements.append(Statement(f"SELECT {item}", start_line, number=f"{case.count:02d}.{part:02d}", **marks))
        else:
            case.statements.append(Statement(sql, start_line, number=f"{case.count:02d}", options=values, **marks))
        pending, values = set(), {}

    if pending or values:
        raise CaseFileError(f"{path.name}: --@ flags at the end of the file mark no statement")
    for case in cases:
        if not case.statements:
            raise CaseFileError(f"{path.name}:{case.line}: case {case.id} has no statements")
    return cases


def load_cases(name: str, only: list[str], options: frozenset[str] = frozenset()) -> dict[str, list[Case]]:
    """Returns {file name: cases} for a directory of cases/, in file-name order."""
    directory = CASES / name
    files = sorted(directory.glob("*.sql"))
    if not files:
        raise CaseFileError(f"no case files in {directory}")
    seen: dict[str, str] = {}
    out: dict[str, list[Case]] = {}
    for path in files:
        cases = parse_case_file(path, options)
        for case in cases:
            if case.id in seen:
                raise CaseFileError(f"case id {case.id} is in both {seen[case.id]} and {path.name}")
            seen[case.id] = path.name
        if only:
            cases = [c for c in cases if any(fnmatch.fnmatch(c.id, p) or fnmatch.fnmatch(path.stem, p) for p in only)]
        if cases:
            out[path.name] = cases
    if not out:
        raise CaseFileError(f"--only {only} matches no case")
    return out


def schema_for(file_name: str) -> str:
    """`10_delete.sql` runs in schema `DELETE`... prefixed, so it can't be a keyword."""
    stem = Path(file_name).stem
    return "S_" + re.sub(r"^\d+_", "", stem).upper()


def dry_run(files: dict[str, list[Case]]) -> None:
    total_cases = total_statements = 0
    for name, cases in files.items():
        count = sum(len(c.statements) for c in cases)
        print(f"{name}  (schema {schema_for(name)}): {len(cases)} cases, {count} statements")
        for case in cases:
            print(f"  {case.id:<50} {len(case.statements):>3}")
        total_cases += len(cases)
        total_statements += count
    print(f"total: {len(files)} files, {total_cases} cases, {total_statements} statements")


# --------------------------------------------------------------------------
# Recording
# --------------------------------------------------------------------------


def render(value: object) -> str | None:
    """A cell as text. Strings are kept; other Python values get a fixed form."""
    if value is None or isinstance(value, str):
        return value
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (bytes, bytearray)):
        return bytes(value).hex()
    if isinstance(value, decimal.Decimal):
        return format(value, "f")
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, (dt.datetime, dt.date, dt.time)):
        return value.isoformat()
    return str(value)


def describe(cursor) -> list[dict]:
    from snowflake.connector.constants import FIELD_ID_TO_NAME

    columns = []
    for col in cursor.description or []:
        columns.append(
            {
                "name": col.name,
                "type": FIELD_ID_TO_NAME.get(col.type_code, str(col.type_code)),
                "precision": col.precision,
                "scale": col.scale,
                "internal_size": col.internal_size,
                "display_size": col.display_size,
                "nullable": col.is_nullable,
            }
        )
    return columns


def error_record(exc: Exception) -> dict:
    """errno, sqlstate and the server's message, without the query id the driver adds."""
    message = getattr(exc, "raw_msg", None) or getattr(exc, "msg", None) or str(exc)
    return {
        "errno": getattr(exc, "errno", None),
        "sqlstate": getattr(exc, "sqlstate", None),
        "message": message,
        "class": type(exc).__name__,
    }


def run_statement(conn, sql: str) -> dict:
    """Runs one statement and returns {"result": ...} or {"error": ...}. Raises only on Ctrl-C."""
    cursor = conn.cursor()
    try:
        try:
            cursor.execute(sql)
        except Exception as exc:
            return {"error": error_record(exc)}
        columns = describe(cursor)
        try:
            rows = cursor.fetchmany(MAX_ROWS + 1) if columns else []
        except Exception as exc:
            # The server answered, but the driver could not turn a value into a Python
            # object (a year past 9999, say). Keep the columns; the values are lost.
            return {"error": {**error_record(exc), "stage": "fetch", "columns": columns}}
        truncated = len(rows) > MAX_ROWS
        rows = rows[:MAX_ROWS]
        result = {
            "columns": columns,
            "rows": [[render(v) for v in row] for row in rows],
            "rowcount": cursor.rowcount,
        }
        reprs = [[None if v is None or isinstance(v, str) else repr(v) for v in row] for row in rows]
        if any(cell is not None for row in reprs for cell in row):
            result["reprs"] = reprs
        if truncated:
            result["truncated"] = True
        return {"result": result}
    finally:
        try:
            cursor.close()
        except Exception:
            pass


SESSION_SET = re.compile(r"^\s*ALTER\s+SESSION\s+SET\s+(.*)$", re.I | re.S)
SESSION_PARAM = re.compile(r"([A-Za-z_][A-Za-z0-9_]*)\s*=")
BEGINS = re.compile(r"^\s*(BEGIN|START\s+TRANSACTION)\b", re.I)


def cleanup_statements(case: Case) -> list[str]:
    """What puts the session back after a case: an open transaction and changed parameters."""
    out = []
    if any(BEGINS.match(s.sql) for s in case.statements):
        out.append("ROLLBACK")
    params: list[str] = []
    for s in case.statements:
        m = SESSION_SET.match(s.sql)
        if m:
            # Quoted values can't hold a name followed by '=' in these cases.
            for name in SESSION_PARAM.findall(re.sub(r"'[^']*'", "''", m.group(1))):
                if name.upper() not in params:
                    params.append(name.upper())
    for name in params:
        out.append("ALTER SESSION SET TIMEZONE = 'UTC'" if name == "TIMEZONE" else f"ALTER SESSION UNSET {name}")
    return out


ENV_OPTIONS = {
    # connect() keyword: environment variable
    "account": "SNOWFLAKE_ACCOUNT",
    "user": "SNOWFLAKE_USER",
    "password": "SNOWFLAKE_PASSWORD",
    "authenticator": "SNOWFLAKE_AUTHENTICATOR",
    "token": "SNOWFLAKE_TOKEN",
    "private_key_file": "SNOWFLAKE_PRIVATE_KEY_FILE",
    "private_key_file_pwd": "SNOWFLAKE_PRIVATE_KEY_FILE_PWD",
    "role": "SNOWFLAKE_ROLE",
    "warehouse": "SNOWFLAKE_WAREHOUSE",
}


def key_file_of(name: str, home: Path | None = None) -> str | None:
    """The key file of a connection in connections.toml or config.toml, when its path begins with `~`.

    Connector 5 doesn't put the home directory in its place ("Could not read
    private key file"), where connector 4 did. Nothing else of the file is read here.
    """
    import tomllib

    home = home or Path(os.environ.get("SNOWFLAKE_HOME") or "~/.snowflake").expanduser()
    # connections.toml, when there is one, is all the connector reads connections from.
    for file, inside in (("connections.toml", False), ("config.toml", True)):
        try:
            with open(home / file, "rb") as f:
                found = tomllib.load(f)
        except FileNotFoundError:
            continue
        except (OSError, ValueError):
            return None
        if inside:
            found = found.get("connections")
        entry = found.get(name) if isinstance(found, dict) else None
        path = entry.get("private_key_file") if isinstance(entry, dict) else None
        if isinstance(path, str) and path.startswith("~"):
            return os.path.expanduser(path)
        return None
    return None


def connect(args, **extra):
    import snowflake.connector

    common = {
        "login_timeout": 30,
        # Always log out on close (the connector warns that its default will change).
        "enable_server_session_keep_alive_auto_detection": False,
        **extra,
    }
    if args.host:
        # A local snowmock, as clients/python/tests/conftest.py connects.
        return snowflake.connector.connect(
            account="snowmock",
            user="tester",
            # snowmock accepts any credentials; this is not a secret.
            password=os.environ.get("SNOWMOCK_PASSWORD", "tester"),
            host=args.host,
            port=args.port,
            protocol=args.protocol,
            **common,
        )
    # The connector does not ask for the passphrase of an encrypted key, and
    # keeping it in connections.toml leaves it on disk: take it from the
    # environment (PRIVATE_KEY_PASSPHRASE is the name the Snowflake CLI reads).
    # It goes before a passphrase written in connections.toml.
    named = dict(common)
    passphrase = os.environ.get("SNOWFLAKE_PRIVATE_KEY_FILE_PWD") or os.environ.get(
        "PRIVATE_KEY_PASSPHRASE"
    )
    if passphrase:
        named["private_key_file_pwd"] = passphrase
    # The connector reads the default connection only when it is given no option
    # at all, so the name set in the environment is passed like --connection.
    name = args.connection or os.environ.get("SNOWFLAKE_DEFAULT_CONNECTION_NAME")
    if name:
        key_file = key_file_of(name)
        if key_file:
            named["private_key_file"] = key_file
        return snowflake.connector.connect(connection_name=name, **named)
    if os.environ.get("SNOWFLAKE_ACCOUNT"):
        options = {key: os.environ[env] for key, env in ENV_OPTIONS.items() if os.environ.get(env)}
        return snowflake.connector.connect(**options, **common)
    # The default connection of connections.toml (SNOWFLAKE_DEFAULT_CONNECTION_NAME).
    return snowflake.connector.connect(**named)


def scalar(conn, sql: str):
    cursor = conn.cursor()
    try:
        row = cursor.execute(sql).fetchone()
        return row[0] if row else None
    finally:
        cursor.close()


# Needs a running warehouse, unlike a SELECT of constants, and costs next to nothing.
WAREHOUSE_PROBE = "SELECT COUNT(*) FROM TABLE(GENERATOR(ROWCOUNT => 1))"


def check_warehouse(conn, allow_any_size: bool) -> str | None:
    """Refuses to run without a warehouse that is known to be X-Small and can run a query.

    Returns the size, or None when it could not be read and allow_any_size is set.
    """
    name = scalar(conn, "SELECT CURRENT_WAREHOUSE()")
    if not name:
        sys.exit(
            "The connection has no warehouse. Name an existing X-Small one in connections.toml "
            "(warehouse = ...) or in SNOWFLAKE_WAREHOUSE. This script does not create warehouses."
        )
    size = None
    cursor = conn.cursor()
    try:
        cursor.execute("SHOW WAREHOUSES LIKE '" + name.replace("'", "''") + "'")
        names = [c.name.lower() for c in cursor.description]
        for row in cursor.fetchall():
            if row[names.index("name")] == name:
                size = row[names.index("size")]
    except Exception as exc:
        print(f"warning: could not read the warehouse size: {exc}", file=sys.stderr)
    finally:
        cursor.close()
    if not allow_any_size:
        if size is None:
            sys.exit(
                f"Could not find out the size of warehouse {name} (SHOW WAREHOUSES failed or gave no row for it). "
                "Use a role that can see the warehouse, or pass --any-warehouse-size if you know its size."
            )
        if str(size).replace("-", "").upper() != "XSMALL":
            sys.exit(f"Warehouse {name} is {size}, not X-Small. Use an X-Small one, or pass --any-warehouse-size.")
    # Nothing is created before the warehouse has run one statement.
    try:
        scalar(conn, WAREHOUSE_PROBE)
    except Exception as exc:
        sys.exit(
            f"Warehouse {name} could not run a query ({WAREHOUSE_PROBE}): {exc}\n"
            "Nothing was created. Is the warehouse suspended without AUTO_RESUME, or may the role not use it?"
        )
    return size


class Interrupted(BaseException):
    """SIGTERM. Not an Exception, so that no `except Exception` takes it for a statement's error."""


def record(args, files: dict[str, list[Case]], out_path: Path) -> int:
    import snowflake.connector

    target = "snowmock" if args.host else "snowflake"
    database = "SNOWMOCK_RECORD_" + secrets.token_hex(4).upper()
    conn = connect(args)
    size = None if args.host else check_warehouse(conn, args.any_warehouse_size)
    created = False
    counts = {"statements": 0, "errors": 0, "runner_errors": 0}
    lost = 0

    def stop(signum, _frame):
        raise Interrupted(signal.Signals(signum).name)

    signal.signal(signal.SIGTERM, stop)

    with out_path.open("w", encoding="utf-8") as out:

        def write(record_: dict) -> None:
            out.write(json.dumps(record_, ensure_ascii=False) + "\n")
            out.flush()

        def runner(sql: str, why: str, must: bool = False) -> None:
            """A statement of the runner itself. Recorded only when it fails."""
            outcome = run_statement(conn, sql)
            if "error" in outcome:
                counts["runner_errors"] += 1
                write({"kind": "runner", "why": why, "sql": sql.replace(database, DB_PLACEHOLDER), **outcome})
                print(f"  runner statement failed ({why}): {sql}: {outcome['error']['message']}", file=sys.stderr)
                if must:
                    raise RuntimeError(f"cannot continue: {why} failed")

        try:
            write(
                {
                    "kind": "meta",
                    "format": FORMAT_VERSION,
                    "target": target,
                    "round": args.round,
                    "only": args.only,
                    "started_at": dt.datetime.now(dt.UTC).isoformat(timespec="seconds"),
                    "current_version": render(scalar(conn, "SELECT CURRENT_VERSION()")),
                    "warehouse_size": size,
                    "database": database,
                    "connector": snowflake.connector.__version__,
                    "python": platform.python_version(),
                }
            )
            # Set before the statement: an interrupt can arrive after the server made the
            # database and before the answer is here, and the drop is IF EXISTS.
            created = True
            runner(f"CREATE DATABASE {database}", "create the throwaway database", must=True)
            runner("ALTER SESSION SET TIMEZONE = 'UTC'", "fixed session time zone")
            runner(
                f"ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = {args.statement_timeout}",
                "bound a runaway statement",
            )
            for name, cases in files.items():
                schema = schema_for(name)
                print(f"{name}: {len(cases)} cases", file=sys.stderr)
                runner(f"CREATE SCHEMA {database}.{schema}", f"schema for {name}", must=True)
                for case in cases:
                    runner(f"USE SCHEMA {database}.{schema}", "start each case in its file's schema")
                    failed = 0
                    for statement in case.statements:
                        outcome = run_statement(conn, statement.sql.replace(DB_PLACEHOLDER, database))
                        line = {
                            "kind": "statement",
                            "id": f"{case.id}#{statement.number}",
                            "case": case.id,
                            "file": name,
                            "sql": statement.sql,
                        }
                        if statement.volatile:
                            line["volatile"] = True
                        if statement.unordered:
                            line["unordered"] = True
                        write({**line, **outcome})
                        counts["statements"] += 1
                        failed += "error" in outcome
                        # An error without an SQLSTATE, or of class 08, is the connection's and not SQL's.
                        state = outcome.get("error", {"sqlstate": "00000"}).get("sqlstate")
                        lost = lost + 1 if state is None or state.startswith("08") else 0
                        if lost >= LOST_LIMIT:
                            raise RuntimeError(f"{lost} statements in a row failed without an SQL error; is the connection gone?")
                    counts["errors"] += failed
                    print(f"  {case.id}: {len(case.statements)} statements, {failed} errors", file=sys.stderr)
                    for sql in cleanup_statements(case):
                        runner(sql, f"reset the session after {case.id}")
        except (KeyboardInterrupt, Interrupted) as exc:
            print(f"interrupted ({str(exc) or 'Ctrl-C'})", file=sys.stderr)
            counts["interrupted"] = True
        finally:
            # None: no CREATE DATABASE was sent. Otherwise whether the DROP statement succeeded.
            dropped = None
            if created:
                # Said first, so that it is on the screen whatever happens to the drop.
                print(
                    f"dropping {database}; if this does not finish, run: DROP DATABASE IF EXISTS {database};",
                    file=sys.stderr,
                )
                try:
                    dropped = drop_database(args, conn, database)
                except BaseException as exc:  # a second Ctrl-C or SIGTERM
                    dropped = False
                    print(f"drop interrupted ({str(exc) or type(exc).__name__})", file=sys.stderr)
            write(
                {
                    "kind": "summary",
                    **counts,
                    "dropped_database": dropped,
                    "finished_at": dt.datetime.now(dt.UTC).isoformat(timespec="seconds"),
                }
            )
            try:
                conn.close()
            except Exception:
                pass
            if dropped is False:
                print(
                    f"\n!!! Could not drop the database. Run this yourself:\n    DROP DATABASE IF EXISTS {database};\n",
                    file=sys.stderr,
                )

    print(
        f"{counts['statements']} statements recorded ({counts['errors']} answered with an error, "
        f"which is often the point) -> {out_path}",
        file=sys.stderr,
    )
    if counts["runner_errors"]:
        print(f"{counts['runner_errors']} statements of the runner itself failed; see above", file=sys.stderr)
    if dropped is False:
        return 2
    return 1 if counts.get("interrupted") else 0


def drop_database(args, conn, database: str) -> bool:
    """Drops the throwaway database, on a new connection if the old one is gone."""
    sql = f"DROP DATABASE IF EXISTS {database}"
    for attempt in (1, 2):
        try:
            if attempt == 2:
                conn = connect(args)
            for statement in ("ROLLBACK", sql):
                outcome = run_statement(conn, statement)
            if "error" not in outcome:
                if attempt == 2:
                    conn.close()
                return True
            print(f"drop failed: {outcome['error']['message']}", file=sys.stderr)
        except Exception as exc:
            print(f"drop failed: {exc}", file=sys.stderr)
    return False


# --------------------------------------------------------------------------
# Comparing two outputs
# --------------------------------------------------------------------------

UUID = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
# Columns of SHOW and DESCRIBE output that hold the time something happened.
NOW_COLUMNS = {
    "created_on",
    "dropped_on",
    "updated_on",
    "resumed_on",
    "last_altered",
    "last_suspended_on",
    "last_ddl",
    "created",
}
# Only there: a user table may have a column of one of these names.
SHOW_OR_DESCRIBE = re.compile(r"\s*(SHOW|DESCRIBE|DESC)\b", re.I)
COLUMN_FIELDS = ("name", "type", "precision", "scale", "internal_size", "display_size", "nullable")
ERROR_FIELDS = ("errno", "sqlstate", "message")


def read_output(path: Path) -> tuple[dict, dict[str, dict]]:
    meta: dict = {}
    statements: dict[str, dict] = {}
    with path.open(encoding="utf-8") as lines:
        for number, text in enumerate(lines, start=1):
            if not text.strip():
                continue
            try:
                line = json.loads(text)
            except json.JSONDecodeError as exc:
                sys.exit(f"{path}:{number}: not JSON: {exc}")
            if line.get("kind") == "meta":
                meta = line
            elif line.get("kind") == "statement":
                statements[line["id"]] = line
    return meta, statements


def normalise_text(text: str | None, database: str | None) -> str | None:
    if text is None:
        return None
    if database:
        text = re.sub(re.escape(database), "<DB>", text, flags=re.I)
    return UUID.sub("<UUID>", text)


def outcome_of(line: dict, database: str | None, ignore: set[str]) -> dict:
    """What of a statement's line is compared, with the parts that always differ masked."""
    if "error" in line:
        error = {k: line["error"].get(k) for k in ERROR_FIELDS if k not in ignore}
        if "message" in error:
            error["message"] = normalise_text(error["message"], database)
        return {"error": error}
    result = line["result"]
    columns = [{k: c.get(k) for k in COLUMN_FIELDS if k not in ignore} for c in result["columns"]]
    out = {"columns": columns, "rowcount": result.get("rowcount"), "row_count": len(result["rows"])}
    if "rowcount" in ignore:
        del out["rowcount"]
    if not line.get("volatile"):
        masked = []
        if SHOW_OR_DESCRIBE.match(line.get("sql") or ""):
            masked = [i for i, c in enumerate(result["columns"]) if (c.get("name") or "").lower() in NOW_COLUMNS]
        rows = [
            ["<NOW>" if i in masked and v is not None else normalise_text(v, database) for i, v in enumerate(row)]
            for row in result["rows"]
        ]
        if line.get("unordered"):
            rows.sort(key=lambda row: [(v is None, v or "") for v in row])
        out["rows"] = rows
    return out


def compare(path_a: Path, path_b: Path, ignore: set[str]) -> int:
    meta_a, a = read_output(path_a)
    meta_b, b = read_output(path_b)
    label_a = f"{meta_a.get('target', 'a')} ({path_a.name})"
    label_b = f"{meta_b.get('target', 'b')} ({path_b.name})"
    different = same = 0
    for key in a:
        if key not in b:
            continue
        if a[key].get("sql") != b[key].get("sql"):
            # The case files changed between the two runs; the outcomes say nothing about each other.
            different += 1
            print(f"=== {key}")
            print("  different SQL under the same id:")
            print(f"    - {label_a}: {a[key].get('sql')}")
            print(f"    + {label_b}: {b[key].get('sql')}")
            continue
        left = outcome_of(a[key], meta_a.get("database"), ignore)
        right = outcome_of(b[key], meta_b.get("database"), ignore)
        if left == right:
            same += 1
            continue
        different += 1
        print(f"=== {key}")
        print(a[key]["sql"])
        if ("error" in left) != ("error" in right):
            print(f"  - {label_a}: {summary(left)}")
            print(f"  + {label_b}: {summary(right)}")
            continue
        if "error" in left:
            left, right = left["error"], right["error"]
        for part in left:
            if left[part] != right.get(part):
                print(f"  {part}:")
                print(f"    - {label_a}: {json.dumps(left[part], ensure_ascii=False)}")
                print(f"    + {label_b}: {json.dumps(right.get(part), ensure_ascii=False)}")
    only_a = [k for k in a if k not in b]
    only_b = [k for k in b if k not in a]
    for label, keys in ((label_a, only_a), (label_b, only_b)):
        if keys:
            print(f"only in {label}: {len(keys)} statements, e.g. {', '.join(keys[:5])}")
    print(f"{different} statements differ, {same} are the same")
    return 1 if different or only_a or only_b else 0


def summary(outcome: dict) -> str:
    if "error" in outcome:
        return "error " + json.dumps(outcome["error"], ensure_ascii=False)
    names = [c.get("name") for c in outcome["columns"]]
    return f"ok, {outcome['row_count']} rows, columns {names}, first rows {json.dumps(outcome.get('rows', [])[:3])}"


# --------------------------------------------------------------------------


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--round", type=int, default=1, help="case set to run: cases/round<N> (default 1)")
    parser.add_argument(
        "--only", action="append", default=[], metavar="GLOB", help="run only case ids or file stems that match"
    )
    parser.add_argument("--dry-run", action="store_true", help="parse the case files and list them; connects nowhere")
    parser.add_argument("--out", type=Path, help="output file (default recordings/<UTC date>-round<N>.jsonl)")
    parser.add_argument("--force", action="store_true", help="overwrite the output file")
    real = parser.add_argument_group("Snowflake account")
    real.add_argument(
        "--connection",
        metavar="NAME",
        help="connection in the connector's connections.toml (default: SNOWFLAKE_DEFAULT_CONNECTION_NAME, "
        "or SNOWFLAKE_ACCOUNT, SNOWFLAKE_USER, ... when SNOWFLAKE_ACCOUNT is set)",
    )
    real.add_argument("--any-warehouse-size", action="store_true", help="run on a warehouse larger than X-Small")
    real.add_argument("--statement-timeout", type=int, default=120, metavar="SECONDS")
    local = parser.add_argument_group("local snowmock")
    local.add_argument("--host", help="host of a running snowmock; given, no Snowflake account is used")
    local.add_argument("--port", type=int, default=8080)
    local.add_argument("--protocol", choices=("http", "https"), default="http")
    parser.add_argument(
        "--compare", nargs=2, type=Path, metavar=("A.jsonl", "B.jsonl"), help="print the statements that differ"
    )
    parser.add_argument(
        "--ignore",
        action="append",
        default=[],
        metavar="FIELD",
        help="with --compare, leave out a field: message, errno, sqlstate, rowcount, or a column field "
        "(name, type, precision, scale, internal_size, display_size, nullable)",
    )
    args = parser.parse_args()

    if args.compare:
        known = set(COLUMN_FIELDS) | set(ERROR_FIELDS) | {"rowcount"}
        ignore = {f for item in args.ignore for f in item.split(",")}
        if ignore - known:
            parser.error(f"--ignore: unknown field {sorted(ignore - known)}")
        return compare(*args.compare, ignore)

    try:
        files = load_cases(f"round{args.round}", args.only)
    except CaseFileError as exc:
        sys.exit(f"error: {exc}")
    if args.dry_run:
        dry_run(files)
        return 0

    if args.host and args.connection:
        parser.error("--host and --connection exclude each other")
    out_path = args.out
    if out_path is None:
        if args.host:
            parser.error("--out is required with --host (recordings/ is for answers of a real account)")
        out_path = REPO / "recordings" / f"{dt.datetime.now(dt.UTC):%Y-%m-%d}-round{args.round}.jsonl"
    if out_path.exists() and not args.force:
        sys.exit(f"{out_path} exists; pass --force to overwrite it or --out for another name")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    return record(args, files, out_path)


if __name__ == "__main__":
    sys.exit(main())
