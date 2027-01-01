#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# # The version that record.py uses.
# dependencies = ["snowflake-connector-python==5.4.0"]
# ///
"""Records what M4 to M7 of docs/design.md need (#1700) and record.py can't: cases
with several sessions, statements that wait for each other, roles and a warehouse
of their own, and answers that come only after a while.

The cases are in cases/m4, cases/m5, ...; the output has record.py's form, so
`record.py --compare` reads it. See README.md in this directory.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import secrets
import signal
import sys
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

from record import (
    LOST_LIMIT, REPO, Case, CaseFileError, Interrupted, Statement, cleanup_statements, connect, dry_run, load_cases, run_statement, scalar, schema_for,
)  # fmt: skip

# What a case can say before a statement, with a value:
#   session=b        run it in another session (a is the first)
#   wait=5           wait so many seconds before it
#   until=90         run it again, every few seconds and at most so long, until it gives a row
#   background=yes   don't wait for its end; the next statement of its session does
OPTIONS = frozenset({"session", "wait", "until", "background"})
POLL_SECONDS = 4
# A background statement that hasn't ended by then is left to STATEMENT_TIMEOUT_IN_SECONDS.
JOIN_SECONDS = 300
# The cases write REC_DB, REC_WH, REC_ROLE_A, ...; the account gets a random name for REC.
REC = re.compile(r"\bREC(?=_[A-Z])")
# What looks like one of them and would reach the account as it is: rec_db, REC_1.
NOT_REC = re.compile(r"\brec(?:_|\d)\w*", re.IGNORECASE)
IS_REC = re.compile(r"REC_[A-Z][A-Z0-9_]*")
OWNER = re.compile(r"\bOWNER_ROLE\b")
USER = re.compile(r"\bTHE_USER\b")
# What the warehouse of a run may use in all, should nobody stop it.
CREDITS = 2
ROLES = ("REC_ROLE_A", "REC_ROLE_B")
SYSTEM = {
    "ACCOUNTADMIN", "ORGADMIN", "GLOBALORGADMIN", "PUBLIC", "SECURITYADMIN", "SYSADMIN", "USERADMIN",
    "SNOWFLAKE", "SNOWFLAKE_SAMPLE_DATA",
}  # fmt: skip
# Columns whose values name a person, a machine or a session.
PRIVATE_COLUMNS = {
    "client_ip", "ip_address", "session_id", "user_id", "login_name", "email", "first_name", "last_name", "display_name",
    "client_environment", "authn_event_id", "login_event_id", "session", "scope",
    # A path in the storage of the cloud, which says the region.
    "stage_location", "file_name",
}  # fmt: skip
IP = re.compile(r"(?<![\d.])\d{1,3}(?:\.\d{1,3}){3}(?![\d.])")
ID = re.compile(r"\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b", re.IGNORECASE)


def log_in(args: argparse.Namespace) -> Any:
    # Without a limit, a statement whose connection is gone is asked for again for ever.
    return connect(args, query_timeout=args.statement_timeout + 60)


def quoted(name: str) -> str:
    """`name` as SQL writes it."""
    return name if re.fullmatch(r"[A-Z_][A-Z0-9_$]*", name) else '"' + name.replace('"', '""') + '"'


def say(*lines: str) -> None:
    """Prints to the terminal, which may be closed by now: that must not cut off a clean-up."""
    try:
        print(*lines, sep="\n    ", file=sys.stderr)
    except OSError:
        pass


def mentions(upper: str, names: set[str]) -> bool:
    return any(re.search(rf"(?<!\w){re.escape(name)}(?!\w)", upper) for name in names)


class Names:
    """The names of the account, and the words that stand for them in the output."""

    def __init__(self, prefix: str) -> None:
        self.prefix = prefix
        self.hidden: dict[str, str] = {}
        # Names that no case should bring up. They are looked for, not replaced: one could be a common word.
        self.watched: set[str] = set()
        # The same for the names of the person, looked for in values only: MAX is a function too.
        self.people: set[str] = set()
        self.ids: dict[str, str] = {}

    def hide(self, name: Any, shown: str) -> None:
        # The first word for a name stays: the owner's role goes before its other names.
        if name:
            self.hidden.setdefault(str(name).upper(), shown)

    def clean(self, value: Any) -> Any:
        if isinstance(value, dict):
            return {k: self.clean(v) for k, v in value.items()}
        if isinstance(value, (list, tuple)):
            return [self.clean(v) for v in value]
        if not isinstance(value, str):
            return value
        text = re.sub(re.escape(self.prefix), "REC", value, flags=re.IGNORECASE)
        for name in sorted(self.hidden, key=len, reverse=True):
            text = re.sub(rf"(?<!\w){re.escape(name)}(?!\w)", lambda _, n=name: self.hidden[n], text, flags=re.IGNORECASE)
        # One id has one number all through the file, so that what belongs together shows.
        return ID.sub(lambda m: self.ids.setdefault(m[0].lower(), f"<id {len(self.ids) + 1}>"), text)

    def left_in(self, text: str) -> bool:
        """Whether a cleaned text still has one of the names, also as a part of a longer word, or an IP address."""
        upper = text.upper()
        if IP.search(text):
            return True
        if any(len(name) > 3 and name in upper for name in self.hidden):
            return True
        return mentions(upper, self.watched)


def read_names(conn: Any, names: Names, local: bool) -> None:
    """Asks the account for the names that must not reach the output. One that can't be read ends the run."""

    def ask(sql: str) -> Any:
        return scalar(conn, sql)

    def rows(sql: str) -> list[tuple[Any, ...]]:
        cursor = conn.cursor()
        try:
            return cursor.execute(sql).fetchall()
        finally:
            cursor.close()

    user = ask("SELECT CURRENT_USER()")
    names.hide(ask("SELECT CURRENT_ROLE()"), "OWNER_ROLE")
    names.hide(user, "THE_USER")
    if local:
        # snowmock's account is called snowmock, as half of its messages are.
        return
    names.hide(ask("SELECT CURRENT_ORGANIZATION_NAME() || '-' || CURRENT_ACCOUNT_NAME()"), "<ACCOUNT>")
    names.hide(ask("SELECT CURRENT_ACCOUNT()"), "<ACCOUNT>")
    names.hide(ask("SELECT CURRENT_ACCOUNT_NAME()"), "<ACCOUNT>")
    names.hide(ask("SELECT CURRENT_ORGANIZATION_NAME()"), "<ORGANIZATION>")
    names.hide(ask("SELECT CURRENT_WAREHOUSE()"), "<WAREHOUSE>")
    names.hide(conn.user, "THE_USER")
    names.hide(conn.account, "<ACCOUNT>")
    names.hide(conn.host.split(".")[0], "<ACCOUNT>")
    for name, value, *_ in rows(f"DESCRIBE USER {quoted(user)}"):
        if value in (None, "", "null"):
            continue
        if name in {"NAME", "LOGIN_NAME", "EMAIL"}:
            names.hide(value, "THE_USER")
        elif name in {"DISPLAY_NAME", "FIRST_NAME", "MIDDLE_NAME", "LAST_NAME"} and str(value).upper() not in names.hidden:
            names.people.add(str(value).upper())
    for kind in ("ROLES", "DATABASES", "WAREHOUSES"):
        cursor = conn.cursor()
        found = cursor.execute(f"SHOW {kind}").fetchall()
        column = [c.name.lower() for c in cursor.description].index("name")
        names.watched |= {str(row[column]).upper() for row in found} - SYSTEM - names.hidden.keys()


