"""write_pandas with the unmodified connector.

It writes the frame to Parquet files, PUTs them to a temporary stage and runs
a COPY INTO with a transformation (`SELECT $1:"col" ... FROM @stage`).
"""

import datetime
import decimal

import pandas as pd
import pytest
from snowflake.connector import __version__
from snowflake.connector.errors import OperationalError
from snowflake.connector.pandas_tools import write_pandas


@pytest.fixture
def cur(conn, request):
    db = f"wp_{request.node.name}".replace("[", "_").replace("]", "")
    c = conn.cursor()
    c.execute(f"create or replace database {db}")
    yield c
    c.execute(f"drop database {db}")


def test_write_pandas_into_an_existing_table(cur):
    cur.execute('create table "people" ("id" number, "name" varchar, "score" float, "ok" boolean)')
    df = pd.DataFrame(
        {
            "id": [1, 2, 3],
            "name": ["Ada", "Grace", None],
            "score": [1.5, None, -2.25],
            "ok": [True, False, None],
        }
    )
    success, nchunks, nrows, _ = write_pandas(cur.connection, df, "people")
    assert (success, nchunks, nrows) == (True, 1, 3)
    cur.execute('select "id", "name", "score", "ok" from "people" order by "id"')
    assert cur.fetchall() == [
        (1, "Ada", 1.5, True),
        (2, "Grace", None, False),
        (3, None, -2.25, None),
    ]


def test_write_pandas_types(cur):
    cur.execute(
        'create table "typed" ("d" date, "ts" timestamp_ntz, "tz" timestamp_ltz, '
        '"n" number(10, 2), "i" number, "s" varchar, "b" boolean)'
    )
    df = pd.DataFrame(
        {
            "d": [datetime.date(2026, 12, 25), None],
            "ts": [pd.Timestamp("2026-12-25 06:07:08.123456"), pd.NaT],
            "tz": [pd.Timestamp("2026-12-25 06:07:08", tz="UTC"), pd.NaT],
            "n": [decimal.Decimal("12.50"), None],
            "i": pd.array([7, None], dtype="Int64"),
            "s": ["日本語 'quoted'", None],
            "b": pd.array([True, None], dtype="boolean"),
        }
    )
    success, _, nrows, _ = write_pandas(
        cur.connection, df, "typed", use_logical_type=True
    )
    assert (success, nrows) == (True, 2)
    cur.execute('select "d", "ts", "n", "i", "s", "b" from "typed" order by "i" nulls last')
    first, second = cur.fetchall()
    assert first == (
        datetime.date(2026, 12, 25),
        datetime.datetime(2026, 12, 25, 6, 7, 8, 123456),
        decimal.Decimal("12.50"),
        7,
        "日本語 'quoted'",
        True,
    )
    assert second == (None, None, None, None, None, None)
    cur.execute('select "tz"::varchar from "typed" where "i" = 7')
    # The same instant, shown in the session's time zone (Los Angeles by default).
    assert cur.fetchone()[0] == "2026-12-24 22:07:08.000 -0800"


def test_write_pandas_in_chunks_with_unquoted_names(cur):
    cur.execute("create table numbers (n number, label varchar)")
    df = pd.DataFrame({"N": range(10), "LABEL": [f"row {i}" for i in range(10)]})
    success, nchunks, nrows, output = write_pandas(
        cur.connection, df, "NUMBERS", chunk_size=4, quote_identifiers=False
    )
    assert (success, nchunks, nrows) == (True, 3, 10)
    assert sorted(row[3] for row in output) == [2, 4, 4]
    cur.execute("select count(*), sum(n), max(label) from numbers")
    assert cur.fetchone() == (10, 45, "row 9")
    # PURGE = TRUE: the files are gone from the temporary stage.
    cur.execute("show stages")
    (stage,) = cur.fetchall()
    cur.execute(f'LIST @"{stage[1]}"')
    assert cur.fetchall() == []


def test_write_pandas_creates_the_table(cur):
    df = pd.DataFrame(
        {
            "id": [1, 2],
            "name": ["Ada", None],
            "score": [1.5, 2.5],
            "day": [datetime.date(2026, 12, 25), datetime.date(2026, 12, 26)],
            "at": [pd.Timestamp("2026-12-25 06:07:08"), pd.Timestamp("2026-12-26 00:00:00")],
            "ok": [True, False],
        }
    )
    success, _, nrows, _ = write_pandas(
        cur.connection, df, "made", auto_create_table=True, use_logical_type=True
    )
    assert (success, nrows) == (True, 2)
    cur.execute('describe table "made"')
    types = {row[0]: row[1] for row in cur.fetchall()}
    assert types == {
        "id": "NUMBER(38,0)",
        "name": "VARCHAR(16777216)",
        "score": "FLOAT",
        "day": "DATE",
        "at": "TIMESTAMP_NTZ(9)",
        "ok": "BOOLEAN",
    }
    cur.execute('select "id", "name", "score", "day", "at", "ok" from "made" order by "id"')
    assert cur.fetchall() == [
        (1, "Ada", 1.5, datetime.date(2026, 12, 25), datetime.datetime(2026, 12, 25, 6, 7, 8), True),
        (2, None, 2.5, datetime.date(2026, 12, 26), datetime.datetime(2026, 12, 26), False),
    ]

    # Again: the rows are added.
    write_pandas(cur.connection, df, "made", auto_create_table=True, use_logical_type=True)
    cur.execute('select count(*) from "made"')
    assert cur.fetchone() == (4,)

    # overwrite replaces the table's rows.
    write_pandas(cur.connection, df.head(1), "made", overwrite=True, use_logical_type=True)
    cur.execute('select "id" from "made"')
    assert cur.fetchall() == [(1,)]


