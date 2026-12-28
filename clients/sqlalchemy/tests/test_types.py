"""What a user does on day one with every common type: bound inserts, one row and
many, reads, pandas, and what `inspect()` says afterwards."""

import datetime as dt
import decimal
from functools import partial

import pandas as pd
import pytest
import sqlalchemy as sa
from snowflake.connector.pandas_tools import pd_writer
from snowflake.sqlalchemy import TIMESTAMP_LTZ, TIMESTAMP_NTZ, TIMESTAMP_TZ, VARIANT

D = decimal.Decimal
PLUS_9 = dt.timezone(dt.timedelta(hours=9))
NAIVE = dt.datetime(2024, 1, 2, 3, 4, 5, 123456)
AWARE = NAIVE.replace(tzinfo=PLUS_9)

# (column, type, value bound, value read back)
VALUES = [
    ("small", sa.Integer(), -42, -42),
    ("big", sa.Numeric(38, 0), 10**37 + 1, 10**37 + 1),
    ("exact", sa.Numeric(38, 10), D("-12345678.0123456789"), D("-12345678.0123456789")),
    ("real", sa.Float(), 0.1, 0.1),
    ("text", sa.Text(), "it's 100% \\ 日本語 🎉\n:x", "it's 100% \\ 日本語 🎉\n:x"),
    ("empty", sa.String(5), "", ""),
    ("flag", sa.Boolean(), False, False),
    ("day", sa.Date(), dt.date(1969, 12, 31), dt.date(1969, 12, 31)),
    ("clock", sa.Time(), dt.time(23, 59, 59, 999999), dt.time(23, 59, 59, 999999)),
    ("plain", sa.DateTime(), NAIVE, NAIVE),
    ("ntz", TIMESTAMP_NTZ(), NAIVE, NAIVE),
    ("ltz", TIMESTAMP_LTZ(), AWARE, AWARE),
    ("tz", TIMESTAMP_TZ(), AWARE, AWARE),
    ("raw", sa.LargeBinary(), b"\x00\x01\xfe", b"\x00\x01\xfe"),
]


def typed_table(engine):
    metadata = sa.MetaData()
    columns = [sa.Column(name, kind) for name, kind, _, _ in VALUES]
    t = sa.Table("typed", metadata, sa.Column("n", sa.Integer), *columns)
    metadata.create_all(engine)
    return t


def read(engine, t):
    with engine.connect() as c:
        return [r._asdict() for r in c.execute(sa.select(t).order_by(t.c.n))]


def check(row, column, expected):
    got = row[column]
    if isinstance(expected, dt.datetime) and expected.tzinfo:
        assert got.tzinfo is not None, column
        if column == "tz":  # keeps the offset it was given; LTZ takes the session's
            assert got.utcoffset() == expected.utcoffset(), column
    assert got == expected, column


@pytest.mark.parametrize("column", [v[0] for v in VALUES])
def test_one_row(engine, column):
    t = typed_table(engine)
    _, _, bound, expected = next(v for v in VALUES if v[0] == column)
    with engine.begin() as c:
        c.execute(sa.insert(t).values(**{"n": 1, column: bound}))
    check(read(engine, t)[0], column, expected)


@pytest.mark.parametrize("column", [v[0] for v in VALUES])
def test_many_rows_with_a_null(engine, column):
    """The dialect sends one `INSERT ... VALUES` with every value as a literal."""
    t = typed_table(engine)
    _, _, bound, expected = next(v for v in VALUES if v[0] == column)
    with engine.begin() as c:
        c.execute(sa.insert(t), [{"n": 1, column: bound}, {"n": 2, column: None}])
    first, second = read(engine, t)
    check(first, column, expected)
    assert second[column] is None


def test_variant(engine):
    metadata = sa.MetaData()
    t = sa.Table("v", metadata, sa.Column("v", VARIANT))
    metadata.create_all(engine)
    value = {"a": [1, None, "x'y"], "b": True}
    with engine.begin() as c:
        c.execute(sa.insert(t).values(v=value))
        c.execute(sa.insert(t).values(v=sa.null()))
    with engine.connect() as c:
        got = c.execute(sa.select(t.c.v)).scalars().all()
    assert sorted(got, key=lambda v: v is None) == [value, None]


def test_reflected_types(engine):
    typed_table(engine)
    got = {c["name"]: str(c["type"]) for c in sa.inspect(engine).get_columns("typed")}
    assert got == {
        "n": "DECIMAL(38, 0)",
        "small": "DECIMAL(38, 0)",
        "big": "DECIMAL(38, 0)",
        "exact": "DECIMAL(38, 10)",
        "real": "FLOAT",
        "text": "VARCHAR(16777216)",
        "empty": "VARCHAR(5)",
        "flag": "BOOLEAN",
        "day": "DATE",
        "clock": "TIME",
        "plain": "TIMESTAMP_NTZ",
        "ntz": "TIMESTAMP_NTZ",
        "ltz": "TIMESTAMP_LTZ",
        "tz": "TIMESTAMP_TZ",
        "raw": "BINARY(8388608)",
    }


