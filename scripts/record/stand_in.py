"""A stand-in for Snowflake's connector and the account behind it, for runs_test.py.

    python3 scripts/record/stand_in.py <script> [<its arguments>]

runs a script of this directory as `uv run` would, with the modules
`snowflake.connector…` replaced. Nothing is installed and nothing is connected to. Every
login and every statement goes to the file that STAND_IN_TRACE names, in the order the
account would get them, and STAND_IN says what goes wrong:

    {"signals": [["SIGTERM", "DROP DATABASE"]]   sent once each, when a statement that has the
                                                 text was carried out and before its answer;
                                                 "SIGINT+SIGTERM" come at one moment, and
                                                 "CLOSED+SIGHUP" is a terminal that is closed:
                                                 nothing can be printed from then on
     "refused": ["SHOW USERS"]                   statements that fail, by their beginning
     "lost": "boom"                              those with the text fail without an SQL error
     "gone": "boom"                              the same, and everything after it on that connection
     "logins": 1                                 how many logins succeed
     "warehouse": "HOUSE_WH", "size": "X-Small", "role": "BIG_ROLE",
     "other_size": "Large"}                      of a warehouse with almost the same name

The answers are made up. They hold the names of an invented account, for the code that has
to take them out.
"""

from __future__ import annotations

import datetime as dt
import decimal
import json
import os
import re
import runpy
import secrets
import signal
import sys
import threading
import time
import types
from pathlib import Path
from typing import Any, NamedTuple

SETTINGS: dict[str, Any] = {"warehouse": "HOUSE_WH", "size": "X-Small", "other_size": "Large", "role": "BIG_ROLE"}
NAMES = "JANE_DOE, Jane, JANE_LOGIN, jane.doe@example.com, BIG_ROLE, Big Role, HOUSE_WH, AB12345, MYACCT, MYORG, myorg-myacct and my-host"
QUERY_ID = "01c976f7-c805-b936-0006-11ba0022232e"
MADE = re.compile(r"(CREATE|DROP)\s+(?:OR\s+REPLACE\s+)?(WAREHOUSE|DATABASE|ROLE|USER|RESOURCE MONITOR|INTEGRATION)\s+(?:IF\s+(?:NOT\s+)?EXISTS\s+)?(\w+)", re.IGNORECASE)
TYPES = {0: "FIXED", 1: "REAL", 2: "TEXT", 3: "DATE", 8: "TIMESTAMP_NTZ", 11: "BINARY", 13: "BOOLEAN"}


class Error(Exception):
    def __init__(self, message: str, errno: int | None = None, sqlstate: str | None = None) -> None:
        super().__init__(f"{errno} ({sqlstate}): {message}")
        self.errno, self.sqlstate, self.raw_msg, self.msg = errno, sqlstate, message, message


class Column(NamedTuple):
    name: str
    type_code: int = 2
    display_size: int | None = None
    internal_size: int | None = 16777216
    precision: int | None = None
    scale: int | None = None
    is_nullable: bool = True


