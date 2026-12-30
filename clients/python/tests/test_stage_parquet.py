"""Parquet records as VARIANT values, with files that pyarrow writes.

The values are those that Snowflake gave for the same files on 2026-12-25.
"""

import datetime
import decimal
import json

import pandas as pd
import pyarrow as pa
import pyarrow.parquet as pq
import pytest
from snowflake.connector.pandas_tools import write_pandas


@pytest.fixture
def cur(conn, request):
    db = f"pq_{request.node.name}"
    c = conn.cursor()
    c.execute(f"create or replace database {db}")
    c.execute("create stage p file_format = (type = parquet)")
    c.execute("create file format logical type = parquet use_logical_type = true")
    yield c
    c.execute(f"drop database {db}")


def stage(cur, tmp_path, name, columns):
    path = tmp_path / f"{name}.parquet"
    pq.write_table(pa.table(columns), path)
    cur.execute(f"PUT file://{path} @p/{name} AUTO_COMPRESS = FALSE")


def records(cur, name, file_format=""):
    cur.execute(f"select to_json($1) from @p/{name} {file_format} order by metadata$file_row_number")
    return [row[0] for row in cur.fetchall()]


def test_nested_columns(cur, tmp_path):
    d = decimal.Decimal
    inner = pa.struct([("a", pa.decimal128(10, 2))])
    s = pa.struct([("x", pa.int64()), ("Y", pa.string()), ("n", pa.string())])
    lists = pa.list_(pa.list_(pa.int64()))
    stage(
        cur,
        tmp_path,
        "nested",
        {
            "l": pa.array([[1, None, 3], [], None], pa.list_(pa.int64())),
            "s": pa.array([{"x": 1, "Y": "z"}, {"x": None}, None], s),
            "m": pa.array([[("k2", 2), ("k1", 1), ("k0", None)], [], None], pa.map_(pa.string(), pa.int64())),
            "ls": pa.array([[{"a": d("1.50")}, {"a": None}, None], [], None], pa.list_(inner)),
            "ll": pa.array([[[1], [], None], [None], None], lists),
            "ld": pa.array([[datetime.date(2026, 12, 25)], [], None], pa.list_(pa.date32())),
            "lt": pa.array([[datetime.datetime(2026, 12, 25, 6, 7, 8, 123456)], [], None], pa.list_(pa.timestamp("us"))),
        },
    )
    first = (
        '{"l":[1,null,3],"ld":["2026-12-25"],"ll":[[1],[],null],"ls":[{"a":1.5},{},null],'
        '"lt":[%s],"m":{"key_value":[{"key":"k2","value":2},{"key":"k1","value":1},{"key":"k0"}]},'
        '"s":{"Y":"z","x":1}}'
    )
    rest = ['{"l":[],"ld":[],"ll":[null],"ls":[],"lt":[],"m":null,"s":null}', "null"]
    assert records(cur, "nested") == [first % "1798178828123456", *rest]
    text = '"2026-12-25 06:07:08.123"'
    assert records(cur, "nested", "(file_format => logical)") == [first % text, *rest]


def test_simple_columns(cur, tmp_path):
    at = datetime.datetime(2026, 12, 25, 6, 7, 8, 123456)
    stage(
        cur,
        tmp_path,
        "types",
        {
            "i8": pa.array([1, None], pa.int8()),
            "u64": pa.array([2**63, None], pa.uint64()),
            "f32": pa.array([0.1, None], pa.float32()),
            "big": pa.array([1e30, None], pa.float64()),
            "dec": pa.array([decimal.Decimal("12.50"), None], pa.decimal128(10, 2)),
            "s": pa.array(["x", None]),
            "cat": pa.array(["c", None]).dictionary_encode(),
            "date": pa.array([datetime.date(2026, 12, 25), None]),
            "time_us": pa.array([datetime.time(1, 2, 3, 500000), None], pa.time64("us")),
            "time_ms": pa.array([datetime.time(1, 2, 3, 500000), None], pa.time32("ms")),
            "ts_ms": pa.array([at.replace(microsecond=123000), None], pa.timestamp("ms")),
            "ts_utc": pa.array([at, None], pa.timestamp("us", tz="UTC")),
            "bin": pa.array([b"ab", None], pa.binary()),
            "nul": pa.array([None, None], pa.null()),
            "b": pa.array([True, None]),
        },
    )
    assert records(cur, "types") == [
        '{"b":true,"big":1.000000000000000e+30,"bin":"ab","cat":"c","date":"2026-12-25","dec":12.5,'
        '"f32":1.000000014901161e-01,"i8":1,"s":"x","time_ms":3723500,"time_us":3723500000,'
        '"ts_ms":1798178828123,"ts_utc":"2026-12-25 06:07:08.123","u64":9223372036854775808}',
        "null",
    ]

    # A whole record in a VARIANT column, and a value computed from one.
    cur.execute("create table v (v variant)")
    cur.execute("copy into v from @p/types file_format = (type = parquet)")
    cur.execute("select v:s::varchar, v:dec::number(10, 2), v:date::date from v where v:i8 = 1")
    assert cur.fetchall() == [("x", decimal.Decimal("12.50"), datetime.date(2026, 12, 25))]