def test_comments_and_composite_keys(engine):
    metadata = sa.MetaData()
    sa.Table(
        "parent",
        metadata,
        sa.Column("a", sa.Integer, primary_key=True, autoincrement=False),
        sa.Column("b", sa.String(5), primary_key=True, comment="it's b"),
        comment="made by create_all",
    )
    sa.Table(
        "child",
        metadata,
        sa.Column("x", sa.Integer),
        sa.Column("y", sa.String(5)),
        sa.ForeignKeyConstraint(["x", "y"], ["parent.a", "parent.b"], name="child_fk"),
    )
    metadata.create_all(engine)
    inspector = sa.inspect(engine)
    assert inspector.get_pk_constraint("parent")["constrained_columns"] == ["a", "b"]
    assert [c["comment"] for c in inspector.get_columns("parent")] == [None, "it's b"]
    assert inspector.get_table_comment("parent") == {"text": "made by create_all"}
    [key] = inspector.get_foreign_keys("child")
    assert (key["name"], key["constrained_columns"], key["referred_columns"]) == ("child_fk", ["x", "y"], ["a", "b"])
    assert inspector.get_indexes("parent") == []


def test_another_schema(engine):
    with engine.begin() as c:
        c.exec_driver_sql("create schema other")
    metadata = sa.MetaData(schema="other")
    sa.Table("t", metadata, sa.Column("id", sa.Integer, primary_key=True, autoincrement=False))
    metadata.create_all(engine)
    assert "other" in sa.inspect(engine).get_schema_names()
    assert sa.inspect(engine).get_table_names(schema="other") == ["t"]
    reflected = sa.MetaData()
    reflected.reflect(engine, schema="other")
    assert [c.name for c in reflected.tables["other.t"].primary_key] == ["id"]


def test_autocommit_and_connection_transaction(engine):
    with engine.begin() as c:
        c.exec_driver_sql("create table t (a int)")
    with engine.connect().execution_options(isolation_level="AUTOCOMMIT") as c:
        c.exec_driver_sql("insert into t values (1)")
    with engine.connect() as c:
        c.exec_driver_sql("insert into t values (2)")
        # closed without commit: rolled back
    with pytest.raises(ZeroDivisionError), engine.begin() as c:
        c.exec_driver_sql("insert into t values (3)")
        1 / 0
    with engine.connect() as c:
        assert c.exec_driver_sql("select a from t order by a").scalars().all() == [1]


def test_pandas_replace_and_read_table(engine):
    pd.DataFrame({"a": [1]}).to_sql("t", engine, index=False)
    frame = pd.DataFrame({"b": ["x", "y"], "n": [1.25, None]})
    frame.to_sql("t", engine, index=False, if_exists="replace")
    got = pd.read_sql_table("t", engine).sort_values("b", ignore_index=True)
    pd.testing.assert_frame_equal(got, frame, check_dtype=False)


@pytest.mark.parametrize("zone", [None, "UTC"])
def test_pandas_write_pandas(engine, zone):
    """`method=pd_writer`: a `PUT` of Parquet and a `COPY INTO`. Datetimes need
    `use_logical_type`, as on Snowflake."""
    at = pd.to_datetime(["2024-01-01 10:00:00.5", "1969-12-31 23:59:59"], format="ISO8601")
    if zone:
        at = at.tz_localize(zone)
    frame = pd.DataFrame({"N": [1, 2], "AT": at})
    frame.to_sql("loaded", engine, index=False, method=partial(pd_writer, use_logical_type=True))
    got = pd.read_sql("select * from loaded order by n", engine)
    got.columns = [c.upper() for c in got.columns]
    pd.testing.assert_frame_equal(got, frame, check_dtype=False)


def test_write_pandas_of_datetimes_needs_logical_types(engine):
    """Without `use_logical_type` Snowflake stores dates millions of years on;
    snowmock refuses instead."""
    frame = pd.DataFrame({"AT": pd.to_datetime(["2024-01-01 10:00:00"])})
    with pytest.raises(Exception, match="Parquet column 'AT'.*seconds since 1970"):
        frame.to_sql("loaded", engine, index=False, method=pd_writer)


def gap(statement, issue, message, name):
    """A statement snowmock does not have yet. `name` names the test's database."""
    mark = pytest.mark.xfail(reason=issue, raises=AssertionError, strict=True)
    return pytest.param(statement, message, id=name, marks=mark)


@pytest.mark.parametrize(
    "statement, message",
    [
        gap(
            "alter table t alter column a set not null, column a comment 'x'",
            "#1195",
            "two changes of one column is not supported",
            "alter_twice",
        ),
    ],
)
def test_gap(engine, statement, message):
    with engine.begin() as c:
        c.exec_driver_sql("create table t (a int)")
        try:
            c.exec_driver_sql(statement)
        except sa.exc.ProgrammingError as error:
            # Only the known refusal is expected: another error fails the test.
            if message not in str(error):
                raise
            raise AssertionError(str(error)) from error


def test_describe_the_table_stage(engine):
    with engine.begin() as c:
        c.exec_driver_sql("create table t (a int)")
        rows = c.exec_driver_sql("describe table t type = stage").fetchall()
    assert len(rows) == 32
    assert tuple(rows[0]) == ("STAGE_FILE_FORMAT", "TYPE", "String", "CSV", "CSV")