class Session:
    def __init__(self, conn: Any) -> None:
        self.conn = conn
        self.running: threading.Thread | None = None

    def wait(self) -> None:
        if self.running:
            self.running.join(JOIN_SECONDS)
            if self.running.is_alive():
                raise RuntimeError("a background statement does not end")
            self.running = None


class Play:
    """Runs the cases and writes one line for each statement."""

    def __init__(self, args: argparse.Namespace, out: Any, names: Names, owner: str, user: str) -> None:
        self.args, self.out, self.names, self.owner, self.user = args, out, names, owner, user
        self.sessions: dict[str, Session] = {}
        self.lock = threading.Lock()
        self.counts = {"statements": 0, "errors": 0, "runner_errors": 0}
        self.leaks: list[str] = []
        # Statements in a row that failed without an SQL error.
        self.lost = 0

    def sql(self, text: str) -> str:
        """A case's statement with the names of this run."""
        text = REC.sub(self.names.prefix, text)
        return USER.sub(lambda _: quoted(self.user), OWNER.sub(lambda _: quoted(self.owner), text))

    def write(self, line: dict[str, Any]) -> None:
        # These come from the case files and this script, not from the account.
        own = {k: line[k] for k in ("kind", "id", "case", "file", "session", "sql", "target") if k in line}
        with self.lock:
            answer = self.names.clean({k: v for k, v in line.items() if k not in own})
            values = [answer.get("result", {}).get("rows"), answer.get("error", {}).get("message")]
            if self.names.left_in(json.dumps(answer, ensure_ascii=False)) or mentions(
                json.dumps(values, ensure_ascii=False).upper(), self.names.people
            ):
                self.leaks.append(line.get("id", line["kind"]))
            self.out.write(json.dumps({**own, **answer}, ensure_ascii=False) + "\n")
            self.out.flush()

    def session(self, name: str) -> Session:
        if name not in self.sessions:
            self.sessions[name] = Session(log_in(self.args))
            self.start(name)
        return self.sessions[name]

    def runner(self, session: str, sql: str, why: str, must: bool = False) -> bool:
        """A statement of the runner itself, and whether it succeeded. Recorded only when it fails."""
        outcome = run_statement(self.session(session).conn, self.sql(sql))
        if "error" in outcome:
            self.counts["runner_errors"] += 1
            self.write({"kind": "runner", "why": why, "session": session, "sql": sql, **outcome})
            say(f"  runner statement failed ({why}): {sql}: {self.names.clean(outcome['error']['message'])}")
            if must:
                raise RuntimeError(f"cannot continue: {why} failed")
        return "error" not in outcome

    def start(self, name: str) -> None:
        self.runner(name, "ALTER SESSION SET TIMEZONE = 'UTC'", "fixed session time zone")
        self.runner(name, f"ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = {self.args.statement_timeout}", "bound a runaway statement", must=True)
        # With ALL, a role without a privilege would borrow it from another role of the user.
        self.runner(name, "USE SECONDARY ROLES NONE", "one role at a time")

    def reset(self, name: str, schema: str) -> None:
        # A case that ran on after a failure here could change what is not of this run.
        self.runner(name, "USE ROLE OWNER_ROLE", "back to the owner's role", must=True)
        self.runner(name, "USE WAREHOUSE REC_WH", "the run's own warehouse", must=True)
        self.runner(name, f"USE SCHEMA REC_DB.{schema}", "start each case in its file's schema", must=True)

    def run(self, case: Case, statement: Statement) -> None:
        name = statement.options.get("session", "a")
        session = self.session(name)
        session.wait()
        if not self.args.quick:
            time.sleep(float(statement.options.get("wait", 0)))
        if "background" in statement.options:
            session.running = threading.Thread(target=self.answer, args=(case, statement, name, session.conn), daemon=True)
            session.running.start()
        else:
            self.answer(case, statement, name, session.conn)

    def answer(self, case: Case, statement: Statement, name: str, conn: Any) -> None:
        sql = self.sql(statement.sql)
        started = time.monotonic()
        limit = 0.0 if self.args.quick else float(statement.options.get("until", 0))
        while True:
            outcome = run_statement(conn, sql)
            found = "error" in outcome or outcome["result"]["rows"]
            if found or time.monotonic() - started + POLL_SECONDS > limit:
                break
            time.sleep(POLL_SECONDS)
        for column, shown in enumerate(outcome.get("result", {}).get("columns", [])):
            if shown["name"].lower() in PRIVATE_COLUMNS:
                for kind in ("rows", "reprs"):
                    for row in outcome["result"].get(kind, []):
                        row[column] = None if row[column] is None else "<hidden>"
        line: dict[str, Any] = {
            "kind": "statement", "id": f"{case.id}#{statement.number}", "case": case.id, "file": case.file, "session": name,
            "sql": statement.sql, "seconds": round(time.monotonic() - started, 1),
        }  # fmt: skip
        if limit and not found:
            line["gave_up"] = True
        line |= {k: True for k in ("volatile", "unordered") if getattr(statement, k)}
        self.write({**line, **outcome})
        # As in record.py: no SQLSTATE, or one of class 08, is the connection's error and not SQL's.
        # HYT00 is the connector's own limit, which comes after the server's: twice is enough.
        state = outcome.get("error", {"sqlstate": "00000"}).get("sqlstate")
        lost = LOST_LIMIT // 2 if state == "HYT00" else 1 if state is None or state.startswith("08") else 0
        with self.lock:
            self.counts["statements"] += 1
            self.counts["errors"] += "error" in outcome
            self.lost = self.lost + lost if lost else 0

    def check_connection(self) -> None:
        if self.lost >= LOST_LIMIT:
            raise RuntimeError("one statement after the other fails without an SQL error; is the connection gone?")

    def case(self, case: Case) -> None:
        schema = schema_for(case.file)
        for name in self.sessions:
            self.reset(name, schema)
        errors = self.counts["errors"]
        for statement in case.statements:
            self.run(case, statement)
            self.check_connection()
        for session in self.sessions.values():
            session.wait()
        self.check_connection()
        say(f"  {case.id}: {len(case.statements)} statements, {self.counts['errors'] - errors} errors")
        for name in self.sessions:
            own = Case(case.id, case.file, case.line, [s for s in case.statements if s.options.get("session", "a") == name])
            for sql in cleanup_statements(own):
                self.runner(name, sql, f"reset session {name} after {case.id}")
            # An UNSET takes the runner's own values away too.
            self.start(name)


