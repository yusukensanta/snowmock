"""The usual DataFrame work of Snowpark (#870)."""

import datetime
import json
from decimal import Decimal

import pandas as pd
import pytest
from snowflake.snowpark import Row, Session, Window
from snowflake.snowpark import functions as F
from snowflake.snowpark.exceptions import SnowparkSessionException
from snowflake.snowpark.types import IntegerType, StringType, StructField, StructType


def test_table_select_filter_join(session, emp):
    assert emp.columns == ["ID", "NAME", "DEPT", "SAL"]
    assert emp.count() == 4
    doubled = emp.select("id", (F.col("sal") * 2).alias("d")).filter(F.col("d") > 200).sort("id")
    assert doubled.collect() == [Row(ID=2, D=Decimal("400.00")), Row(ID=3, D=Decimal("600.00"))]
    titles = session.create_dataframe([["x", "X"], ["y", "Y"]], schema=["dept", "title"])
    assert [r.TITLE for r in emp.join(titles, "dept").sort("id").collect()] == ["X", "X", "Y", "Y"]


def test_group_by_and_window(emp):
    assert emp.group_by("dept").agg(F.sum("sal").alias("s"), F.count("*").alias("n")).sort("dept").collect() == [
        Row(DEPT="x", S=Decimal("300.00"), N=2),
        Row(DEPT="y", S=Decimal("300.00"), N=2),
    ]
    by_sal = Window.partition_by("dept").order_by(F.col("sal").desc())
    ranked = emp.select("id", F.row_number().over(by_sal).alias("r")).sort("id").collect()
    assert [r.R for r in ranked] == [2, 1, 1, 2]


def test_create_dataframe(session):
    rows = session.create_dataframe([[1, "a"], [2, None]], schema=["a", "b"])
    assert rows.collect() == [Row(A=1, B="a"), Row(A=2, B=None)]
    frame = pd.DataFrame({"A": [1, 2], "B": ["x", None]})
    assert session.create_dataframe(frame).sort("A").collect() == [Row(A=1, B="x"), Row(A=2, B=None)]


def test_a_large_dataframe_goes_through_a_temporary_table(session):
    large = session.create_dataframe([[i, str(i)] for i in range(1000)], schema=["a", "b"])
    assert large.agg(F.sum("a").alias("s"), F.count("b").alias("n")).collect() == [Row(S=499500, N=1000)]


def test_cache_result(emp):
    cached = emp.cache_result()
    emp._session.sql("delete from emp").collect()
    assert cached.count() == 4


@pytest.mark.parametrize(
    ("mode", "rows"), [("errorifexists", 4), ("ignore", 4), ("append", 8), ("overwrite", 4), ("truncate", 4)]
)
def test_save_as_table(session, emp, mode, rows):
    if mode != "errorifexists":
        emp.write.save_as_table("saved")
    emp.write.save_as_table("saved", mode=mode)
    assert session.table("saved").count() == rows


def test_merge_update_delete(session):
    session.sql("create table target (id int, v string)").collect()
    session.sql("insert into target values (1, 'a'), (2, 'b')").collect()
    source = session.create_dataframe([[2, "B"], [3, "C"]], schema=["id", "v"])
    target = session.table("target")
    merged = target.merge(
        source,
        target["id"] == source["id"],
        [
            F.when_matched().update({"v": source["v"]}),
            F.when_not_matched().insert({"id": source["id"], "v": source["v"]}),
        ],
    )
    assert (merged.rows_inserted, merged.rows_updated) == (1, 1)
    assert target.update({"v": F.lit("z")}, F.col("id") == 1).rows_updated == 1
    assert target.delete(F.col("id") == 2).rows_deleted == 1
    assert target.sort("id").collect() == [Row(ID=1, V="z"), Row(ID=3, V="C")]


def test_to_pandas_and_binds(session, emp):
    assert list(emp.sort("id").to_pandas()["ID"]) == [1, 2, 3, 4]
    assert session.sql("select id from emp where dept = ? order by id", params=["y"]).collect() == [
        Row(ID=3),
        Row(ID=4),
    ]


def test_read_a_csv_from_a_stage_with_a_schema(session, tmp_path):
    (tmp_path / "a.csv").write_text("id,name\n1,x\n2,y\n")
    session.sql("create stage st").collect()
    session.file.put(str(tmp_path / "a.csv"), "@st", auto_compress=False)
    schema = StructType([StructField("id", IntegerType()), StructField("name", StringType())])
    frame = session.read.schema(schema).option("skip_header", 1).csv("@st/a.csv")
    assert frame.collect() == [Row(ID=1, NAME="x"), Row(ID=2, NAME="y")]
    frame.copy_into_table("loaded")
    assert session.table("loaded").count() == 2


def test_a_python_udf_is_refused(session):
    def add(x: int) -> int:
        return x + 1

    with pytest.raises(Exception, match="temporary function in Python is not supported"):
        session.udf.register(add)


def test_closing_a_session(options):
    from snowflake.snowpark import Session

    session = Session.builder.configs(options).create()
    session.close()
    with pytest.raises(SnowparkSessionException):
        session.sql("select 1").collect()


def test_asynchronous_queries(session, emp):
    job = emp.sort("id").collect_nowait()
    assert [r.ID for r in job.result()] == [1, 2, 3, 4]
    assert job.is_done()
    assert emp.count(block=False).result() == 4
    assert [r.ID for r in emp.sort("id").to_local_iterator()] == [1, 2, 3, 4]
    saved = emp.write.save_as_table("saved", block=False)
    saved.result()
    assert session.table("saved").count() == 4


