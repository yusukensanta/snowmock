#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# # The last version written in Python: from 5.0 on, a native core reads the
# # answers, and a script can't see them.
# dependencies = ["snowflake-connector-python>=4,<5"]
# ///
"""Records what record.py can't: PUT and GET, which only a driver can run, and
grants between roles, which need roles of their own (#407).

Prints one JSON line per statement. Everything it creates has a random name and
is dropped at the end. See README.md in this directory.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import secrets
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

import snowflake.connector
from snowflake.connector.errors import Error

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

    def clean(self, text: str) -> str:
        for name in sorted(self.names, key=len, reverse=True):
            text = re.sub(rf"(?<!\w){re.escape(name)}(?!\w)", lambda _, n=name: self.names[n], text, flags=re.IGNORECASE)
        # A failed transfer names its URL, which can be a signed one.
        return re.sub(r"https?://[^\s\"'\\]+", "<URL>", text)

    def write(self, part: str, line: dict[str, Any]) -> None:
        text = json.dumps({"part": part, **line}, default=str, ensure_ascii=False)
        self.out.write(self.clean(text) + "\n")
        self.out.flush()

    def run(self, part: str, sql: str, *, describe: bool = False, files: Path | None = None) -> None:
        """Runs one statement and writes its answer, or its error."""
        cur = self.conn.cursor()
        line: dict[str, Any] = {"sql": sql, "describe": describe}
        self.raw = None
        try:
            if describe:
                line["columns"] = [(c.name, c.type_code) for c in cur.describe(sql) or []]
            else:
                cur.execute(sql)
                line["columns"] = [(c.name, c.type_code) for c in cur.description or []]
                line["rows"] = cur.fetchall()
                line["rowcount"] = cur.rowcount
        except Error as e:
            line["error"] = {"errno": e.errno, "sqlstate": e.sqlstate, "message": e.raw_msg or e.msg}
        except Exception as e:  # noqa: BLE001  the driver's own failure is an answer too
            line["error"] = {"kind": type(e).__name__, "message": str(e)}
        finally:
            cur.close()
        data = (self.raw or {}).get("data") or {}
        line["statement_type_id"] = data.get("statementTypeId")
        if data.get("command") or sql.startswith(("PUT ", "GET ")):
            line["data"] = masked({k: v for k, v in data.items() if k not in {"rowset", "rowtype", "parameters"}})
        if files is not None:
            line["files"] = sorted(str(p.relative_to(files)) for p in files.rglob("*") if p.is_file())
        self.write(part, line)


def stages(rec: Recorder, tmp: Path) -> None:
    src, one = tmp / "src", tmp / "src" / "a.csv"
    src.mkdir()
    one.write_text("1,one\n2,two\n")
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
    run(f"PUT file://{one} @s/dir")
    run(f"PUT file://{one} @s/dir/")
    run(f"PUT file://{one} @s/other/")
    run(f"PUT file://{one} @no_such_stage")
    for option in ("PARALLEL = 0", "PARALLEL = 100", "OVERWRITE = maybe", "SOURCE_COMPRESSION = rar", "COLOR = red"):
        run(f"PUT file://{one} @s {option}")
    run(f"PUT file://{tmp}/nothing*.csv @s")
    run("LIST @s")
    get("GET @s OUT")
    get("GET @s/dir OUT")
    get("GET @s/dir/a.csv.gz OUT")
    get("GET @s/nothing OUT")
    get("GET @s OUT PATTERN = '.*[.]gz'")
    get("GET @s/dir OUT PATTERN = 'a.*'")
    get("GET @s OUT PARALLEL = 0")
    get("GET @s OUT PARALLEL = 100")
    run("COPY INTO t FROM @s/dir/", describe=True)
    run("SELECT COUNT(*) FROM t")
    run("COPY INTO t FROM @s/dir/")
    one.write_text("1,one\n2,two\n3,three\n")
    run(f"PUT file://{one} @s/dir/ OVERWRITE = TRUE")
    run("COPY INTO t FROM @s/dir/")
    run("COPY INTO @s/unload/ FROM t")
    run("REMOVE @s/other/")
    run("SHOW TERSE STAGES")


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
    # A role that is renamed or dropped, with what it owns and granted.
    run(
        "USE SECONDARY ROLES NONE",
        f"CREATE TABLE {schema}.r (id INT)",
        f"GRANT SELECT ON TABLE {schema}.r TO ROLE {a} WITH GRANT OPTION",
        f"USE ROLE {a}",
        f"GRANT SELECT ON TABLE {schema}.r TO ROLE {b}",
        f"USE ROLE {first}",
        f"ALTER ROLE {a} RENAME TO {db}_C",
        f"SHOW GRANTS ON TABLE {schema}.r",
        f"GRANT OWNERSHIP ON TABLE {schema}.r TO ROLE {db}_C COPY CURRENT GRANTS",
        f"SHOW GRANTS ON TABLE {schema}.r",
        f"DROP ROLE {db}_C",
        f"SHOW GRANTS ON TABLE {schema}.r",
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--connection", help="name in connections.toml")
    parser.add_argument("--host", help="host:port of a local snowmock instead of the account")
    parser.add_argument("--part", choices=("stages", "grants"), action="append", help="default: both")
    parser.add_argument("--out", type=Path, help="default: recordings/<UTC date>-driver.jsonl")
    args = parser.parse_args()
    if args.host:
        host, _, port = args.host.partition(":")
        conn = snowflake.connector.connect(
            account="local", user="local", password="local", host=host, port=int(port or 8080), protocol="http"
        )
    else:
        conn = snowflake.connector.connect(connection_name=args.connection)
    today = dt.datetime.now(dt.UTC).date().isoformat()
    path = args.out or Path(__file__).resolve().parents[2] / "recordings" / f"{today}-driver.jsonl"
    path.parent.mkdir(exist_ok=True)

    def scalar(sql: str) -> Any:
        return conn.cursor().execute(sql).fetchone()[0]

    def cleanup(statements: list[str]) -> bool:
        ok = True
        for sql in statements:
            try:
                conn.cursor().execute(sql)
            except Error as e:
                ok = False
                print(f"could not run `{sql};` ({e.errno}). Please run it by hand.", file=sys.stderr)
        return ok

    db = f"SNOWMOCK_RECORD_{secrets.token_hex(4).upper()}"
    first = conn.role or scalar("SELECT CURRENT_ROLE()")
    undo = [f"USE ROLE {first}", f"DROP DATABASE IF EXISTS {db}"]
    parts: dict[str, Callable[[Recorder], None]] = {}
    with tempfile.TemporaryDirectory() as tmp:
        parts["stages"] = lambda rec: stages(rec, Path(tmp).resolve())
        parts["grants"] = lambda rec: grants(rec, db, first)
        chosen = args.part or list(parts)
        if "grants" in chosen:
            undo += [f"DROP ROLE IF EXISTS {db}_{r}" for r in "ABC"]
        print("If this is interrupted, these statements clean up:", *(f"  {s};" for s in undo), sep="\n")
        try:
            with path.open("x", encoding="utf-8") as out:
                rec = Recorder(conn, out)
                for name, shown in (
                    (conn.account, "<ACCOUNT>"),
                    (conn.user, "<USER>"),
                    (scalar("SELECT CURRENT_ACCOUNT()"), "<ACCOUNT>"),
                    (scalar("SELECT CURRENT_USER()"), "<USER>"),
                    (scalar("SELECT CURRENT_WAREHOUSE()"), "<WAREHOUSE>"),
                    (db, "REC"),
                    (f"{db}_A", "ROLE_A"),
                    (f"{db}_B", "ROLE_B"),
                    (f"{db}_C", "ROLE_C"),
                ):
                    rec.hide(name, shown)
                rec.write("about", {"version": scalar("SELECT CURRENT_VERSION()"), "connector": snowflake.connector.__version__})
                conn.cursor().execute(f"CREATE DATABASE {db}")
                conn.cursor().execute(f"USE SCHEMA {db}.PUBLIC")
                for name in chosen:
                    print(f"recording {name} ...")
                    parts[name](rec)
        finally:
            clean = cleanup(undo)
            conn.close()
    print(f"wrote {path}")
    return 0 if clean else 2


if __name__ == "__main__":
    sys.exit(main())
