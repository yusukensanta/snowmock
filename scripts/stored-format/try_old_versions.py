#!/usr/bin/env python3
"""Tries what an older snowmock does with a data directory that a new one wrote.

A change of the stored format should leave an older version with an error for what it
can't read, never with a wrong value or a table that it damages. This shows which:

    cd clients/python && uv sync --locked
    uv run python ../../scripts/stored-format/try_old_versions.py \\
        ../../target/debug/snowmock ~/snowmock-v0.19.0/snowmock [more old binaries]

1. The new version makes the tables of `TABLES`, each once for every statement of
   `WRITES`, in a directory of which the old version gets a copy.
2. Both run the same statements, each on its copy. An answer of the old one that isn't
   the new one's is WRONG.
3. The new version opens what the old one left. A table has to be what the statement
   makes of it where the old one ran it, and what it was where the old one failed.
   Another one is DAMAGED.

It exits with 1 if anything is wrong or damaged. For another change of the format, put
its values in `TABLES`. Only releases are of interest as old versions:
https://github.com/yusukensanta/snowmock/releases
CI runs it against the last one (the `e2e-stored-format` job).
"""

from __future__ import annotations

import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

import snowflake.connector

COLUMNS = "i int, n timestamp_ntz, l timestamp_ltz, z timestamp_tz, d date, s varchar"

NEAR = "(1, '2024-01-01 01:02:03.123456789', '2024-01-01', '2024-01-01 00:00:00 +0100', '2024-01-01', 'a')"
OLDER = "(2, '1999-12-31', '1999-12-31', '1999-12-31 00:00:00 -0500', '1999-12-31', 'b'), (3, null, null, null, null, null)"

# The rows of each table: one INSERT, and so one partition, for each entry.
TABLES = {
    "near only": [NEAR, OLDER],
    "far beside near": [
        NEAR,
        "(4, '9999-12-31', '9999-12-30', '9999-12-30 00:00:00 +0100', '9999-12-31', 'far'), (5, '2024-02-02', '2024-02-02', '2024-02-02 00:00:00 +0100', '2024-02-02', 'c')",
        "(6, '0001-01-02', '0001-01-02', '0001-01-02 00:00:00 +0100', '0001-01-02', 'long ago')",
    ],
    "far in n only": [
        NEAR,
        "(4, '9999-12-31', '2024-03-03', '2024-03-03 00:00:00 +0100', '2024-03-03', 'far')",
    ],
    "far removed again": [
        NEAR,
        "(4, '9999-12-31', '9999-12-30', '9999-12-30 00:00:00 +0100', '9999-12-31', 'far'), (5, '2024-02-02', '2024-02-02', '2024-02-02 00:00:00 +0100', '2024-02-02', 'c')",
    ],
}

# The same with a `VARIANT` as `n`, which a `VALUES` can't have: the row, and its value.
FAR = "'9999-12-31 01:02:03.123456789'::timestamp_ntz"
VARIANTS = {
    "far in a VARIANT": [
        {1: "'2024-01-01 01:02:03.123456789'::timestamp_ntz", 2: "'a text'", 3: "null"},
        {4: FAR, 5: "'2024-02-02'::timestamp_ltz"},
        {6: "'9999-12-30'::timestamp_ltz", 7: "'0001-01-02 00:00:00 +0100'::timestamp_tz"},
    ],
    "far in an array and an object of a VARIANT": [
        {1: "array_construct('2024-01-01'::timestamp_ntz)", 2: "object_construct('a', 1)"},
        {4: f"array_construct({FAR}, 1)", 5: f"object_construct('a', {FAR}, 'b', 2)"},
    ],
    "far removed again from a VARIANT": [
        {1: "'2024-01-01'::timestamp_ntz"},
        {4: FAR, 5: "'2024-02-02'::timestamp_ltz"},
    ],
}

READS = [
    "select count(*) from {t}",
    "select i, d, s from {t} order by i",
    "select i, n from {t} order by i",
    "select i, l from {t} order by i",
    "select i, z from {t} order by i",
    "select i from {t} where n > '2024-01-15' order by i",
    "select i from {t} where n < '1900-01-01' order by i",
    "select i from {t} where l between '2000-01-01' and '2100-01-01' order by i",
    "select i from {t} where z >= '2024-01-01' order by i",
    "select i from {t} where n is null order by i",
    "select max(n) from {t}",
    "select n, count(*) from {t} group by n order by n",
    "select i from {t} where s = 'a'",
]

