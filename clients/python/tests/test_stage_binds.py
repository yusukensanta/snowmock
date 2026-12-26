"""Array binds that the connector uploads to a stage instead of sending them
with the query (#91): it does so for at least
CLIENT_STAGE_ARRAY_BINDING_THRESHOLD cells (rows × columns).

It falls back to inline binds without a word when the upload fails, so these
tests also look at the stage.
"""

import datetime as dt
from decimal import Decimal

import pytest
import snowflake.connector

# What Snowflake reports at login.
THRESHOLD = 65280
# Connector 5.x and 4.x.
STAGES = ("SYSTEM$BIND", "SYSTEMBIND")


@pytest.fixture
def cur(connect):
    with connect(paramstyle="qmark") as conn, conn.cursor() as cur:
        cur.execute("create or replace database py_stage_binds")
        yield cur


def bind_stages(cur) -> list[str]:
    names = [row[1] for row in cur.execute("show stages").fetchall()]
    return [name for name in names if name in STAGES]


def staged_files(cur) -> int:
    return sum(len(cur.execute(f"list @{name}").fetchall()) for name in bind_stages(cur))


def test_a_large_executemany_goes_through_a_stage(cur):
    cur.execute("create table bulk (id int, name varchar)")
    rows = [(i, f"n{i}") for i in range(THRESHOLD // 2)]
    cur.executemany("insert into bulk (id, name) values (?, ?)", rows)
    assert cur.rowcount == len(rows)
    assert staged_files(cur) == 1
    assert cur.execute("select id, name from bulk order by id").fetchall() == rows


def test_a_smaller_one_does_not(cur):
    cur.execute("create table small (id int, name varchar)")
    rows = [(i, f"n{i}") for i in range(THRESHOLD // 2 - 1)]
    cur.executemany("insert into small (id, name) values (?, ?)", rows)
    assert cur.rowcount == len(rows)
    assert bind_stages(cur) == []


# Rows of 12 cells; repeated until they reach the threshold.
VALUES = [
    (
        "plain",
        1,
        Decimal("1.25"),
        1.5,
        True,
        b"abc",
        dt.date(2026, 12, 25),
        dt.time(6, 7, 8, 123456),
        dt.datetime(2026, 12, 25, 6, 7, 8, 123456),
    ),
    ('a "quoted", text\nof two lines', -2, Decimal("-3.10"), -1e300, False, b"", dt.date(2999, 1, 2), dt.time(0), None),
    ("", 0, Decimal("0.00"), 0.0, None, b"\x00", None, dt.time(23, 59, 59), dt.datetime(1999, 1, 1)),
    ("back\\slash, 'x' é 雪", 99999999999999999999, None, None, True, None, dt.date(1999, 12, 31), None, None),
    (None, None, None, None, None, None, None, None, None),
]


def test_values_arrive_unchanged(cur):
    cur.execute(
        "create table vals (n int, s varchar, i number(38, 0), d number(10, 2), f float, b boolean,"
        " x binary, dt date, t time, ts timestamp_ntz)"
    )
    rows = [(n, *VALUES[n % len(VALUES)]) for n in range(THRESHOLD // 10 + 1)]
    cur.executemany(f"insert into vals values ({', '.join('?' * 10)})", rows)
    assert staged_files(cur) == 1
    assert cur.execute("select * from vals order by n").fetchall() == rows


def test_a_failing_row_loads_nothing(cur):
    cur.execute("create table numbers (id int, n int)")
    rows = [(i, "x" if i == 40000 else "1") for i in range(THRESHOLD // 2 + 10000)]
    with pytest.raises(Exception, match="Numeric value 'x' is not recognized"):
        cur.executemany("insert into numbers values (?, ?)", rows)
    assert cur.execute("select count(*) from numbers").fetchone() == (0,)


def test_binds_of_one_insert_do_not_reach_the_next(cur):
    cur.execute("create table twice (id int, name varchar)")
    first = [(i, "first") for i in range(THRESHOLD // 2)]
    second = [(i, "second") for i in range(THRESHOLD // 2 + 7)]
    cur.executemany("insert into twice values (?, ?)", first)
    cur.executemany("insert into twice values (?, ?)", second)
    counts = cur.execute("select name, count(*) from twice group by name order by name").fetchall()
    assert counts == [("first", len(first)), ("second", len(second))]


def test_the_stage_does_not_end_a_transaction(cur):
    cur.execute("create table txn (id int, name varchar)")
    cur.execute("begin")
    cur.execute("insert into txn values (-1, 'before')")
    cur.executemany("insert into txn values (?, ?)", [(i, "x") for i in range(THRESHOLD // 2)])
    assert staged_files(cur) == 1
    cur.execute("rollback")
    assert cur.execute("select count(*) from txn").fetchone() == (0,)


def test_more_than_one_file(cur):
    # 4.x starts a new file every 10 MB, 5.x writes one.
    cur.execute("create table wide (id int, s varchar)")
    rows = [(i, f"{i:0400}") for i in range(THRESHOLD // 2)]
    cur.executemany("insert into wide values (?, ?)", rows)
    files = staged_files(cur)
    assert files > 1 if snowflake.connector.__version__.startswith("4.") else files == 1
    assert cur.execute("select count(*), count(distinct id), sum(s::int) from wide").fetchone() == (
        len(rows),
        len(rows),
        sum(range(len(rows))),
    )