def test_write_pandas_with_a_nested_column(cur):
    df = pd.DataFrame({"id": [1, 2], "tags": [["a", "b"], []]})
    success, _, nrows, _ = write_pandas(cur.connection, df, "nested", auto_create_table=True)
    assert (success, nrows) == (True, 2)
    cur.execute('select "id", "tags" from "nested" order by "id"')
    assert [(i, json.loads(tags)) for i, tags in cur.fetchall()] == [(1, ["a", "b"]), (2, [])]


def test_write_pandas_into_a_variant_beside_a_timestamp(cur):
    cur.execute("create table wp (id int, v variant, t timestamp_ltz)")
    at = pd.Timestamp("2026-12-25 06:07:08", tz="UTC")
    df = pd.DataFrame({"ID": [1], "V": ["x"], "T": [at]})
    for options in ({"use_logical_type": True}, {"use_vectorized_scanner": True}):
        success, _, nrows, _ = write_pandas(cur.connection, df, "WP", **options)
        assert (success, nrows) == (True, 1)
    cur.execute("select id, v::varchar, t from wp")
    assert cur.fetchall() == [(1, "x", at.to_pydatetime())] * 2


def test_int96_counts_nanoseconds_in_64_bits(cur, tmp_path):
    # Recorded 2026-12-28: Snowflake too turns a far INT96, as Hive and Spark wrote them, into
    # another year. The file has the right one.
    at = [datetime.datetime(2024, 1, 2, 3, 4, 5, 123456), datetime.datetime(9999, 12, 31, 23, 59, 59, 999999)]
    path = tmp_path / "int96.parquet"
    pq.write_table(pa.table({"w": pa.array(at, pa.timestamp("us"))}), path, use_deprecated_int96_timestamps=True)
    assert pq.read_table(path, coerce_int96_timestamp_unit="us")["w"].to_pylist() == at
    cur.execute(f"PUT file://{path} @p/int96 AUTO_COMPRESS = FALSE")
    cur.execute(
        "select typeof($1:w), to_varchar($1:w::timestamp_ntz, 'YYYY-MM-DD HH24:MI:SS.FF9') "
        "from @p/int96 order by metadata$file_row_number"
    )
    assert cur.fetchall() == [
        ("TIMESTAMP_NTZ", "2024-01-02 03:04:05.123456000"),
        ("TIMESTAMP_NTZ", "1816-03-30 05:56:08.066276376"),
    ]


def test_infer_schema_ignoring_case(cur, tmp_path):
    stage(cur, tmp_path, "mixed", {"Id": [1, 2], "name": ["a", "b"]})
    cur.execute("create file format plain type = parquet")
    cur.execute(
        "select * from table(infer_schema(location => '@p/mixed', "
        "file_format => 'plain', ignore_case => true, max_file_count => 10))"
    )
    columns = [(row[0], row[1], row[3]) for row in cur.fetchall()]
    assert [c[0] for c in columns] == ["ID", "NAME"]
    cur.execute(f"create table t ({', '.join(f'{c[0]} {c[1]}' for c in columns)})")
    cur.execute(f"copy into t from (select {', '.join(c[2] for c in columns)} from @p/mixed)")
    assert cur.execute("select id, name from t order by id").fetchall() == [(1, "a"), (2, "b")]