VARIANT_READS = [
    "select i, typeof(n) from {t} order by i",
    "select i, n::varchar from {t} order by i",
    "select i, n:a, n[0], n[1], n:b from {t} order by i",
    "select i, as_timestamp_ntz(n) from {t} order by i",
    "select i from {t} where n:b = 2 or n[1] = 1 order by i",
    "select i from {t} where n = '2024-01-01 01:02:03.123456789'::timestamp_ntz::variant order by i",
    "select t.i, f.value from {t} t, lateral flatten(t.n) f order by 1, 2",
]

ROW = "7, '2025-05-05', '2025-05-05', '2025-05-05 00:00:00 +0100', '2025-05-05', 'new'"
VARIANT_ROW = ROW.replace("'2025-05-05'", "to_variant('2025-05-05')", 1)

WRITES = {
    "insert": f"insert into {{t}} select {ROW}",
    "update": "update {t} set s = 'x' where i = 1",
    "update all": "update {t} set s = 'x'",
    "delete": "delete from {t} where i = 1",
    "delete far": "delete from {t} where s = 'far'",
    "merge": "merge into {t} using (select 1 k) on i = k when matched then update set s = 'm'",
    "add column": "alter table {t} add column more int",
    "drop column n": "alter table {t} drop column n",
    "copy": "create or replace table {t} as select i, s from {t}",
    "clone": "create table {t}_clone clone {t}",
    "truncate": "truncate table {t}",
    "drop": "drop table {t}",
}


@contextmanager
def session(binary: Path, data: Path) -> Iterator[snowflake.connector.SnowflakeConnection]:
    with socket.socket() as free:
        free.bind(("127.0.0.1", 0))
        port = free.getsockname()[1]
    server = subprocess.Popen(
        [binary, "--host", "127.0.0.1", "--port", str(port), "--data-dir", data],
        env={**os.environ, "SNOWMOCK_LOG": "error"},
        stdout=subprocess.DEVNULL,
    )
    try:
        for _ in range(100):
            try:
                urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1)
                break
            except OSError:
                if server.poll() is not None:
                    raise SystemExit(f"{binary} doesn't start on the directory") from None
                time.sleep(0.1)
        connection = snowflake.connector.connect(
            account="snowmock",
            user="tester",
            password="tester",
            host="127.0.0.1",
            port=port,
            protocol="http",
        )
        connection.cursor().execute("create database if not exists d")
        connection.cursor().execute("use schema d.public")
        connection.cursor().execute("alter session set timezone = 'UTC'")
        # Every digit, for `rows_of`.
        digits = "YYYY-MM-DD HH24:MI:SS.FF9"
        for kind, zone in [("ntz", ""), ("ltz", " TZHTZM"), ("tz", " TZHTZM")]:
            sql = f"alter session set timestamp_{kind}_output_format = '{digits}{zone}'"
            connection.cursor().execute(sql)
        yield connection
        connection.close()
        # One that crashed at a statement answered the later ones with errors, which
        # would pass for refusals.
        if server.poll() is not None:
            raise SystemExit(f"{binary} ended by itself, with status {server.returncode}")
    finally:
        server.terminate()
        server.wait()


def answer(connection: snowflake.connector.SnowflakeConnection, sql: str) -> tuple[bool, str]:
    """Whether `sql` ran, and its rows or its error."""
    try:
        rows = connection.cursor(snowflake.connector.DictCursor).execute(sql).fetchall()
        return True, repr([list(row.values()) for row in rows])
    except Exception as error:  # noqa: BLE001 (every failure is an answer here)
        text = " ".join(str(error).split(" (request_id")[0].split())
        return False, text


def contents(connection: snowflake.connector.SnowflakeConnection, table: str) -> tuple[bool, str]:
    """All of a table and of its clone, if there is one."""
    ran, own = rows_of(connection, table)
    cloned, clone = rows_of(connection, f"{table}_clone")
    return ran, own + (f" and a clone with {clone}" if cloned else "")