class Account:
    def __init__(self) -> None:
        self.objects: list[tuple[str, str]] = []
        self.logins = 0
        self.signals = list(SETTINGS.get("signals", []))
        self.gone: set[int] = set()

    def trace(self, line: str) -> None:
        with open(os.environ["STAND_IN_TRACE"], "a", encoding="utf-8") as out:
            out.write(line + "\n")

    def answer(self, connection: int, sql: str) -> tuple[list[Column], list[list[Any]]]:
        plain = " ".join(sql.split())
        if (gone := SETTINGS.get("gone")) and gone in plain:
            self.gone.add(connection)
        if connection in self.gone or ((lost := SETTINGS.get("lost")) and lost in plain):
            self.trace(f"{connection} lost   {plain}")
            raise Error("the connection is gone", 250002, "08001")
        if any(plain.startswith(r) for r in SETTINGS.get("refused", [])) or "no_such" in plain:
            self.trace(f"{connection} failed {plain}")
            raise Error(f"SQL access control error:\nInsufficient privileges of {SETTINGS['role']} on 'MYACCT' ({QUERY_ID})", 3001, "42501")
        self.trace(f"{connection} ok     {plain}")
        if m := MADE.match(plain):
            one = (m[2].upper(), m[3].upper())
            self.objects = [o for o in self.objects if o != one] + ([one] if m[1].upper() == "CREATE" else [])
        for index, (name, text) in enumerate(self.signals):
            if text in plain:
                del self.signals[index]
                self.trace(f"- {name}")
                if name.startswith("CLOSED+"):
                    # Open for reading only, so that each print fails as it does on a closed terminal.
                    for descriptor in (1, 2):
                        os.dup2(os.open(os.devnull, os.O_RDONLY), descriptor)
                both = [getattr(signal, one) for one in name.removeprefix("CLOSED+").split("+")]
                signal.pthread_sigmask(signal.SIG_BLOCK, both)
                for one in both:
                    os.kill(os.getpid(), one)
                signal.pthread_sigmask(signal.SIG_UNBLOCK, both)
                break
        return self.rows(plain)

    def rows(self, sql: str) -> tuple[list[Column], list[list[Any]]]:
        one = {
            "SELECT CURRENT_VERSION()": "10.0.0",
            "SELECT CURRENT_USER()": "JANE_DOE",
            "SELECT CURRENT_ROLE()": SETTINGS["role"],
            "SELECT CURRENT_WAREHOUSE()": SETTINGS["warehouse"],
            "SELECT CURRENT_ACCOUNT()": "AB12345",
            "SELECT CURRENT_ACCOUNT_NAME()": "MYACCT",
            "SELECT CURRENT_ORGANIZATION_NAME()": "MYORG",
            "SELECT CURRENT_ORGANIZATION_NAME() || '-' || CURRENT_ACCOUNT_NAME()": "MYORG-MYACCT",
        }
        if sql in one:
            return [Column("ONE")], [[one[sql]]]
        if "CURRENT_SECONDARY_ROLES" in sql:
            return [Column("ROLES")], [[json.dumps({"roles": "PUBLIC,OTHER_ROLE,BIG_ROLE", "value": "ALL"})]]
        if sql.startswith("SHOW GRANTS"):
            return [Column("grantee_name"), Column("granted_by")], [["PUBLIC", NAMES]]
        if sql.startswith("DESCRIBE USER"):
            rows = {"NAME": "JANE_DOE", "LOGIN_NAME": "JANE_LOGIN", "FIRST_NAME": "Max", "LAST_NAME": "Doe", "EMAIL": "jane.doe@example.com", "COMMENT": "null"}
            return [Column("property"), Column("value")], [list(row) for row in rows.items()]
        if m := re.match(r"SHOW ([A-Z ]+?)S(?: LIKE '([^']*)')?$", sql):
            kind, like = m[1], (m[2] or "%").removesuffix("%")
            there = {"WAREHOUSE": ["HOUSE_WH"], "DATABASE": ["HOUSE_DB"], "ROLE": [SETTINGS["role"] or "BIG_ROLE", "OTHER_ROLE"]}.get(kind, [])
            there = there + [name for of, name in self.objects if of == kind]
            # Another object of the account whose name only looks like one of the run.
            there += [like.replace("_", "X", 1) + "_X"] if like.startswith("SNOWMOCK_RECORD_") else []
            found = [name for name in there if name.startswith(like) or "X" in name]
            if kind in {"DATABASE", "ROLE"}:
                return [Column("created_on"), Column("name")], [["2027-01-01", name] for name in found]
            rows = [[name, SETTINGS["size"]] for name in found]
            # `_` in a pattern is any character.
            other = [["HOUSEXWH", SETTINGS["other_size"]]] if sql.endswith("LIKE 'HOUSE_WH'") else []
            rows = other[:1] + rows + other[:1]
            return [Column("name"), Column("size")], rows
        if "TYPED" in sql:
            columns = [Column("N", 0, None, None, 5, 2), Column("F", 1), Column("D", 3), Column("TS", 8), Column("B", 11), Column("BO", 13), Column("X")]
            at = dt.datetime(2024, 2, 29, 1, 2, 3, 400000)
            return columns, [[decimal.Decimal("1.50"), 0.1, at.date(), at, b"\x00\xff", True, None]]
        if "NO_ROWS" in sql:
            return [Column("A")], []
        if re.match(r"SELECT|SHOW|DESCRIBE|LIST|CALL", sql):
            row = [NAMES if "NAMES" in sql else "from 10.1.2.3" if "AN_IP" in sql else "a", "10.1.2.3", 7, QUERY_ID]
            return [Column("A"), Column("CLIENT_IP"), Column("N", 0, None, None, 9, 0), Column("QUERY_ID")], [row]
        return [Column("status")], [["Statement executed successfully."]]


