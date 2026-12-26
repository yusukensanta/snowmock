"""A warehouse workload in the style of TPC-H and TPC-DS, compared as a whole (#849).

The data and the queries are under `warehouse/`. `expected.json` is what snowmock
answered after every query gave the same rows, column names and order on Snowflake
(2026-12-26), where `COUNT` and `RANK` differ in precision only (#724). Run with
`UPDATE_WAREHOUSE=1` to write it again, and compare what changes with Snowflake.
"""

import json
import os
from pathlib import Path

import pytest

HERE = Path(__file__).parent / "warehouse"


def statements(name):
    parts = (HERE / f"{name}.sql").read_text().split("\n;;\n")
    return [p.strip() for p in parts[1:] if p.strip()]


def answer(cursor, sql):
    cursor.execute(sql)
    rows = [
        # A FLOAT's last digit depends on the order of its sum.
        [None if v is None else f"{v:.12g}" if isinstance(v, float) else str(v) for v in row]
        for row in cursor.fetchall()
    ]
    return {"columns": [c.name for c in cursor.description], "rows": rows}


@pytest.fixture(scope="module")
def warehouse(connect):
    with connect() as conn, conn.cursor() as cursor:
        cursor.execute("CREATE OR REPLACE DATABASE warehouse_workload")
        cursor.execute("USE SCHEMA warehouse_workload.public")
        for sql in statements("setup"):
            cursor.execute(sql)
        yield cursor
        cursor.execute("DROP DATABASE warehouse_workload")


@pytest.mark.parametrize("name", ["star", "rollup"])
def test_workload(warehouse, name):
    got = {f"{name} {n}": answer(warehouse, sql) for n, sql in enumerate(statements(name), 1)}
    path = HERE / "expected.json"
    expected = json.loads(path.read_text()) if path.exists() else {}
    if os.environ.get("UPDATE_WAREHOUSE"):
        expected.update(got)
        path.write_text(json.dumps(expected, indent=1) + "\n")
    for query, value in got.items():
        assert value == expected.get(query), query