SIGNALS = [getattr(signal, name) for name in ("SIGINT", "SIGTERM", "SIGHUP") if hasattr(signal, name)]


def ignore_signals() -> None:
    """From the first signal on, and from the start of the clean-up. `uv run` passes one on, so it comes twice."""
    for name in SIGNALS:
        # Nothing is printed here: it could land in the middle of another print.
        signal.signal(name, lambda *_: None)


# The objects outside the run's database. Warehouses first: they cost.
KINDS = ("WAREHOUSE", "DATABASE", "ROLE", "USER", "RESOURCE MONITOR", "INTEGRATION")
MADE = re.compile(
    r"\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:TRANSIENT\s+|NOTIFICATION\s+)?(WAREHOUSE|DATABASE|ROLE|USER|RESOURCE\s+MONITOR|INTEGRATION)\s+(REC_\w+)"
    r"|\bALTER\s+(WAREHOUSE|DATABASE|ROLE)\s+REC_\w+\s+RENAME\s+TO\s+(REC_\w+)"
)


def drops_of(text: str, prefix: str) -> dict[str, str]:
    """DROP statements, by what they drop, for all that the statements in `text` can make outside the run's database."""
    made = {("WAREHOUSE", "REC_WH"), ("DATABASE", "REC_DB"), ("RESOURCE MONITOR", "REC_RM"), *(("ROLE", role) for role in ROLES if role in text)}
    for m in MADE.finditer(text):
        made.add((re.sub(r"\s+", " ", m[1] or m[3]), m[2] or m[4]))
    names = sorted(made, key=lambda one: (KINDS.index(one[0]), one[1]))
    return {f"{kind} {name}": f"DROP {kind} IF EXISTS {REC.sub(prefix, name)}" for kind, name in names}