class Cursor:
    def __init__(self, connection: Connection) -> None:
        self.connection = connection
        self.description: list[Column] | None = None
        self.found: list[list[Any]] = []
        self.rowcount: int | None = None

    def execute(self, sql: str, params: Any = None, **_: Any) -> Cursor:
        raw = self.connection.cmd_query(sql, params)
        if not raw["success"]:
            raise Error(raw["message"], int(raw["code"]), raw["data"]["sqlState"])
        self.description, self.found = raw["answer"]
        self.rowcount = len(self.found)
        return self

    def executemany(self, sql: str, rows: list[Any]) -> Cursor:
        return self.execute(sql, rows)

    def describe(self, sql: str) -> list[Column]:
        self.execute(sql)
        return self.description or []

    def fetchone(self) -> list[Any] | None:
        return self.found.pop(0) if self.found else None

    def fetchmany(self, size: int) -> list[list[Any]]:
        out, self.found = self.found[:size], self.found[size:]
        return out

    def fetchall(self) -> list[list[Any]]:
        return self.fetchmany(len(self.found))

    def close(self) -> None:
        pass


class SnowflakeRestful:
    def _post_request(self, url: str, *_: Any, **__: Any) -> dict[str, Any]:
        parameters = [{"name": "TIMEZONE", "value": "UTC"}, {"name": "OF_THE_ACCOUNT", "value": NAMES}, {"name": "AUTOCOMMIT", "value": True}]
        return {"success": True, "data": {"parameters": parameters, "token": "secret", "url": url}}


class Connection:
    def __init__(self, options: dict[str, Any]) -> None:
        ACCOUNT.logins += 1
        self.number = ACCOUNT.logins
        ACCOUNT.trace(f"{self.number} login  {json.dumps(options, sort_keys=True)}")
        if self.number > SETTINGS.get("logins", 99):
            raise Error("Failed to connect as JANE_DOE", 250001, "08001")
        SnowflakeRestful()._post_request("/session/v1/login-request")
        self.user, self.account, self.host = "JANE_LOGIN", "myorg-myacct", "my-host.snowflakecomputing.com"
        self.role, self.warehouse = SETTINGS["role"], SETTINGS["warehouse"]
        self._session_parameters: dict[str, Any] = {}

    def cmd_query(self, sql: str, params: Any = None) -> dict[str, Any]:
        data: dict[str, Any] = {"statementTypeId": 4096, "sqlState": None, "parameters": [{"name": "AUTOCOMMIT", "value": "FALSE" not in sql}]}
        if sql.startswith(("PUT ", "GET ")):
            data |= {"command": "UPLOAD", "stageInfo": {"location": "s3://a-bucket", "creds": {"AWS_KEY": "secret"}}}
        shown = f"{sql} -- {params!r}" if params else sql
        try:
            return {"success": True, "data": data, "answer": ACCOUNT.answer(self.number, shown)}
        except Error as e:
            return {"success": False, "code": str(e.errno), "message": e.raw_msg, "data": {**data, "sqlState": e.sqlstate}}

    def cursor(self) -> Cursor:
        return Cursor(self)

    def close(self) -> None:
        ACCOUNT.trace(f"{self.number} closed")

    def __enter__(self) -> Connection:
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()


class AtOnce(threading.Thread):
    """A thread that is over when it was started, so that the order is always the same."""

    def start(self) -> None:
        self.run()

    def join(self, timeout: float | None = None) -> None:
        pass

    def is_alive(self) -> bool:
        return False


ACCOUNT = Account()


def main() -> None:
    SETTINGS.update(json.loads(os.environ.get("STAND_IN", "{}")))
    ACCOUNT.signals = list(SETTINGS.get("signals", []))
    modules = {name: types.ModuleType(name) for name in ("snowflake", "snowflake.connector", "snowflake.connector.constants", "snowflake.connector.network")}
    modules["snowflake"].connector = modules["snowflake.connector"]
    modules["snowflake.connector"].connect = lambda **options: Connection(options)
    modules["snowflake.connector"].__version__ = "0.0.0"
    modules["snowflake.connector.constants"].FIELD_ID_TO_NAME = TYPES
    modules["snowflake.connector.network"].SnowflakeRestful = SnowflakeRestful
    sys.modules.update(modules)

    count = iter(range(1, 1000))
    secrets.token_hex = lambda size=32: f"{next(count):0{2 * size}x}"
    # Waits are over at once, and the clock has gone on by them.
    now = [1000.0]
    time.sleep = lambda seconds: now.__setitem__(0, now[0] + seconds)
    time.monotonic = lambda: now[0]
    threading.Thread = AtOnce
    # As a terminal starts it: nohup, or a shell with & behind, has one of them ignored.
    signal.signal(signal.SIGINT, signal.default_int_handler)
    for name in ("SIGTERM", "SIGHUP"):
        signal.signal(getattr(signal, name), signal.SIG_DFL)
    sys.stdout.reconfigure(line_buffering=True)

    script = Path(sys.argv[1]).resolve()
    sys.argv = sys.argv[1:]
    sys.path[0] = str(script.parent)
    runpy.run_path(str(script), run_name="__main__")


if __name__ == "__main__":
    main()
