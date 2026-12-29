#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# # The last version written in Python: from 5.0 on, a native core reads the
# # answers, and a script can't see them.
# dependencies = ["snowflake-connector-python>=4,<5"]
# ///
"""Records what record.py can't: PUT and GET, which only a driver can run,
values bound with a type of their own, the parameters that the server sends to a
driver, grants between roles, which need roles (#407), results as they are on
the wire, in Arrow (#880, arrow_results.py), what a driver is told about a slow
statement and a request that is sent again (#1257, slow_requests.py), and what
the REST API answers (#1214, rest_requests.py).

Prints one JSON line per statement. Everything it creates has a random name and
is dropped at the end. See README.md in this directory.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import secrets
import signal
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

import snowflake.connector
from arrow_results import Lost, arrow
from record import Interrupted, check_warehouse, connect, scalar
from rest_requests import rest
from slow_requests import slow
from snowflake.connector.network import SnowflakeRestful

# The strings of a PUT or GET answer that say how Snowflake works and nothing
# about the account. An answer holds credentials and keys in more than one
# place, so every other string is replaced by its length: an unknown field
# then shows that it exists, and nothing else.
PLAIN = {
    "command", "operation", "kind", "src_locations", "sourceCompression", "localLocation", "locationType",
    "databaseProvider", "errorCode", "sqlState",
}  # fmt: skip


def masked(value: Any, key: str = "") -> Any:
    """`value` with every string replaced that isn't known to be harmless."""
    if isinstance(value, dict):
        return {k: masked(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [masked(v, key) for v in value]
    if isinstance(value, str) and key not in PLAIN:
        return f"<text of {len(value)}>"
    # `smkId`, a number, names a key.
    return "<number>" if key == "smkId" else value


def parameters(sent: dict[str, Any]) -> dict[str, Any]:
    """Session parameters: a text could be the account's own, so only formats and usual time zones keep theirs."""
    zones = ("America/Los_Angeles", "UTC")
    return {k: v if k.endswith("_FORMAT") or v in zones else masked(v) for k, v in sorted(sent.items())}


def by_name(data: dict[str, Any]) -> dict[str, Any]:
    return {p["name"]: p["value"] for p in data.get("parameters") or []}


def connect_and_listen(args: argparse.Namespace, **limits: Any) -> tuple[Any, dict[str, Any]]:
    """A connection, and the data of the answer that logged it in."""
    logins: list[dict[str, Any]] = []
    post = SnowflakeRestful._post_request

    def listen(self: Any, url: str, *rest: Any, **kwargs: Any) -> Any:
        answer = post(self, url, *rest, **kwargs)
        if "login-request" in url and isinstance(answer, dict) and answer.get("success"):
            logins.append(answer.get("data") or {})
        return answer

    SnowflakeRestful._post_request = listen
    try:
        conn = connect(args, **limits)
    finally:
        SnowflakeRestful._post_request = post
    return conn, logins[-1] if logins else {}


# Roles that every account has.
SYSTEM_ROLES = {"ACCOUNTADMIN", "ORGADMIN", "PUBLIC", "SECURITYADMIN", "SYSADMIN", "USERADMIN"}


# The type and the text of a value for a `?`.
Bind = tuple[str, str | None]


class Recorder:
    def __init__(self, conn: Any, out: Any) -> None:
        self.conn, self.out = conn, out
        self.raw: Any = None
        self.names: dict[str, str] = {}
        send = conn.cmd_query

        def cmd_query(*args: Any, **kwargs: Any) -> Any:
            self.raw = None
            self.raw = send(*args, **kwargs)
            return self.raw

        conn.cmd_query = cmd_query

    def hide(self, name: str | None, shown: str) -> None:
        if name:
            self.names[name] = shown

    def clean(self, value: Any) -> Any:
        """`value` with the names replaced in every string of it."""
        if isinstance(value, dict):
            return {k: self.clean(v) for k, v in value.items()}
        if isinstance(value, (list, tuple)):
            return [self.clean(v) for v in value]
        if value is None or isinstance(value, (bool, int, float)):
            return value
        text = str(value)
        for name in sorted(self.names, key=len, reverse=True):
            text = re.sub(rf"(?<!\w){re.escape(name)}(?!\w)", lambda _, n=name: self.names[n], text, flags=re.IGNORECASE)
        return text

    def own_roles(self, value: Any) -> Any:
        """The answer of CURRENT_SECONDARY_ROLES(), which lists all roles of the user, without those of the account."""
        try:
            answer = json.loads(value)
            roles = answer["roles"].split(",")
        except (TypeError, ValueError, KeyError, AttributeError):
            return masked(value)
        known = {*SYSTEM_ROLES, *(n.upper() for n, shown in self.names.items() if shown.startswith("ROLE_"))}
        answer["roles"] = ",".join(r if r.strip().upper() in known or not r else "<ROLE>" for r in roles)
        return json.dumps(answer)

    def write(self, part: str, line: dict[str, Any]) -> None:
        self.out.write(json.dumps(self.clean({"part": part, **line}), ensure_ascii=False) + "\n")
        self.out.flush()

    def run(
        self, part: str, sql: str, *, describe: bool = False, files: Path | None = None, binds: list[Bind] | None = None, many: list[tuple[Any, ...]] | None = None
    ) -> None:
        """Runs one statement and writes its answer, or its error."""
        cur = self.conn.cursor()
        line: dict[str, Any] = {"sql": sql, "describe": describe}
        if binds:
            line["binds"] = binds
        if many:
            line["many"] = many
        moves_files = sql.startswith(("PUT ", "GET "))
        self.raw = None
        try:
            if describe:
                line["columns"] = [(c.name, c.type_code) for c in cur.describe(sql) or []]
            else:
                if many:
                    # Every answer sets it again, to the server's value.
                    self.conn._session_parameters["CLIENT_STAGE_ARRAY_BINDING_THRESHOLD"] = 1
                    cur.executemany(sql, many)
                else:
                    cur.execute(sql, binds)
                line["columns"] = [(c.name, c.type_code) for c in cur.description or []]
                line["rows"] = [list(row) for row in cur.fetchall()]
                line["rowcount"] = cur.rowcount
                if moves_files and line["columns"][-1:] and line["columns"][-1][0] == "message":
                    # The driver's own words about a transfer.
                    for row in line["rows"]:
                        row[-1] = masked(row[-1])
                if "CURRENT_SECONDARY_ROLES" in sql:
                    line["rows"] = [[*row[:-1], self.own_roles(row[-1])] for row in line["rows"]]
        except Exception as e:  # noqa: BLE001  the driver's own failure is an answer too
            # Its text can hold a signed URL, so only its kind is kept.
            line["driver_error"] = {"kind": type(e).__name__, "errno": getattr(e, "errno", None)}
        finally:
            cur.close()
        raw = self.raw if isinstance(self.raw, dict) else {}
        data = raw.get("data") or {}
        if raw and not raw.get("success"):
            line.pop("driver_error", None)
            line["error"] = {"code": raw.get("code"), "sqlstate": data.get("sqlState"), "message": raw.get("message")}
        line["statement_type_id"] = data.get("statementTypeId")
        if moves_files:
            line["data"] = masked({k: v for k, v in data.items() if k not in {"rowset", "rowtype", "parameters"}})
        if files is not None:
            line["files"] = sorted(str(p.relative_to(files)) for p in files.rglob("*") if p.is_file())
        self.write(part, line)
        if not raw:
            raise Lost(f"no answer to `{self.clean(sql)}`")


def stages(rec: Recorder, tmp: Path) -> None:
    src, one = tmp / "src", tmp / "src" / "a.csv"
    src.mkdir()
    # One name per directory of the stage: the driver writes all files of a GET
    # into one directory, at the same time.
    two, three = src / "b.csv", src / "c.csv"
    for path in (one, two, three):
        path.write_text("1,one\n2,two\n")
    rec.hide(str(tmp), "/tmp/rec")

    def run(sql: str, **kwargs: Any) -> None:
        rec.run("stages", sql, **kwargs)

    def get(sql: str) -> None:
        out = tmp / f"out{secrets.token_hex(3)}"
        out.mkdir()
        rec.hide(str(out), "/tmp/rec/out")
        run(sql.replace("OUT", f"file://{out}"), files=out)

    run("CREATE STAGE s")
    run("CREATE TABLE t (id NUMBER, name VARCHAR)")
    run(f"PUT file://{one} @s")
    run(f"PUT 'file://{one}' @s")
    run(f"PUT file://{one} @s OVERWRITE = TRUE AUTO_COMPRESS = FALSE")
    run(f"PUT file://{two} @s/dir")
    run(f"PUT file://{two} @s/dir/")
    run(f"PUT file://{three} @s/other/")
    run(f"PUT file://{one} @no_such_stage")
    for option in ("PARALLEL = 0", "PARALLEL = 100", "OVERWRITE = maybe", "SOURCE_COMPRESSION = rar", "COLOR = red"):
        run(f"PUT file://{one} @s {option}")
    run(f"PUT file://{tmp}/nothing*.csv @s")
    # Whose backslashes are these? No such file exists, the server answers first.
    run("PUT 'file://C:\\\\temp\\\\x.csv' @s")
    run("LIST @s")
    get("GET @s OUT")
    get("GET @s/dir OUT")
    get("GET @s/dir/b.csv.gz OUT")
    get("GET @s/nothing OUT")
    get("GET @s OUT PATTERN = '.*[.]gz'")
    get("GET @s/dir OUT PATTERN = 'b.*'")
    get("GET @s OUT PARALLEL = 0")
    get("GET @s OUT PARALLEL = 100")
    # Here, because no GET may find two files of one name.
    run(f"PUT 'file://{one}' ?", binds=[("TEXT", "@s/bound/")])
    run("COPY INTO t FROM @s/dir/", describe=True)
    run("SELECT COUNT(*) FROM t")
    run("COPY INTO t FROM @s/dir/")
    two.write_text("1,one\n2,two\n3,three\n")
    run(f"PUT file://{two} @s/dir/ OVERWRITE = TRUE")
    run("COPY INTO t FROM @s/dir/")
    run("COPY INTO @s/unload/ FROM t")
    run("REMOVE @s/other/")
    run("SHOW TERSE STAGES")


def session(rec: Recorder, db: str, login: dict[str, Any], again: Callable[[], Any]) -> None:
    """What the server tells a driver about its session, and what the driver does with it."""
    rec.write("session", {"login": sorted(login), "parameters": parameters(by_name(login))})
    rec.run("session", "CREATE TABLE c (id INT)")
    for value in ("FALSE", "TRUE"):
        sql = f"ALTER SESSION SET AUTOCOMMIT = {value}"
        rec.run("session", sql)
        data = (rec.raw or {}).get("data") or {}
        rec.write("session", {"parameters_after": sql, "parameters": parameters(by_name(data))})
    # Does the end of a `with` block commit a transaction that is still open?
    line: dict[str, Any] = {"with_block": ["BEGIN", "INSERT INTO c VALUES (1)"]}
    try:
        with again() as conn:
            scalar(conn, "BEGIN")
            scalar(conn, f"INSERT INTO {db}.PUBLIC.c VALUES (1)")
    except Exception as e:  # noqa: BLE001  the other parts must go on
        line["driver_error"] = {"kind": type(e).__name__, "errno": getattr(e, "errno", None)}
    rec.write("session", line)
    rec.run("session", "SELECT COUNT(*) FROM c")


def binds(rec: Recorder) -> None:
    def run(sql: str, *values: Bind) -> None:
        rec.run("binds", sql, binds=list(values))

    texts = {
        "VARIANT": ['{"b": 1, "a": [1.50, null]}', "7", '"x"', "plain text", "", "null", None],
        "OBJECT": ['{"b": 1, "a": 2}', "[1]", "7", None],
        "ARRAY": ["[1, 2]", '{"a": 1}', "7", None],
    }
    rec.run("binds", "CREATE TABLE b (id INT, v VARIANT, o OBJECT, a ARRAY)")
    for kind, values in texts.items():
        column = kind[0].lower()
        for value in values:
            bind = (kind, value)
            # One at a time: an error of one would hide the others.
            for expression in ("?", "TYPEOF(?::VARIANT)", "SYSTEM$TYPEOF(?)"):
                run(f"SELECT {expression}", bind)
            run(f"INSERT INTO b (id, {column}) VALUES (1, ?)", bind)
            run(f"INSERT INTO b (id, {column}) SELECT 2, ?", bind)
    # Other types for a semi-structured column, and the other way around.
    for bind in (("TEXT", '{"a": 1}'), ("FIXED", "7"), ("BOOLEAN", "true"), ("REAL", "1.5")):
        run("INSERT INTO b (id, v) VALUES (3, ?)", bind)
        run("INSERT INTO b (id, v) SELECT 4, ?", bind)
        run("INSERT INTO b (id, v) SELECT 5, PARSE_JSON(?)", bind)
    run("INSERT INTO b (id) VALUES (?)", ("VARIANT", "6"))
    run("SELECT ?:a", ("VARIANT", '{"a": 1}'))
    run("SELECT ?[0]", ("ARRAY", "[5]"))
    run("SELECT ? = 1", ("VARIANT", "1"))
    run("SELECT COUNT(*) FROM b WHERE v = ?", ("VARIANT", "7"))
    rec.run("binds", "SELECT id, v, TYPEOF(v), o, a FROM b ORDER BY id, v::VARCHAR, o::VARCHAR, a::VARCHAR")


# What the drivers send for a value of each type (#1013, read from their requests
# against snowmock): DATE in milliseconds since 1970, TIME in nanoseconds since
# midnight, BINARY in hexadecimal, timestamps in nanoseconds, and for a
# TIMESTAMP_TZ the offset in minutes plus 1440 after a space. ANY is a NULL
# without a type.
NANOS = "1714959489123456000"
SINGLES: list[tuple[Bind, str, str]] = [
    # The bind, the column of its own type, a column of another type.
    (("DATE", "-86400000"), "d", "ntz"),
    (("TIME", "11045500000000"), "t", "s"),
    (("BINARY", "00FF"), "b", "s"),
    (("ANY", None), "d", "b"),
    (("TIMESTAMP_NTZ", NANOS), "ntz", "d"),
    (("TIMESTAMP_LTZ", NANOS), "ltz", "ntz"),
    (("TIMESTAMP_TZ", f"{NANOS} 1770"), "tz", "ntz"),
    # Without an offset, as the connector 5.x can send it (#221).
    (("TIMESTAMP_TZ", NANOS), "tz", "ntz"),
    # A second after 1970.
    (("TIMESTAMP_NTZ", "1000000000"), "ntz", "d"),
]

# One value per row, one INSERT per line: a value that is refused loses the others
# of its line. Near 1970, where a number read by its size is taken for seconds,
# and apart from them those far from it.
ARRAYS: list[tuple[str, str, list[str | None]]] = [
    # The column, its bind type, the values.
    ("d", "DATE", ["-86400000", "86400000", "1704153600000", None]),
    ("d", "DATE", ["-62135596800000"]),
    ("d", "DATE", ["253402214400000"]),
    # Only NULLs, which the connector sends as ANY.
    ("d", "ANY", [None, None]),
    ("t", "TIME", ["0", "11045000000000", "32400000000000", "86399999999000", None]),
    ("b", "BINARY", ["00FF", "3132", "", None]),
    ("ntz", "TIMESTAMP_NTZ", ["1000000000", NANOS, None]),
    ("ntz", "TIMESTAMP_NTZ", ["-1000000000"]),
    ("ltz", "TIMESTAMP_LTZ", ["1000000000", NANOS, None]),
    ("tz", "TIMESTAMP_TZ", ["1000000000 1770", f"{NANOS} 1770", None]),
    ("tz", "TIMESTAMP_TZ", [NANOS]),
]


def typed_binds(rec: Recorder) -> None:
    """Binds of dates, times, bytes and timestamps, single and in inline arrays (#1013, #1014)."""

    def run(sql: str, *values: Any) -> None:
        rec.run("typed-binds", sql, binds=list(values) or None)

    stored = (
        "SELECT id, d::VARCHAR, TO_VARCHAR(t, 'HH24:MI:SS.FF9'), b::VARCHAR, "
        "TO_VARCHAR(ntz, 'YYYY-MM-DD HH24:MI:SS.FF9'), TO_VARCHAR(ltz, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM'), "
        "TO_VARCHAR(tz, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM'), s FROM {} ORDER BY id"
    )
    columns = "(id INT, d DATE, t TIME(9), b BINARY, ntz TIMESTAMP_NTZ, ltz TIMESTAMP_LTZ, tz TIMESTAMP_TZ, s VARCHAR)"
    # Not UTC, so a wall clock and an instant don't look alike.
    run("ALTER SESSION SET TIMEZONE = 'America/Los_Angeles'")
    run(f"CREATE TABLE tb {columns}")
    for i, (bind, own, other) in enumerate(SINGLES):
        run("SELECT ?", bind)
        # Text from the server, should the connector fail on the value itself.
        run("SELECT TO_VARCHAR(?)", bind)
        run("SELECT SYSTEM$TYPEOF(?)", bind)
        run(f"INSERT INTO tb (id, {own}) VALUES ({2 * i}, ?)", bind)
        run(f"INSERT INTO tb (id, {other}) VALUES ({2 * i + 1}, ?)", bind)
    # The Go driver keeps the time of day in a DATE.
    run("SELECT ?", ("DATE", "-3600000"))
    run(stored.format("tb"))
    # Arrays in the request: with the own type, then as TEXT, which is what the
    # connector 4.x sends for a column that has a None among its values (#1014).
    for text in (False, True):
        table = "ta_text" if text else "ta"
        run(f"CREATE TABLE {table} {columns}")
        for n, (column, kind, values) in enumerate(ARRAYS):
            ids: list[Bind] = [("FIXED", str(100 * n + row)) for row in range(len(values))]
            run(
                f"INSERT INTO {table} (id, {column}) VALUES (?, ?)",
                ids,
                [("TEXT" if text else kind, value) for value in values],
            )
        run(stored.format(table))
    run("ALTER SESSION SET TIMEZONE = 'UTC'")


def staged_binds(rec: Recorder) -> None:
    """Array binds that the driver uploads to a stage, however few they are (#91)."""

    def run(sql: str, **kwargs: Any) -> None:
        rec.run("staged-binds", sql, **kwargs)

    run("CREATE TABLE sb (id INT, s VARCHAR, d DATE, ts TIMESTAMP_NTZ, n NUMBER(5, 2))")
    insert = "INSERT INTO sb VALUES (?, ?, ?, ?, ?)"
    at = dt.datetime(2026, 12, 25, 6, 7, 8, 123456)
    run(
        insert,
        many=[
            (1, 'a "b", \\ c', dt.date(2026, 12, 25), at, "1.255"),
            (2, "\\N", dt.date(1970, 1, 2), dt.datetime(1970, 1, 1, 0, 0, 1), None),
            (3, "", dt.date(1969, 12, 31), dt.datetime(1969, 12, 31, 23, 59, 59), "0"),
            (4, None, dt.date(3000, 1, 1), None, None),
        ],
    )
    run("LIST @SYSTEMBIND")
    run("SELECT id, s, d::VARCHAR, ts::VARCHAR, n FROM sb ORDER BY id")
    # A value that doesn't convert, too few binds and too many.
    run(insert, many=[(5, "x", None, None, "1"), (6, "x", None, None, "no number")])
    run(insert, many=[(7, "x")])
    run("INSERT INTO sb (id) VALUES (?)", many=[(8, "x")])
    run("INSERT INTO sb (id, n) SELECT ?, ?", many=[(9, "1"), (10, "2")])
    run("SELECT COUNT(*) FROM sb")
    run("CREATE TABLE sb_more (id INT, t TIME(9), b BINARY)")
    run(
        "INSERT INTO sb_more VALUES (?, ?, ?)",
        many=[
            (1, dt.time(0, 0), b"\x00\xff"),
            (2, dt.time(3, 4, 5, 500000), b"12"),
            (3, dt.time(23, 59, 59, 999999), b""),
            (4, None, None),
        ],
    )
    run("SELECT id, TO_VARCHAR(t, 'HH24:MI:SS.FF9'), b::VARCHAR FROM sb_more ORDER BY id")
    staged_epoch(run)


def staged_epoch(run: Callable[..., None]) -> None:
    """Dates and the three timestamp types near 1970 from a bind stage, where
    the driver writes a number that could be read as seconds (#1015)."""
    days = [dt.date(1969, 12, 31), dt.date(1970, 1, 1), dt.date(1970, 1, 2), dt.date(1970, 6, 1), dt.date(2001, 9, 9)]
    rows: list[tuple[Any, ...]] = []
    for i, day in enumerate(days):
        # The last second of the first day, midnight of the others.
        clock = dt.time(23, 59, 59) if day.year == 1969 else dt.time(0, 0)
        wall = dt.datetime.combine(day, clock)
        instant = wall.replace(tzinfo=dt.UTC)
        rows.append((i, day, ("TIMESTAMP_NTZ", wall), ("TIMESTAMP_LTZ", instant), ("TIMESTAMP_TZ", instant)))
    # A None in each column.
    rows.append((len(days), None, ("TIMESTAMP_NTZ", None), ("TIMESTAMP_LTZ", None), ("TIMESTAMP_TZ", None)))
    run("CREATE TABLE sb_epoch (id INT, d DATE, ntz TIMESTAMP_NTZ, ltz TIMESTAMP_LTZ, tz TIMESTAMP_TZ)")
    run("INSERT INTO sb_epoch VALUES (?, ?, ?, ?, ?)", many=rows)
    run(
        "SELECT id, TO_VARCHAR(d, 'YYYY-MM-DD'), TO_VARCHAR(ntz, 'YYYY-MM-DD HH24:MI:SS.FF9'), "
        "TO_VARCHAR(ltz, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM'), "
        "TO_VARCHAR(tz, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM') FROM sb_epoch ORDER BY id"
    )


def grants(rec: Recorder, db: str, first: str) -> None:
    a, b = f"{db}_A", f"{db}_B"
    schema = f"{db}.PUBLIC"

    def run(*statements: str) -> None:
        for sql in statements:
            rec.run("grants", sql)

    run(f"CREATE ROLE {a}", f"CREATE ROLE {b}", f"GRANT ROLE {a} TO ROLE {first}", f"GRANT ROLE {b} TO ROLE {first}")
    for role in (a, b):
        run(f"GRANT USAGE ON DATABASE {db} TO ROLE {role}", f"GRANT USAGE ON SCHEMA {schema} TO ROLE {role}")
    # A privilege that was granted on: REVOKE with and without CASCADE.
    run(
        "USE SECONDARY ROLES NONE",
        f"CREATE TABLE {schema}.g (id INT)",
        f"GRANT SELECT ON TABLE {schema}.g TO ROLE {a} WITH GRANT OPTION",
        f"USE ROLE {a}",
        f"GRANT SELECT ON TABLE {schema}.g TO ROLE {b}",
        f"USE ROLE {first}",
        f"SHOW GRANTS ON TABLE {schema}.g",
        f"REVOKE SELECT ON TABLE {schema}.g FROM ROLE {a}",
        f"REVOKE SELECT ON TABLE {schema}.g FROM ROLE {a} RESTRICT",
        f"REVOKE GRANT OPTION FOR SELECT ON TABLE {schema}.g FROM ROLE {a}",
        f"SHOW GRANTS ON TABLE {schema}.g",
        f"REVOKE SELECT ON TABLE {schema}.g FROM ROLE {a} CASCADE",
        f"SHOW GRANTS ON TABLE {schema}.g",
    )
    # Future grants, ownership among them.
    run(
        f"GRANT SELECT ON FUTURE TABLES IN SCHEMA {schema} TO ROLE {a}",
        f"GRANT SELECT, INSERT ON FUTURE TABLES IN SCHEMA {schema} TO ROLE {b} WITH GRANT OPTION",
        f"GRANT ALL ON FUTURE TABLES IN DATABASE {db} TO ROLE {b}",
        f"GRANT USAGE ON FUTURE SCHEMAS IN DATABASE {db} TO ROLE {a}",
        f"GRANT OWNERSHIP ON FUTURE TABLES IN SCHEMA {schema} TO ROLE {a}",
        f"GRANT OWNERSHIP ON FUTURE TABLES IN SCHEMA {schema} TO ROLE {b}",
        f"SHOW FUTURE GRANTS IN SCHEMA {schema}",
        f"SHOW FUTURE GRANTS IN DATABASE {db}",
        f"SHOW FUTURE GRANTS TO ROLE {a}",
        f"CREATE TABLE {schema}.f (id INT)",
        f"SHOW GRANTS ON TABLE {schema}.f",
        f"REVOKE OWNERSHIP ON FUTURE TABLES IN SCHEMA {schema} FROM ROLE {b}",
        f"REVOKE SELECT, INSERT ON FUTURE TABLES IN SCHEMA {schema} FROM ROLE {b}",
        f"REVOKE SELECT ON FUTURE TABLES IN SCHEMA {schema} FROM ROLE {b}",
        f"SHOW FUTURE GRANTS IN SCHEMA {schema}",
    )
    # Secondary roles.
    current = "SELECT CURRENT_ROLE(), CURRENT_SECONDARY_ROLES()"
    for choice in ("ALL", "NONE", a, f"{a}, {b}", f"ALL, {a}", f"{db}_MISSING"):
        run(f"USE SECONDARY ROLES {choice}", current)
    for choice in ("ALL", f"{a}, {b}"):
        run(f"USE SECONDARY ROLES {choice}", f"USE ROLE {b}", current, f"USE ROLE {first}", current)
    # A role that is renamed or dropped, with what it owns and granted. In a
    # schema without future grants on tables, which would give it the table.
    later = f"{db}.LATER"
    run(
        "USE SECONDARY ROLES NONE",
        f"REVOKE ALL ON FUTURE TABLES IN DATABASE {db} FROM ROLE {b}",
        f"CREATE SCHEMA {later}",
        f"SHOW GRANTS ON SCHEMA {later}",
        f"CREATE TABLE {later}.r (id INT)",
        f"GRANT SELECT ON TABLE {later}.r TO ROLE {a} WITH GRANT OPTION",
        f"USE ROLE {a}",
        f"GRANT SELECT ON TABLE {later}.r TO ROLE {b}",
        f"USE ROLE {first}",
        f"ALTER ROLE {a} RENAME TO {db}_C",
        f"SHOW GRANTS ON TABLE {later}.r",
        f"GRANT OWNERSHIP ON TABLE {later}.r TO ROLE {db}_C COPY CURRENT GRANTS",
        f"SHOW GRANTS ON TABLE {later}.r",
        f"DROP ROLE {db}_C",
        f"SHOW GRANTS ON TABLE {later}.r",
    )


# `arrow` first: a part that loses the server ends the run.
PARTS = ("arrow", "slow", "stages", "session", "binds", "typed-binds", "staged-binds", "rest", "grants")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--connection", help="name in connections.toml")
    target.add_argument("--host", help="host of a running snowmock; given, no Snowflake account is used")
    parser.add_argument("--any-warehouse-size", action="store_true", help="run on a warehouse larger than X-Small")
    parser.add_argument("--port", type=int, default=8080)
    parser.add_argument("--part", choices=PARTS, action="append", help="default: all")
    parser.add_argument("--out", type=Path, help="default: recordings/<UTC date>-driver.jsonl")
    args = parser.parse_args()
    args.protocol = "http"
    today = dt.datetime.now(dt.UTC).date().isoformat()
    path = args.out or Path(__file__).resolve().parents[2] / "recordings" / f"{today}-driver.jsonl"
    if path.exists():
        parser.error(f"{path} exists; move it away or name another file with --out")
    path.parent.mkdir(exist_ok=True)

    def stop(signum: int, _frame: Any) -> None:
        raise Interrupted(signal.Signals(signum).name)

    for name in ("SIGTERM", "SIGHUP"):
        if hasattr(signal, name):
            signal.signal(getattr(signal, name), stop)

    # Seconds. The driver also cancels a statement that runs longer, so this is
    # well above what any of them takes with a warehouse that has to resume.
    limits = {"network_timeout": 120}
    snowflake.connector.paramstyle = "qmark"
    conn, login = connect_and_listen(args, **limits)
    if not args.host:
        check_warehouse(conn, args.any_warehouse_size)
    scalar(conn, "ALTER SESSION SET TIMEZONE = 'UTC'")

    def secret(sql: str) -> str | None:
        try:
            return scalar(conn, sql)
        except Exception:
            # snowmock lacks some of these. An account has them all, and a name
            # that can't be hidden ends the run.
            if args.host:
                return None
            raise

    db = f"SNOWMOCK_RECORD_{secrets.token_hex(4).upper()}"
    first = conn.role
    if not first:
        sys.exit("The connection has no role. Name one in connections.toml (role = ...).")
    hidden = [
        (conn.account, "<ACCOUNT>"),
        (conn.host.split(".")[0], "<ACCOUNT>"),
        (secret("SELECT CURRENT_ACCOUNT()"), "<ACCOUNT>"),
        (secret("SELECT CURRENT_ACCOUNT_NAME()"), "<ACCOUNT>"),
        (secret("SELECT CURRENT_ORGANIZATION_NAME()"), "<ORGANIZATION>"),
        (conn.user, "<USER>"),
        (secret("SELECT CURRENT_USER()"), "<USER>"),
        (secret("SELECT CURRENT_WAREHOUSE()"), "<WAREHOUSE>"),
        (None if first.upper() in SYSTEM_ROLES else first, "ROLE_FIRST"),
        (db, "REC"),
        *((f"{db}_{r}", f"ROLE_{r}") for r in "ABC"),
        (f"{db}_REST", "REC_REST"),
    ]
    chosen = args.part or list(PARTS)
    undo = [f"USE ROLE {quoted(first)}", f"DROP DATABASE IF EXISTS {db}"]
    if "rest" in chosen:
        undo.append(f"DROP DATABASE IF EXISTS {db}_REST")
    if "grants" in chosen:
        undo += [f"DROP ROLE IF EXISTS {db}_{r}" for r in "ABC"]
    print("If this is cut off, these statements clean up:", *(f"  {s};" for s in undo), sep="\n")
    with tempfile.TemporaryDirectory() as tmp, path.open("x", encoding="utf-8") as out:
        parts: dict[str, Callable[[Recorder], None]] = {
            "arrow": arrow,
            "slow": slow,
            "stages": lambda rec: stages(rec, Path(tmp).resolve()),
            "session": lambda rec: session(rec, db, login, lambda: connect(args, **limits)),
            "binds": binds,
            "typed-binds": typed_binds,
            "staged-binds": staged_binds,
            "rest": lambda rec: rest(rec, db, f"{db}_REST"),
            "grants": lambda rec: grants(rec, db, quoted(first)),
        }
        complete = lost = False
        try:
            rec = Recorder(conn, out)
            for name, shown in hidden:
                rec.hide(name, shown)
            rec.write(
                "about", {"version": scalar(conn, "SELECT CURRENT_VERSION()"), "connector": snowflake.connector.__version__}
            )
            scalar(conn, f"CREATE DATABASE {db}")
            scalar(conn, f"USE SCHEMA {db}.PUBLIC")
            for name in sorted(chosen, key=PARTS.index):
                print(f"recording {name} ...")
                parts[name](rec)
            complete = True
        except (Lost, Interrupted, KeyboardInterrupt) as e:
            lost = isinstance(e, Lost)
            print(f"stopped: {e or type(e).__name__}", file=sys.stderr)
        finally:
            left = undo if lost else clean_up(conn, undo)
            if left:
                print("trying again on a new connection ...", file=sys.stderr)
                try:
                    left = clean_up(connect(args, **limits), undo)
                except BaseException as e:  # noqa: BLE001  the list below must be printed
                    print(f"could not connect ({type(e).__name__})", file=sys.stderr)
            if left:
                print("\n!!! Not cleaned up. Please run these yourself:", *(f"    {s};" for s in left), sep="\n", file=sys.stderr)
    print(f"wrote {path}{'' if complete else ' (incomplete)'}")
    return 0 if complete and not left else 2


def quoted(name: str) -> str:
    """`name` as SQL writes it."""
    return name if re.fullmatch(r"[A-Z_][A-Z0-9_$]*", name) else '"' + name.replace('"', '""') + '"'


def clean_up(conn: Any, statements: list[str]) -> list[str]:
    """Runs `statements` whatever happens to one of them, and returns those that failed."""
    left = []
    for sql in statements:
        try:
            scalar(conn, sql)
        except BaseException as e:  # noqa: BLE001  a second Ctrl-C must not leave the rest behind
            print(f"`{sql}` failed ({type(e).__name__} {getattr(e, 'errno', '')})", file=sys.stderr)
            left.append(sql)
    try:
        conn.close()
    except BaseException:  # noqa: BLE001, S110  what is left must still be printed
        pass
    return left


if __name__ == "__main__":
    sys.exit(main())
