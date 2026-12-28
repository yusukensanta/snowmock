"""Day-one DataFrame work: every common type, the usual transformations, and
what a session says about itself."""

import datetime as dt
from decimal import Decimal

import pandas as pd
import pytest
from snowflake.snowpark import GroupingSets, Row
from snowflake.snowpark import functions as F
from snowflake.snowpark import types as T

PLUS_9 = dt.timezone(dt.timedelta(hours=9))
NAIVE = dt.datetime(2024, 1, 2, 3, 4, 5, 123456)
AWARE = NAIVE.replace(tzinfo=PLUS_9)

VALUES = {
    "int": (T.LongType(), 10**17, 10**17),
    "exact": (T.DecimalType(38, 10), Decimal("-12345678.0123456789"), Decimal("-12345678.0123456789")),
    "real": (T.DoubleType(), 0.1, 0.1),
    "infinite": (T.DoubleType(), float("inf"), float("inf")),
    "text": (T.StringType(), "it's 100% \\ 日本語 🎉\n:x", "it's 100% \\ 日本語 🎉\n:x"),
    "flag": (T.BooleanType(), False, False),
    "day": (T.DateType(), dt.date(1969, 12, 31), dt.date(1969, 12, 31)),
    "clock": (T.TimeType(), dt.time(23, 59, 59, 999999), dt.time(23, 59, 59, 999999)),
    "ntz": (T.TimestampType(T.TimestampTimeZone.NTZ), NAIVE, NAIVE),
    "ltz": (T.TimestampType(T.TimestampTimeZone.LTZ), AWARE, AWARE),
    "tz": (T.TimestampType(T.TimestampTimeZone.TZ), AWARE, AWARE),
    "raw": (T.BinaryType(), b"\x00\x01\xfe", bytearray(b"\x00\x01\xfe")),
    "variant": (T.VariantType(), {"a": [1, None]}, '{\n  "a": [\n    1,\n    null\n  ]\n}'),
    "array": (T.ArrayType(), [1, "x"], '[\n  1,\n  "x"\n]'),
    "object": (T.MapType(), {"k": "v"}, '{\n  "k": "v"\n}'),
}


def check(rows, name, expected):
    got = [r.C for r in rows]
    assert got == expected
    if name == "tz":  # keeps the offset it was given; aware values compare by instant
        assert {v.utcoffset() for v in got if v} == {PLUS_9.utcoffset(None)}


@pytest.mark.parametrize("name", VALUES)
def test_create_dataframe_and_save_a_type(session, name):
    kind, value, expected = VALUES[name]
    schema = T.StructType([T.StructField("N", T.LongType()), T.StructField("C", kind)])
    frame = session.create_dataframe([[1, value], [2, None]], schema=schema)
    check(frame.sort("N").collect(), name, [expected, None])
    frame.write.save_as_table("kept", mode="overwrite")
    check(session.table("kept").sort("N").collect(), name, [expected, None])


@pytest.mark.parametrize("name", ["ntz", "ltz", "tz", "day", "raw", "variant"])
def test_a_large_dataframe_of_a_type(session, name):
    """From 512 values (rows times columns) Snowpark binds arrays into a temporary table."""
    kind, value, expected = VALUES[name]
    schema = T.StructType([T.StructField("N", T.LongType()), T.StructField("C", kind)])
    frame = session.create_dataframe([[n, value if n else None] for n in range(600)], schema=schema)
    check(frame.sort("N").collect(), name, [None] + [expected] * 599)


def test_schema_of_a_table(session):
    session.sql(
        "create table t (i int not null, d number(10, 2), f float, s varchar(5), b boolean, day date, t time,"
        " ntz timestamp_ntz, ltz timestamp_ltz, tz timestamp_tz, raw binary, v variant, a array, o object)"
    ).collect()
    got = {f.name: (str(f.datatype), f.nullable) for f in session.table("t").schema.fields}
    assert got["I"] == ("LongType()", False)
    assert got["D"] == ("DecimalType(10, 2)", True)
    assert got["S"] == ("StringType(5)", True)
    assert [got[n][0] for n in ("F", "B", "DAY", "T", "RAW")] == [
        "DoubleType()",
        "BooleanType()",
        "DateType()",
        "TimeType()",
        "BinaryType()",
    ]
    assert got["NTZ"][0] == "TimestampType(timezone=TimestampTimeZone('ntz'))"
    assert got["LTZ"][0] == "TimestampType(timezone=TimestampTimeZone('ltz'))"
    assert got["TZ"] == ("TimestampType(timezone=TimestampTimeZone('tz'))", True)
    assert [got[n][0] for n in ("V", "A", "O")] == ["VariantType()", "ArrayType(StringType())", "MapType(StringType(), StringType())"]