def rows_of(connection: snowflake.connector.SnowflakeConnection, table: str) -> tuple[bool, str]:
    """All of a table, with each timestamp as text."""
    ran, columns = answer(connection, f"select * from {table} limit 0")
    if not ran:
        return ran, columns
    cursor = connection.cursor().execute(f"select * from {table} limit 0")
    texts = ", ".join(f"{column.name}::varchar" for column in cursor.description)
    return answer(connection, f"select {texts} from {table} order by 1")


def tables() -> Iterator[tuple[str, str, str]]:
    """The name, the kind and the statement of each table; one is only read."""
    for k, kind in enumerate([*TABLES, *VARIANTS]):
        yield f"t{k}", kind, ""
        for w, write in enumerate(WRITES):
            yield f"t{k}_w{w}", kind, write


def make(connection: snowflake.connector.SnowflakeConnection) -> None:
    for name, kind, _ in tables():
        variant = kind in VARIANTS
        columns = COLUMNS.replace("n timestamp_ntz", "n variant") if variant else COLUMNS
        connection.cursor().execute(f"create table {name} ({columns})")
        for rows in TABLES.get(kind, []):
            connection.cursor().execute(f"insert into {name} values {rows}")
        for values in VARIANTS.get(kind, []):
            rows = " union all ".join(
                f"select {i}, to_variant({value}), '2024-01-01'::timestamp_ltz, "
                f"'2024-01-01 00:00:00 +0100'::timestamp_tz, '2024-01-01'::date, "
                f"'{'far' if i in (4, 6, 7) else 'a'}'"
                for i, value in values.items()
            )
            connection.cursor().execute(f"insert into {name} {rows}")
        if kind.startswith("far removed again"):
            connection.cursor().execute(f"delete from {name} where s = 'far'")


def run(connection: snowflake.connector.SnowflakeConnection) -> dict[tuple[str, str], tuple[bool, str]]:
    answers = {}
    for name, kind, write in tables():
        reads = READS + VARIANT_READS if kind in VARIANTS else READS
        for sql in [WRITES[write]] if write else reads:
            if kind in VARIANTS:
                sql = sql.replace(ROW, VARIANT_ROW)
            answers[kind, write or sql] = answer(connection, sql.format(t=name))
    return answers


def compare(new: Path, old: Path, scratch: Path) -> bool:
    """Prints what `old` does; whether nothing is wrong or damaged."""
    first, left = scratch / "new", scratch / "old"
    first.mkdir()
    with session(new, first) as connection:
        make(connection)
        before = {name: contents(connection, name) for name, _, _ in tables()}
    shutil.copytree(first, left)
    with session(new, first) as connection:
        want = run(connection)
        after = {name: contents(connection, name) for name, _, _ in tables()}
    with session(old, left) as connection:
        got = run(connection)
    with session(new, left) as connection:
        found = {name: contents(connection, name) for name, _, _ in tables()}

    good = True
    state = {}
    for name, kind, write in tables():
        ran = not write or got[kind, write][0]
        should = after[name] if ran else before[name]
        same = found[name] == should or not (found[name][0] or should[0])
        state[kind, write] = "" if same else f"  DAMAGED: {found[name][1]} and not {should[1]}"
    for kind in [*TABLES, *VARIANTS]:
        print(f"\n  {kind}")
        for (of, sql), (ran, text) in got.items():
            if of != kind:
                continue
            expected = want[of, sql]
            if not expected[0]:
                verdict = f"the new version fails: {expected[1]}"
                good = False
            elif not ran:
                verdict = text[:150]
            elif text == expected[1] or sql in WRITES:
                verdict = "works"
            else:
                verdict = f"WRONG: {text} and not {expected[1]}"
                good = False
            damage = state[kind, sql] if sql in WRITES else ""
            good = good and not damage
            print(f"    {sql.format(t='t'):<75} {verdict}{damage}")
        if state[kind, ""]:
            good = False
            print(f"    after the reads{state[kind, '']}")
    return good


def main() -> int:
    if len(sys.argv) < 3:
        print(__doc__)
        return 2
    new, *olds = (Path(path).resolve() for path in sys.argv[1:])
    good = True
    for old in olds:
        version = subprocess.run([old, "--version"], capture_output=True, text=True, check=True)
        print(f"\n{version.stdout.strip()}")
        with tempfile.TemporaryDirectory() as scratch:
            good = compare(new, old, Path(scratch)) and good
    print("\nNothing is wrong or damaged." if good else "\nSomething is WRONG or DAMAGED.")
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main())
