"""COPY INTO <location> with the unmodified connector.

The files that an unload writes are ordinary staged files: the connector
lists and downloads them, and COPY INTO <table> loads them again.
"""

import gzip
import json

import pytest
from snowflake.connector.errors import ProgrammingError


@pytest.fixture
def cur(conn, request):
    """A cursor in a database of its own, with the table T and the stage S."""
    db = f"unload_{request.node.name}".replace("[", "_").replace("]", "")
    c = conn.cursor()
    c.execute(f"create or replace database {db}")
    c.execute("create table t (id number, name varchar, born date)")
    c.execute(
        "insert into t values (1, 'Ada, Countess', '1815-12-10'), (2, 'Grace', null), (3, null, null)"
    )
    c.execute("create stage s")
    yield c
    c.execute(f"drop database {db}")


def rows(cur):
    cur.execute("select id, name, born from t order by id")
    return cur.fetchall()


def test_unload_list_get_and_load(cur, tmp_path):
    before = rows(cur)
    cur.execute("COPY INTO @s/out/people FROM (SELECT * FROM t ORDER BY id) HEADER = TRUE")
    assert [d[0] for d in cur.description] == ["rows_unloaded", "input_bytes", "output_bytes"]
    ((unloaded, input_bytes, output_bytes),) = cur.fetchall()
    assert unloaded == 3

    cur.execute("LIST @s")
    ((name, size, _, _),) = cur.fetchall()
    assert name == "s/out/people_0_0_0.csv.gz"
    assert size == output_bytes

    cur.execute(f"GET @s/out/ file://{tmp_path}")
    assert cur.fetchall()[0][:3] == ("people_0_0_0.csv.gz", size, "DOWNLOADED")
    content = gzip.decompress((tmp_path / "people_0_0_0.csv.gz").read_bytes())
    assert len(content) == input_bytes
    # NULL is the text \N, whose backslash is escaped like any other.
    assert content.decode() == (
        "ID,NAME,BORN\n1,Ada\\, Countess,1815-12-10\n2,Grace,\\\\N\n3,\\\\N,\\\\N\n"
    )

    cur.execute("truncate table t")
    cur.execute("COPY INTO t FROM @s/out/ FILE_FORMAT = (TYPE = CSV SKIP_HEADER = 1)")
    assert cur.fetchone()[1] == "LOADED"
    assert rows(cur) == before


def test_parquet_goes_out_and_back(cur):
    before = rows(cur)
    cur.execute("COPY INTO @s/pq/ FROM t FILE_FORMAT = (TYPE = PARQUET) HEADER = TRUE")
    cur.execute("LIST @s")
    assert [r[0] for r in cur.fetchall()] == ["s/pq/data_0_0_0.snappy.parquet"]
    cur.execute("truncate table t")
    cur.execute(
        "COPY INTO t FROM @s/pq/ FILE_FORMAT = (TYPE = PARQUET) "
        "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
    )
    assert rows(cur) == before


def test_partitions_and_detailed_output(cur, tmp_path):
    cur.execute(
        "COPY INTO @s/by FROM (SELECT OBJECT_CONSTRUCT('id', id) o FROM t) "
        "PARTITION BY ('id=' || o:id::varchar) "
        "FILE_FORMAT = (TYPE = JSON COMPRESSION = NONE) DETAILED_OUTPUT = TRUE"
    )
    query_id = cur.sfqid
    assert [d[0] for d in cur.description] == [
        "PARTITION_NAME",
        "FILE_NAME",
        "FILE_SIZE",
        "ROW_COUNT",
    ]
    files = cur.fetchall()
    assert all(name.startswith(f"{p}/data_{query_id}_") for p, name, _, _ in files)
    assert sorted((p, size, rows) for p, _, size, rows in files) == [
        (f"id={i}", 9, 1) for i in (1, 2, 3)
    ]
    # GET puts the files of all directories into one, so their names differ.
    cur.execute(f"GET @s/by/ file://{tmp_path}")
    loaded = [json.loads(file.read_text())["id"] for file in tmp_path.iterdir()]
    assert sorted(loaded) == [1, 2, 3]


def test_existing_files_need_overwrite(cur):
    cur.execute("COPY INTO @s/one.csv FROM t SINGLE = TRUE")
    with pytest.raises(ProgrammingError) as e:
        cur.execute("COPY INTO @s/one.csv FROM t SINGLE = TRUE")
    assert (e.value.errno, e.value.sqlstate) == (1030, "22000")
    cur.execute("COPY INTO @s/one.csv FROM t SINGLE = TRUE OVERWRITE = TRUE")
    assert cur.fetchone()[0] == 3


def test_a_path_is_taken_as_it_is_written(cur, tmp_path):
    for n, path in enumerate(["a/b", "a//b", "/a/b"]):
        cur.execute(
            f"copy into @s/{path} from (select '{n}') single = true "
            "file_format = (type = csv compression = none)"
        )
    cur.execute("list @s")
    assert [row[0] for row in cur.fetchall()] == ["s//a/b", "s/a//b", "s/a/b"]
    # The driver fetches them over HTTP, where an empty part has to stay.
    for n, path in enumerate(["a/b", "a//b", "/a/b"]):
        target = tmp_path / str(n)
        target.mkdir()
        cur.execute(f"get @s/{path} file://{target}")
        assert (target / "b").read_text() == f"{n}\n", path