def test_write_pandas_needs_use_logical_type_for_datetimes(cur):
    """As on Snowflake, without it the column gets the number in the file."""
    at = pd.Timestamp("2026-12-25 06:07:08")
    frame = {"at": [at], "tz": [at.tz_localize("UTC")]}
    df = pd.DataFrame(frame).astype({"at": "datetime64[us]", "tz": "datetime64[us, UTC]"})
    types = {}
    for name, logical in (("plain", None), ("logical", True)):
        write_pandas(cur.connection, df, name, auto_create_table=True, use_logical_type=logical)
        cur.execute(f'describe table "{name}"')
        types[name] = [row[1] for row in cur.fetchall()]
    assert types == {
        "plain": ["NUMBER(38,0)", "TIMESTAMP_NTZ(9)"],
        "logical": ["TIMESTAMP_NTZ(9)", "TIMESTAMP_LTZ(9)"],
    }
    cur.execute('select "at" from "plain"')
    assert cur.fetchone() == (1798178828000000,)
    cur.execute('select "at", "tz" from "logical"')
    assert cur.fetchone() == (at.to_pydatetime(), at.tz_localize("UTC").to_pydatetime())


def test_the_temporary_stage_goes_with_the_session(cur, connect):
    database, schema = cur.execute("select current_database(), current_schema()").fetchone()
    where = {"database": database, "schema": schema}
    with connect(**where) as other:
        own = other.cursor()
        own.execute("create table gone (id number)")
        write_pandas(other, pd.DataFrame({"id": [1]}), "gone", quote_identifiers=False)
        assert len(own.execute("show stages").fetchall()) == 1
        assert cur.execute("show stages").fetchall() == []
    with connect(**where) as other:
        assert other.cursor().execute("show stages").fetchall() == []
    assert cur.execute("select id from gone").fetchall() == [(1,)]


def test_write_pandas_uploads_all_chunks_at_once(cur):
    """A connector before 5 sends every chunk to one URL, so it must fail."""
    cur.execute('create table "bulk" ("a" number)')
    df = pd.DataFrame({"a": range(5)})
    options = {"chunk_size": 2, "bulk_upload_chunks": True}
    if int(__version__.split(".")[0]) < 5:
        with pytest.raises(OperationalError, match="needs-one-PUT-for-each-file"):
            write_pandas(cur.connection, df, "bulk", **options)
        return
    assert write_pandas(cur.connection, df, "bulk", **options)[0]
    cur.execute('select count(*) from "bulk"')
    assert cur.fetchone() == (5,)


def test_a_temporary_table_goes_with_the_session(cur, connect):
    database, schema = cur.execute("select current_database(), current_schema()").fetchone()
    where = {"database": database, "schema": schema}
    cur.execute('create table "both" ("id" number)')
    with connect(**where) as other:
        own = other.cursor()
        own.execute('create temporary table "both" ("id" number)')
        write_pandas(other, pd.DataFrame({"id": [1, 2]}), "both")
        options = {"auto_create_table": True, "table_type": "temp"}
        write_pandas(other, pd.DataFrame({"id": [3]}), "made", **options)
        assert own.execute('select sum("id") from "both"').fetchone() == (3,)
        assert own.execute('select "id" from "made"').fetchall() == [(3,)]
        assert [row[1] for row in cur.execute("show tables").fetchall()] == ["both"]
    assert cur.execute('select count(*) from "both"').fetchone() == (0,)


def test_write_pandas_keeps_the_instants_of_a_timestamp_tz_column(cur):
    cur.execute('create table "zoned" ("i" number, "tz" timestamp_tz)')
    tokyo = pd.Timestamp("2026-12-25 06:07:08.123456", tz="Asia/Tokyo")
    df = pd.DataFrame({"i": [1, 2], "tz": [tokyo, pd.NaT]})
    success, _, nrows, _ = write_pandas(cur.connection, df, "zoned", use_logical_type=True)
    assert (success, nrows) == (True, 2)
    cur.execute('select "tz", "tz"::varchar from "zoned" order by "i"')
    # Parquet has no offset, so each value gets that of the session's time zone.
    first, second = cur.fetchall()
    assert first == (tokyo.to_pydatetime(), "2026-12-24 13:07:08.123 -0800")
    assert second == (None, None)
    # Without the option its clock in UTC is read in the session's zone, as on Snowflake.
    cur.execute('truncate table "zoned"')
    write_pandas(cur.connection, df, "zoned")
    cur.execute('select "tz"::varchar from "zoned" where "i" = 1')
    assert cur.fetchone() == ("2026-12-24 21:07:08.123 -0800",)