def test_columns_and_rows(session, emp):
    frame = emp.with_column("twice", F.col("sal") * 2).with_column_renamed("name", "who").drop("dept")
    assert frame.columns == ["ID", "WHO", "SAL", "TWICE"]
    assert [r.TWICE for r in frame.sort("id").collect()] == [200, 400, 600, None]
    assert emp.select("dept").distinct().sort("dept").collect() == [Row(DEPT="x"), Row(DEPT="y")]
    assert emp.sort(F.col("id").desc()).limit(2, offset=1).select("id").collect() == [Row(ID=3), Row(ID=2)]
    assert emp.drop_duplicates("dept").count() == 2
    assert emp.dropna().count() == 3
    assert emp.fillna("?", subset=["name"]).filter(F.col("id") == 4).collect()[0].NAME == "?"
    assert emp.replace("x", "z", subset=["dept"]).filter(F.col("dept") == "z").count() == 2
    assert emp.sample(n=2).count() == 2
    assert emp.first().ID in (1, 2, 3, 4)
    assert len(emp.take(3)) == 3
    case = F.when(F.col("sal") > 150, "high").when(F.col("sal").is_null(), "none").otherwise("low")
    assert [r[0] for r in emp.sort("id").select(case).collect()] == ["low", "high", "high", "none"]
    assert emp.filter(F.col("name").like("a%") | F.col("id").isin(2, 3)).count() == 3
    assert emp.filter(F.col("id").between(2, 3)).count() == 2
    texts = emp.sort("id").select(F.upper("name"), F.concat_ws(F.lit("-"), "dept", "name"), F.substring("name", 1, 1))
    assert texts.collect()[0] == Row("A", "x-a", "a")
    emp.show()
    emp.explain()


def test_sets_joins_and_aggregates(session, emp):
    other = session.create_dataframe([["x", 1]], schema=["dept", "floor"])
    assert emp.union(emp).count() == 4
    assert emp.union_all(emp).count() == 8
    def ids(frame):
        return sorted(r.ID for r in frame.collect())

    first_three = emp.filter(F.col("id") < 4)
    assert ids(emp.intersect(first_three)) == [1, 2, 3]
    assert ids(emp.except_(first_three)) == [4]
    assert emp.union_by_name(emp.select("name", "id", "dept", "sal")).count() == 4
    left = emp.join(other, emp["dept"] == other["dept"], "left").sort("id").collect()
    assert [r.FLOOR for r in left] == [1, 1, None, None]
    assert ids(emp.join(other, "dept", "leftanti")) == [3, 4]
    assert ids(emp.join(other, "dept", "leftsemi")) == [1, 2]
    assert emp.cross_join(other).count() == 4
    totals = emp.agg(F.avg("sal"), F.min("name"), F.max("sal"), F.count_distinct("dept")).collect()[0]
    assert tuple(totals) == (Decimal("200.00000"), "a", Decimal("300.00"), 2)
    assert len(emp.rollup("dept").count().collect()) == 3
    assert len(emp.cube("dept").count().collect()) == 3
    pivot = emp.select("dept", "sal", F.lit("s").alias("k")).pivot("k", ["s"]).sum("sal")
    assert sorted((r[0], r[1]) for r in pivot.collect()) == [("x", 300), ("y", 300)]
    assert emp.select("id", "name", "dept").unpivot("val", "col", ["name", "dept"]).count() == 7
    assert emp.stat.corr("id", "sal") == pytest.approx(1.0)


def test_flatten_and_semi_structured_access(session):
    frame = session.sql("""select parse_json('{"a": {"b": [1, 2]}}') as v""")
    assert frame.select(frame["v"]["a"]["b"][1].cast(T.LongType())).collect()[0][0] == 2
    flat = frame.join_table_function("flatten", frame["v"]["a"]["b"])
    assert [r.VALUE for r in flat.collect()] == ["1", "2"]
    assert session.flatten(F.parse_json(F.lit("[3, 4]"))).count() == 2