def made_by(conn: Any, prefix: str) -> tuple[list[str], list[str]]:
    """DROP statements for everything in the account that carries the name of this run, and the kinds that can't be listed."""
    drops, unlisted = [], []
    for kind in KINDS:
        cursor = conn.cursor()
        try:
            rows = cursor.execute(f"SHOW {kind}S LIKE '{prefix}%'").fetchall()
            # Its place differs from kind to kind, and in snowmock.
            column = [c.name.lower() for c in cursor.description].index("name")
            drops += [f"DROP {kind} IF EXISTS {quoted(row[column])}" for row in rows if str(row[column]).startswith(prefix)]
        except Exception as e:  # noqa: BLE001  the other kinds must still be dropped
            say(f"can't list the {kind}S of this run: {getattr(e, 'errno', type(e).__name__)}")
            unlisted.append(kind)
        finally:
            cursor.close()
    return drops, unlisted


def close(conn: Any) -> None:
    try:
        conn.close()
    except Exception:  # noqa: BLE001, S110  the server ends the session by itself
        pass


def clean_up(args: argparse.Namespace, prefix: str, owner: str, first: Any, known: dict[str, str]) -> bool:
    """Drops what the run made, on a new connection, or on the first one when nobody can log in any more."""
    for again in (True, False):
        conn = first
        try:
            if again:
                conn = log_in(args)
            run_statement(conn, "ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 120, LOCK_TIMEOUT = 60")
            scalar(conn, f"USE ROLE {quoted(owner)}")
            drops, unlisted = made_by(conn, prefix)
            drops += [sql for what, sql in known.items() if what.rpartition(" ")[0] in unlisted]
            for sql in drops:
                try:
                    scalar(conn, sql)
                except Exception as e:  # noqa: BLE001  the others must still be dropped
                    say(f"`{sql}` failed: {getattr(e, 'errno', type(e).__name__)}")
            # The others cost nothing, and were dropped by name.
            left, unlisted = made_by(conn, prefix)
            if not left and not {"WAREHOUSE", "DATABASE", "ROLE"} & set(unlisted):
                return True
        except Exception as e:  # noqa: BLE001  what is left must still be printed
            say(f"clean-up failed ({type(e).__name__})")
        finally:
            if conn is not first:
                close(conn)
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("milestone", choices=("m4", "m5", "m6", "m7"), help="the directory of cases/ to run")
    parser.add_argument("--only", action="append", default=[], metavar="GLOB", help="run only case ids or file stems that match")
    parser.add_argument("--dry-run", action="store_true", help="list the cases; connects nowhere")
    parser.add_argument("--connection", metavar="NAME", help="connection in connections.toml, as for record.py")
    parser.add_argument("--host", help="host of a running snowmock; given, no Snowflake account is used")
    parser.add_argument("--quick", action="store_true", help="with --host: take no wait and try once, to see that every statement is sent")
    parser.add_argument("--port", type=int, default=8080)
    parser.add_argument("--protocol", choices=("http", "https"), default="http")
    parser.add_argument("--statement-timeout", type=int, default=120, metavar="SECONDS")
    parser.add_argument("--out", type=Path, help="default: recordings/<UTC date>-<milestone>.jsonl")
    args = parser.parse_args()
    try:
        files = load_cases(args.milestone, args.only, OPTIONS)
    except CaseFileError as e:
        sys.exit(f"error: {e}")
    wrong = [f"{name}:{s.line}: {m[0]}" for name, cases in files.items() for c in cases for s in c.statements for m in NOT_REC.finditer(s.sql) if not IS_REC.fullmatch(m[0])]
    if wrong:
        sys.exit("error: a name of the run is written REC_ and capitals, such as REC_DB:\n    " + "\n    ".join(wrong))
    if args.dry_run:
        dry_run(files)
        return 0
    if args.quick and not args.host:
        parser.error("--quick is for a local snowmock: on an account the waits are what is recorded")
    if args.host and not args.out:
        parser.error("--out is required with --host (recordings/ is for answers of a real account)")
    path = args.out or REPO / "recordings" / f"{dt.datetime.now(dt.UTC):%Y-%m-%d}-{args.milestone}.jsonl"
    if path.exists():
        parser.error(f"{path} exists; move it away or name another file with --out")
    path.parent.mkdir(parents=True, exist_ok=True)

    def stop(signum: int, _frame: Any) -> None:
        ignore_signals()
        raise Interrupted(signal.Signals(signum).name)

    for name in SIGNALS:
        signal.signal(name, stop)

    prefix = f"SNOWMOCK_RECORD_{secrets.token_hex(4).upper()}"
    first = log_in(args)
    owner, user = scalar(first, "SELECT CURRENT_ROLE()"), scalar(first, "SELECT CURRENT_USER()")
    if not owner:
        sys.exit("The connection has no role. Name one in connections.toml (role = ...).")
    names = Names(prefix)
    read_names(first, names, bool(args.host))
    version = scalar(first, "SELECT CURRENT_VERSION()")
    text = "\n".join(s.sql for cases in files.values() for c in cases for s in c.statements)
    complete = False
    known = drops_of(text, prefix)
    say(
        f"Everything this run makes in the account is named {prefix}_... and dropped at the end.",
        "If this process is killed, run these at once. Until then a task or an alert can keep the warehouse running:",
        *(f"{sql};" for sql in known.values()),
    )
    with path.open("x", encoding="utf-8") as out:
        play = Play(args, out, names, owner, user)
        play.sessions["a"] = Session(first)
        try:
            try:
                play.write({
                    "kind": "meta", "format": 1, "target": "snowmock" if args.host else "snowflake", "round": args.milestone, "only": args.only,
                    "started_at": dt.datetime.now(dt.UTC).isoformat(timespec="seconds"), "current_version": version, "database": "REC_DB",
                })  # fmt: skip
                play.start("a")
                # Before anything is made, so that a login that fails costs nothing.
                for name in sorted({s.options.get("session", "a") for cases in files.values() for c in cases for s in c.statements}):
                    play.session(name)
                make: Callable[[str], None] = lambda sql: play.runner("a", sql, "what the cases need", must=True)
                make("CREATE WAREHOUSE REC_WH WAREHOUSE_SIZE = XSMALL AUTO_SUSPEND = 60 AUTO_RESUME = TRUE INITIALLY_SUSPENDED = TRUE")
                # A task or an alert would keep the warehouse up for ever if this process were killed.
                limit = f"CREATE RESOURCE MONITOR REC_RM WITH CREDIT_QUOTA = {CREDITS} FREQUENCY = NEVER START_TIMESTAMP = IMMEDIATELY TRIGGERS ON 100 PERCENT DO SUSPEND_IMMEDIATE"
                if not (
                    play.runner("a", limit, "a limit on the credits")
                    and play.runner("a", "ALTER WAREHOUSE REC_WH SET RESOURCE_MONITOR = REC_RM", "a limit on the credits")
                ):
                    say("The warehouse has no limit on its credits. The run goes on: watch that it ends.")
                make("CREATE DATABASE REC_DB")
                for role in ROLES:
                    if role in text:
                        make(f"CREATE ROLE {role}")
                        make(f"GRANT ROLE {role} TO ROLE OWNER_ROLE")
                        make(f"GRANT USAGE ON WAREHOUSE REC_WH TO ROLE {role}")
                for name, cases in files.items():
                    say(f"{name}: {len(cases)} cases")
                    make(f"CREATE SCHEMA REC_DB.{schema_for(name)}")
                    for case in cases:
                        play.case(case)
                ignore_signals()
                complete = True
            except (Exception, KeyboardInterrupt, Interrupted) as e:  # noqa: BLE001  what is below must run and be said
                ignore_signals()
                say(f"stopped: {type(e).__name__}: {names.clean(str(e))}")
        except Interrupted as e:
            # It came after the last statement or in the handler above.
            say(f"stopped: {e}")
        finally:
            ignore_signals()
            say("dropping what the run made; please wait, with a lost connection for some minutes")
            # One that still runs a statement would make everything here wait for it.
            idle = [s.conn for s in play.sessions.values() if not (s.running and s.running.is_alive())]
            for conn in idle if play.lost < LOST_LIMIT else []:
                run_statement(conn, "ROLLBACK")
            dropped = clean_up(args, prefix, owner, first, known)
            for conn in idle:
                close(conn)
            play.write({"kind": "summary", **play.counts, "complete": complete, "dropped": dropped})
    say(f"wrote {path}{'' if complete else ' (incomplete)'}: {play.counts}")
    if play.leaks:
        say(f"\n!!! Names of the account are left in {len(play.leaks)} lines. Do not commit the file before you looked at:", *play.leaks[:50])
    if not dropped:
        say("\n!!! Not everything was dropped. Run these, and look for other names:", *(f"{sql};" for sql in known.values()))
        say("", *(f"SHOW {kind}S LIKE '{prefix}%';" for kind in KINDS))
    return 0 if complete and dropped and not play.leaks else 2


if __name__ == "__main__":
    sys.exit(main())