def test_copy_into_table_with_transformations(session, tmp_path):
    (tmp_path / "a.csv").write_text("1,x\n2,y\n")
    session.sql("create stage st").collect()
    session.sql("create table loaded (id int, name string)").collect()
    session.file.put(str(tmp_path / "a.csv"), "@st", auto_compress=False)
    schema = StructType([StructField("id", IntegerType()), StructField("name", StringType())])
    session.read.schema(schema).csv("@st/a.csv").copy_into_table("loaded", transformations=[F.col("$1"), F.col("$2")])
    assert session.table("loaded").sort("id").collect() == [Row(ID=1, NAME="x"), Row(ID=2, NAME="y")]


def test_write_pandas_creates_the_table(session):
    frame = pd.DataFrame({"A": [1, 2], "B": ["x", None]})
    session.write_pandas(frame, "made", auto_create_table=True)
    # Snowpark quotes the name: the table is `"made"`.
    assert session.table('"made"').sort("A").collect() == [Row(A=1, B="x"), Row(A=2, B=None)]


def test_describe(emp):
    rows = {r.SUMMARY: (r.ID, r.NAME, r.SAL) for r in emp.describe().collect()}
    assert rows["count"] == (4.0, "3", 3.0)
    assert rows["mean"] == (2.5, None, 200.0)
    assert rows["max"] == (4.0, "c", 300.0)


def test_read_parquet_without_a_schema(session, tmp_path):
    pd.DataFrame({"id": [1, 2], "Name": ["x", None]}).to_parquet(tmp_path / "a.parquet")
    session.sql("create stage st").collect()
    session.file.put(str(tmp_path / "a.parquet"), "@st", auto_compress=False)
    frame = session.read.parquet("@st/a.parquet")
    assert frame.columns == ['"id"', '"Name"']
    assert frame.collect() == [Row(id=1, Name="x"), Row(id=2, Name=None)]


def test_read_parquet_with_a_pattern_over_files_that_differ(session, tmp_path):
    pd.DataFrame({"id": [1]}).to_parquet(tmp_path / "a.parquet")
    pd.DataFrame({"zzz": [2]}).to_parquet(tmp_path / "b.parquet")
    session.sql("create stage st").collect()
    for name in ("a.parquet", "b.parquet"):
        session.file.put(str(tmp_path / name), "@st/dir", auto_compress=False)
    # The columns of the file that the pattern leaves out are not added: each
    # record is one VARIANT, as when the schema can't be inferred.
    frame = session.read.option("PATTERN", ".*a[.]parquet").parquet("@st/dir/")
    assert frame.columns == ['$1']
    assert [r[0] for r in frame.collect()] == ['{\n  "id": 1\n}']


def test_a_temporary_view_is_the_sessions_own(session, emp, options):
    database = session.get_current_database()
    session.sql("create view v as select 1 as id").collect()
    emp.filter(F.col("dept") == "x").create_or_replace_temp_view("v")
    assert [r.ID for r in session.table("v").sort("id").collect()] == [1, 2]
    emp.create_or_replace_temp_view("v")
    assert session.table("v").count() == 4
    with Session.builder.configs(options).create() as other:
        assert other.table(f"{database}.s.v").collect() == [Row(ID=1)]


def test_read_a_csv_without_a_schema(session, tmp_path):
    (tmp_path / "a.csv").write_text("id,name,day,price\n1,ada,2026-01-02,1.5\n2,bob,,10.25\n")
    session.sql("create stage st").collect()
    session.file.put(str(tmp_path / "a.csv"), "@st")

    frame = session.read.option("PARSE_HEADER", True).csv("@st/a.csv")
    assert [f.name for f in frame.schema.fields] == ['"id"', '"name"', '"day"', '"price"']
    assert [tuple(row) for row in frame.sort('"id"').collect()] == [
        (1, "ada", datetime.date(2026, 1, 2), Decimal("1.50")),
        (2, "bob", None, Decimal("10.25")),
    ]

    # Without the header its line is data, which makes every column text.
    plain = session.read.csv("@st/a.csv")
    assert [f.name for f in plain.schema.fields] == ['"c1"', '"c2"', '"c3"', '"c4"']
    assert plain.count() == 3


def test_read_json_with_an_inferred_schema(session, tmp_path):
    (tmp_path / "a.json").write_text(
        '{"id": 1, "full name": "ada", "tags": ["x"], "at": "2026-01-02 03:04:05"}\n'
        '{"id": 2, "ok": true}\n'
    )
    session.sql("create stage st").collect()
    session.file.put(str(tmp_path / "a.json"), "@st")

    frame = session.read.option("INFER_SCHEMA", True).json("@st/a.json")
    rows = {row["id"]: row for row in frame.collect()}
    assert rows[1]["full name"] == "ada"
    assert rows[1]["at"] == datetime.datetime(2026, 1, 2, 3, 4, 5)
    assert rows[1]["ok"] is None and rows[2]["ok"] is True
    assert json.loads(rows[1]["tags"]) == ["x"]


def test_approx_quantile(emp):
    """`stat.approx_quantile` sends `APPROX_PERCENTILE_ACCUMULATE` and `_ESTIMATE`."""
    assert emp.stat.approx_quantile("sal", [0.0, 0.5, 1.0]) == [100.0, 200.0, 300.0]
