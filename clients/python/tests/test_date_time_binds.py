"""Server-side binds of DATE, TIME, BINARY and NULL (#1013).

connector-4/ runs this file too: 4.x sends the TIME values of an array, and an array
column with a None in it, as TEXT (#1014), which the last test is about.
"""

import datetime as dt

import pytest
import snowflake.connector

# What Snowflake reports at login.
THRESHOLD = 65280
CONNECTOR_4 = snowflake.connector.__version__.startswith("4.")
ROWS = [
    (dt.date(1969, 12, 31), dt.time(0, 0), b"\x00\xff"),
    (dt.date(1, 1, 1), dt.time(23, 59, 59, 999999), b""),
    (dt.date(9999, 12, 31), None, None),
    (None, dt.time(3, 4, 5, 500000), b"ab"),
]


@pytest.fixture
def cur(connect):
    with connect(paramstyle="qmark") as conn, conn.cursor() as cur:
        cur.execute("create or replace database py_date_binds")
        cur.execute("create table t (i int, d date, t time, b binary)")
        yield cur


def stored(cur) -> list[tuple]:
    rows = cur.execute("select d, t, b from t order by i").fetchall()
    return [(d, t, None if b is None else bytes(b)) for d, t, b in rows]


def test_single_binds(cur):
    for i, row in enumerate(ROWS):
        cur.execute("insert into t values (?, ?, ?, ?)", (i, *row))
    assert stored(cur) == ROWS


def test_a_bound_value_keeps_its_type(cur):
    row = cur.execute("select ?, ?, ?, ?", (*ROWS[0], None)).fetchone()
    assert row == (*ROWS[0], None)


def test_array_binds_of_dates_and_bytes(cur):
    rows = [(i, d, b) for i, (d, _, b) in enumerate(ROWS[:2])]
    cur.executemany("insert into t (i, d, b) values (?, ?, ?)", rows)
    assert stored(cur) == [(d, None, b) for d, _, b in ROWS[:2]]


@pytest.mark.xfail(CONNECTOR_4, reason="#1014", strict=True)
def test_array_binds_of_times_and_nulls(cur):
    cur.executemany("insert into t values (?, ?, ?, ?)", [(i, *row) for i, row in enumerate(ROWS)])
    assert stored(cur) == ROWS


def test_staged_binds(cur):
    # Dates from 1971: earlier ones load as other values (#1015).
    rows = [(dt.date(2024, 1, 2), dt.time(3, 4, 5, 500000), b"\x00\xff"), (None, None, None)]
    many = [(i, *rows[i % 2]) for i in range(THRESHOLD // 4)]
    cur.executemany("insert into t values (?, ?, ?, ?)", many)
    assert cur.rowcount == len(many)
    assert [row[1] for row in cur.execute("show stages").fetchall()] in (["SYSTEM$BIND"], ["SYSTEMBIND"])
    assert stored(cur)[:2] == rows