def test_views_and_temporary_tables(session, emp):
    emp.create_or_replace_view("seen")
    assert session.table("seen").count() == 4
    emp.write.save_as_table("short_lived", table_type="temporary")
    assert session.table("short_lived").count() == 4
    emp.write.save_as_table("passing", table_type="transient")
    assert session.table("passing").count() == 4
    emp.write.save_as_table("by_name", mode="append")
    emp.select("dept", "id", "sal", "name").write.save_as_table("by_name", mode="append", column_order="name")
    assert session.table("by_name").filter(F.col("name") == "a").count() == 2
    emp.write.save_as_table("remarked", comment="from snowpark")
    shown = {r["name"]: (r["kind"], r["comment"]) for r in session.sql("show tables").collect()}
    assert shown["SHORT_LIVED"][0] == "TEMPORARY"
    assert shown["PASSING"][0] == "TRANSIENT"
    assert shown["REMARKED"][1] == "from snowpark"


def test_write_pandas_and_to_pandas(session):
    frame = pd.DataFrame(
        {"I": [1, 2], "S": ["x", None], "B": [True, False], "AT": pd.to_datetime(["2024-01-02 03:04:05", None])}
    )
    made = session.write_pandas(frame, "W", auto_create_table=True, use_logical_type=True)
    session.write_pandas(frame, "W", use_logical_type=True)
    assert made.count() == 4
    session.write_pandas(frame, "W", overwrite=True, use_logical_type=True)
    got = session.table("W").sort("I").to_pandas()
    pd.testing.assert_frame_equal(got, frame, check_dtype=False)


def test_session_state(session, emp):
    session.query_tag = "day one"
    emp.collect()
    [tag] = session.sql("show parameters like 'QUERY_TAG'").collect()
    assert tag["value"] == "day one"
    assert session.get_current_schema() == '"S"'
    assert session.get_current_warehouse() == '"WH"'
    assert session.get_current_role() == '"PUBLIC"'
    assert session.get_current_user() == '"tester"'
    with session.query_history() as history:
        emp.count()
    assert "count" in history.queries[0].sql_text.lower()
    job = emp.collect_nowait()
    job.result()
    assert session.sql(f"select count(*) from table(result_scan('{job.query_id}'))").collect()[0][0] == 4
    session.sql("begin").collect()
    session.sql("delete from emp").collect()
    assert emp.count() == 0
    session.sql("rollback").collect()
    assert emp.count() == 4


def test_reading_and_writing_a_stage(session, emp):
    session.sql("create stage out").collect()
    emp.write.csv("@out/csv", header=True)
    written = session.read.option("PARSE_HEADER", True).csv("@out/csv")
    assert sorted(r.NAME or "" for r in written.collect()) == ["", "a", "b", "c"]
    emp.write.parquet("@out/parquet", header=True)  # else the columns are `_COL_0`, …
    parquet = session.read.parquet("@out/parquet").collect()
    assert sorted(r["ID"] for r in parquet) == [1, 2, 3, 4]
    assert len(session.sql("list @out").collect()) == 2


def test_more_dataframe_work(session, emp):
    assert [tuple(r) for r in session.range(1, 4).collect()] == [(1,), (2,), (3,)]
    assert len(session.generator(F.seq4(), rowcount=3).collect()) == 3
    split = session.table_function("split_to_table", F.lit("a,b"), F.lit(",")).collect()
    assert [r.VALUE for r in split] == ["a", "b"]
    session.sql("create table a like emp").collect()
    emp.write.insert_into("a")
    assert session.table("a").count() == 4
    emp.write.save_as_table("partly")
    emp.write.save_as_table("partly", mode="overwrite", overwrite_condition=F.col("id") == 1)
    assert session.table("partly").count() == 7
    sets = emp.group_by_grouping_sets(GroupingSets([F.col("dept")], [F.col("id")])).count()
    assert sorted(r.COUNT for r in sets.collect()) == [1, 1, 1, 1, 2, 2]
    # Snowflake names a `PIVOT` column by the cast that Snowpark writes (recorded 2026-12-28).
    crosstab = emp.stat.crosstab("dept", "id")
    assert sorted(crosstab.columns) == ['"CAST(%s AS NUMBER(38,0))"' % n for n in (1, 2, 3, 4)] + ["DEPT"]
