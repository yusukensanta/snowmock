"""PUT, LIST and COPY INTO <table> with the unmodified connector.

The connector does the uploading itself: the answer to a PUT tells it where
to send the files, and it gzips and sends them. So these tests cover the
whole path: the wire format of the PUT answer, the upload endpoint, and the
load of what arrived.
"""

import gzip
import hashlib
from email.utils import parsedate_to_datetime

import pytest
from snowflake.connector import __version__
from snowflake.connector.errors import OperationalError, ProgrammingError

# The suite in connector-4/ runs this file with the last 4.x (#480).
BEFORE_5 = int(__version__.split(".")[0]) < 5


@pytest.fixture
def cur(conn, request):
    """A cursor in a database of its own, with the table T and the stage S."""
    db = f"stage_{request.node.name}".replace("[", "_").replace("]", "")
    c = conn.cursor()
    c.execute(f"create or replace database {db}")
    c.execute("create table t (id number, name varchar, born date)")
    c.execute("create stage s")
    yield c
    c.execute(f"drop database {db}")


def put(cur, path, location="@s", options=""):
    cur.execute(f"PUT file://{path} {location} {options}")
    names = [d[0] for d in cur.description]
    return [dict(zip(names, row)) for row in cur.fetchall()]


def test_copy_goes_on_after_errors(cur, tmp_path):
    src = tmp_path / "people.csv"
    src.write_text("1,Ada,1815-12-10\nx,Grace,1906-12-09\n3,Edsger,someday\n")
    put(cur, src)

    def rows(options):
        cur.execute(f"COPY INTO t FROM @s FILE_FORMAT = (TYPE = CSV) {options}")
        names = [d[0] for d in cur.description]
        return [dict(zip(names, row)) for row in cur.fetchall()]

    errors = rows("VALIDATION_MODE = RETURN_ERRORS")
    assert [(e["LINE"], e["CODE"], e["REJECTED_RECORD"]) for e in errors] == [
        (2, 100038, "x,Grace,1906-12-09\n"),
        (3, 100040, "3,Edsger,someday"),
    ]
    (skipped,) = rows("ON_ERROR = SKIP_FILE")
    assert (skipped["status"], skipped["rows_loaded"], skipped["errors_seen"]) == ("LOAD_FAILED", 0, 2)
    (loaded,) = rows("ON_ERROR = CONTINUE")
    assert (loaded["status"], loaded["rows_loaded"], loaded["error_limit"]) == ("PARTIALLY_LOADED", 1, 3)
    assert loaded["first_error"] == "Numeric value 'x' is not recognized"
    assert cur.execute("select id from t").fetchall() == [(1,)]


def test_copy_json_goes_on_after_errors(cur, tmp_path):
    src = tmp_path / "people.json"
    src.write_text('{"id": 1, "name": "Ada"}\n{"id": "x"}\n{bad}\n{"id": 4, "born": "1815-12-10"}\n')
    put(cur, src)
    cur.execute(
        "COPY INTO t FROM @s FILE_FORMAT = (TYPE = JSON) "
        "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE ON_ERROR = CONTINUE"
    )
    names = [d[0] for d in cur.description]
    (loaded,) = [dict(zip(names, row)) for row in cur.fetchall()]
    assert (loaded["status"], loaded["rows_parsed"], loaded["errors_seen"]) == ("PARTIALLY_LOADED", 4, 2)
    assert loaded["first_error"] == 'Failed to cast variant value "x" to FIXED'
    assert cur.execute("select id, name from t order by id").fetchall() == [(1, "Ada"), (4, None)]


def test_copy_matches_the_names_of_a_csv_header(cur, tmp_path):
    src = tmp_path / "people.csv"
    src.write_text("born, Name ,id\n1815-12-10, Ada ,1\n1906-12-09,Grace,2\n")
    put(cur, src)
    cur.execute(
        "COPY INTO t FROM @s FILE_FORMAT = (TYPE = CSV PARSE_HEADER = TRUE TRIM_SPACE = TRUE) "
        "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
    )
    rows = cur.execute("select id, name, born::varchar from t order by id").fetchall()
    assert rows == [(1, "Ada", "1815-12-10"), (2, "Grace", "1906-12-09")]


def test_put_list_copy_csv(cur, tmp_path):
    src = tmp_path / "people.csv"
    src.write_text("1,Ada,1815-12-10\n2,Grace,1906-12-09\n3,,\n")

    (uploaded,) = put(cur, src)
    assert uploaded["source"] == "people.csv"
    assert uploaded["target"] == "people.csv.gz"
    assert uploaded["status"] == "UPLOADED"
    assert uploaded["source_size"] == src.stat().st_size

    cur.execute("LIST @s")
    assert [d[0] for d in cur.description] == ["name", "size", "md5", "last_modified"]
    ((name, size, md5, modified),) = cur.fetchall()
    assert name == "s/people.csv.gz"
    assert size == uploaded["target_size"]
    assert len(md5) == 32
    assert parsedate_to_datetime(modified).tzname() == "UTC"

    cur.execute("COPY INTO t FROM @s")
    assert [d[0] for d in cur.description] == [
        "file",
        "status",
        "rows_parsed",
        "rows_loaded",
        "error_limit",
        "errors_seen",
        "first_error",
        "first_error_line",
        "first_error_character",
        "first_error_column_name",
    ]
    assert cur.fetchall() == [("s/people.csv.gz", "LOADED", 3, 3, 1, 0, None, None, None, None)]

    cur.execute("select id, name, born from t order by id")
    rows = cur.fetchall()
    assert [(r[0], r[1], str(r[2]) if r[2] else None) for r in rows] == [
        (1, "Ada", "1815-12-10"),
        (2, "Grace", "1906-12-09"),
        (3, None, None),
    ]

    # The same file is not loaded twice.
    cur.execute("COPY INTO t FROM @s")
    assert cur.fetchall() == [("Copy executed with 0 files processed.",)]
    cur.execute("select count(*) from t")
    assert cur.fetchone() == (3,)


def test_put_stores_the_bytes_the_connector_sends(cur, tmp_path):
    """What LIST reports is the gzip file the connector made."""
    src = tmp_path / "a.csv"
    src.write_text("1,x,2020-01-01\n")
    put(cur, src, options="AUTO_COMPRESS = FALSE")
    cur.execute("LIST @s")
    ((name, size, md5, _),) = cur.fetchall()
    assert (name, size) == ("s/a.csv", src.stat().st_size)
    assert md5 == hashlib.md5(src.read_bytes()).hexdigest()

    # A file that is already gzip is uploaded as it is.
    packed = tmp_path / "b.csv.gz"
    packed.write_bytes(gzip.compress(b"2,y,2021-02-02\n"))
    (uploaded,) = put(cur, packed)
    assert uploaded["target"] == "b.csv.gz"
    assert uploaded["source_compression"].upper() == "GZIP"
    cur.execute("LIST @s PATTERN = '.*[.]gz'")
    ((name, size, md5, _),) = cur.fetchall()
    assert (name, size) == ("s/b.csv.gz", packed.stat().st_size)
    assert md5 == hashlib.md5(packed.read_bytes()).hexdigest()

    cur.execute("COPY INTO t FROM @s")
    assert sorted(r[0] for r in cur.fetchall()) == ["s/a.csv", "s/b.csv.gz"]
    cur.execute("select id, name from t order by id")
    assert cur.fetchall() == [(1, "x"), (2, "y")]


def test_put_a_file_that_is_already_staged(cur, tmp_path):
    src = tmp_path / "a.csv"
    src.write_text("1,first,2020-01-01\n")
    assert put(cur, src)[0]["status"] == "UPLOADED"

    # Without OVERWRITE the staged file stays, whatever the local one holds now.
    src.write_text("2,second,2020-01-02\n")
    # A connector before 5 doesn't notice that it was there.
    assert put(cur, src)[0]["status"] == ("UPLOADED" if BEFORE_5 else "SKIPPED")
    cur.execute("COPY INTO t FROM @s")
    cur.execute("select name from t")
    assert cur.fetchall() == [("first",)]

    assert put(cur, src, options="OVERWRITE = TRUE")[0]["status"] == "UPLOADED"
    cur.execute("COPY INTO t FROM @s")
    cur.execute("select name from t order by id")
    assert cur.fetchall() == [("first",), ("second",)]


def test_put_several_files_into_a_path(cur, tmp_path):
    for i in range(3):
        (tmp_path / f"part_{i}.csv").write_text(f"{i},n{i},2020-01-0{i + 1}\n")
    (tmp_path / "other.txt").write_text("not this one\n")

    uploaded = put(cur, tmp_path / "part_*.csv", "@s/in/2026")
    assert sorted(u["target"] for u in uploaded) == [f"part_{i}.csv.gz" for i in range(3)]

    cur.execute("LIST @s/in/")
    assert [r[0] for r in cur.fetchall()] == [f"s/in/2026/part_{i}.csv.gz" for i in range(3)]

    cur.execute("COPY INTO t FROM @s/in/2026/ FILES = ('part_1.csv.gz')")
    assert [r[0] for r in cur.fetchall()] == ["s/in/2026/part_1.csv.gz"]
    cur.execute("COPY INTO t FROM @s PATTERN = '.*part_[02][.]csv[.]gz'")
    assert len(cur.fetchall()) == 2
    cur.execute("select id from t order by id")
    assert cur.fetchall() == [(0,), (1,), (2,)]


def test_user_and_table_stages(cur, tmp_path):
    src = tmp_path / "mine.csv"
    src.write_text("5,me,2020-05-05\n")
    put(cur, src, "@%t")
    cur.execute("LIST @%t")
    assert [r[0] for r in cur.fetchall()] == ["mine.csv.gz"]
    cur.execute("COPY INTO t FROM @%t")
    assert cur.fetchall()[0][:2] == ("mine.csv.gz", "LOADED")

    put(cur, src, f"@~/{cur.connection.session_id}", "OVERWRITE = TRUE")
    cur.execute(f"LIST @~/{cur.connection.session_id}/")
    assert [r[0] for r in cur.fetchall()] == [f"{cur.connection.session_id}/mine.csv.gz"]


def test_copy_with_a_file_format(cur, tmp_path):
    src = tmp_path / "quoted.csv"
    src.write_text('id;name;born\n1;"Lovelace; Ada";1815-12-10\n2;NULL;NULL\n')
    put(cur, src)
    cur.execute(
        "COPY INTO t FROM @s FILE_FORMAT = (TYPE = CSV FIELD_DELIMITER = ';' SKIP_HEADER = 1 "
        "FIELD_OPTIONALLY_ENCLOSED_BY = '\"' NULL_IF = ('NULL'))"
    )
    assert cur.fetchall()[0][1:4] == ("LOADED", 2, 2)
    cur.execute("select id, name, born from t order by id")
    rows = cur.fetchall()
    assert (rows[0][0], rows[0][1]) == (1, "Lovelace; Ada")
    assert rows[1] == (2, None, None)


def test_a_bad_record_loads_nothing(cur, tmp_path):
    (tmp_path / "good.csv").write_text("1,a,2020-01-01\n")
    (tmp_path / "bad.csv").write_text("2,b,2020-01-02\n3,c\n")
    put(cur, tmp_path / "*.csv")
    with pytest.raises(ProgrammingError) as failed:
        cur.execute("COPY INTO t FROM @s")
    assert failed.value.errno == 100068
    assert failed.value.sqlstate == "22000"
    assert "File 'bad.csv.gz', line 2, character 4" in failed.value.msg
    cur.execute("select count(*) from t")
    assert cur.fetchone() == (0,)


def test_errors(cur, tmp_path):
    src = tmp_path / "a.csv"
    src.write_text("1,a,2020-01-01\n")
    with pytest.raises(ProgrammingError) as failed:
        cur.execute(f"PUT file://{src} @no_such_stage")
    assert failed.value.errno == 2003
    with pytest.raises(ProgrammingError) as failed:
        cur.execute("COPY INTO t FROM @s FILE_FORMAT = (TYPE = AVRO)")
    assert failed.value.errno == 13
    assert failed.value.sqlstate == "0A000"
    assert "TYPE = AVRO is not supported by snowmock yet" in failed.value.msg
    if BEFORE_5:
        assert "SNOWMOCK-0001" in failed.value.msg


def test_truncate_lets_the_same_file_load_again(cur, tmp_path):
    src = tmp_path / "a.csv"
    src.write_text("1,a,2020-01-01\n")
    put(cur, src)
    cur.execute("COPY INTO t FROM @s")

    # Deleting the rows doesn't forget the load.
    cur.execute("DELETE FROM t")
    cur.execute("COPY INTO t FROM @s")
    assert cur.fetchall() == [("Copy executed with 0 files processed.",)]

    cur.execute("TRUNCATE TABLE t")
    cur.execute("COPY INTO t FROM @s")
    assert cur.fetchall()[0][:4] == ("s/a.csv.gz", "LOADED", 1, 1)
    cur.execute("select count(*) from t")
    assert cur.fetchone() == (1,)


def test_get_downloads_what_was_put(cur, tmp_path):
    src = tmp_path / "in" / "people.csv"
    src.parent.mkdir()
    src.write_text("1,Ada,1815-12-10\n2,Grace,1906-12-09\n")
    put(cur, src, "@s/dir")
    plain = tmp_path / "in" / "plain.txt"
    plain.write_text("as it is\n")
    put(cur, plain, "@s", "AUTO_COMPRESS = FALSE")

    out = tmp_path / "out"
    out.mkdir()
    cur.execute(f"GET @s file://{out}")
    names = [d[0] for d in cur.description]
    rows = [dict(zip(names, row)) for row in cur.fetchall()]
    assert sorted(r["file"] for r in rows) == ["people.csv.gz", "plain.txt"]
    assert {r["status"] for r in rows} == {"DOWNLOADED"}
    assert gzip.decompress((out / "people.csv.gz").read_bytes()) == src.read_bytes()
    assert (out / "plain.txt").read_bytes() == plain.read_bytes()

    # A path and a pattern choose among the files.
    one = tmp_path / "one"
    one.mkdir()
    cur.execute(f"GET @s/dir/ file://{one} PATTERN = '.*[.]gz'")
    assert [r[0] for r in cur.fetchall()] == ["people.csv.gz"]
    assert [p.name for p in one.iterdir()] == ["people.csv.gz"]

    # Nothing matches: the driver raises (recorded with 4.8.1).
    for statement in [f"GET @s/nothing file://{one}", f"GET @s file://{one} PATTERN = 'nope'"]:
        with pytest.raises(OperationalError) as none:
            cur.execute(statement)
        assert none.value.errno == 253006


def test_remove(cur, tmp_path):
    for name in ["a.csv", "b.csv", "c.txt"]:
        (tmp_path / name).write_text("1,x,2020-01-01\n")
    put(cur, tmp_path / "*.csv", "@s")
    put(cur, tmp_path / "c.txt", "@s/other")

    cur.execute("REMOVE @s PATTERN = '.*b[.]csv[.]gz'")
    assert [d[0] for d in cur.description] == ["name", "result"]
    assert cur.fetchall() == [("s/b.csv.gz", "removed")]
    cur.execute("RM @s/other/")
    assert cur.fetchall() == [("s/other/c.txt.gz", "removed")]
    cur.execute("LIST @s")
    assert [r[0] for r in cur.fetchall()] == ["s/a.csv.gz"]
    cur.execute("REMOVE @s")
    cur.execute("REMOVE @s")
    assert cur.fetchall() == []
    cur.execute("LIST @s")
    assert cur.fetchall() == []


def test_json_files(cur, tmp_path):
    src = tmp_path / "events.json"
    src.write_text('{"id": 1, "who": {"name": "Ada"}, "tags": ["x"]}\n{"id": 2, "name": "Grace"}\n')
    put(cur, src)
    cur.execute("create table raw (v variant)")
    cur.execute("COPY INTO raw FROM @s FILE_FORMAT = (TYPE = JSON)")
    assert cur.fetchone()[1:4] == ("LOADED", 2, 2)
    cur.execute("select v:id::int, v:who.name::varchar, v:tags[0]::varchar from raw order by 1")
    assert cur.fetchall() == [(1, "Ada", "x"), (2, None, None)]

    cur.execute(
        "COPY INTO t (id, name) FROM (SELECT $1:id, coalesce($1:name::varchar, $1:who.name::varchar) FROM @s) "
        "FILE_FORMAT = (TYPE = JSON)"
    )
    cur.execute(
        "COPY INTO t FROM @s FILE_FORMAT = (TYPE = JSON) "
        "MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE FORCE = TRUE"
    )
    cur.execute("select id, name from t order by id, name")
    assert cur.fetchall() == [(1, "Ada"), (1, None), (2, "Grace"), (2, "Grace")]

    broken = tmp_path / "broken.json"
    broken.write_text('{"id": }')
    put(cur, broken, "@s/broken/")
    with pytest.raises(ProgrammingError) as e:
        cur.execute("COPY INTO raw FROM @s/broken/ FILE_FORMAT = (TYPE = JSON)")
    assert (e.value.errno, e.value.sqlstate) == (100069, "22P02")
    assert "line 1, character 8\n  Row 0, column V" in e.value.msg


def test_select_from_staged_files(cur, tmp_path):
    (tmp_path / "a.csv").write_text("id,name\n1,Ada\n2,Grace\n")
    (tmp_path / "x.json").write_text('{"id": 1, "tags": ["a", "b"]}\n{"id": 2, "tags": []}\n')
    put(cur, tmp_path / "a.csv", "@s/csv")
    put(cur, tmp_path / "x.json", "@s/json")
    cur.execute("create file format with_header type = csv skip_header = 1")
    cur.execute("create file format js type = json")

    cur.execute(
        "select $1, t.$2, upper($2), $3, metadata$filename, metadata$file_row_number "
        "from @s/csv (file_format => 'with_header') t order by $1"
    )
    assert [d[0] for d in cur.description] == [
        "$1",
        "$2",
        "UPPER($2)",
        "$3",
        "METADATA$FILENAME",
        "METADATA$FILE_ROW_NUMBER",
    ]
    assert cur.fetchall() == [
        ("1", "Ada", "ADA", None, "csv/a.csv.gz", 1),
        ("2", "Grace", "GRACE", None, "csv/a.csv.gz", 2),
    ]

    cur.execute(
        "select c.$2, f.value::varchar "
        "from @s/csv (file_format => with_header) c "
        "join @s/json (file_format => js, pattern => '.*[.]json[.]gz') j on j.$1:id = c.$1, "
        "lateral flatten(input => j.$1:tags) f where c.$2 = %s order by f.index",
        ("Ada",),
    )
    assert cur.fetchall() == [("Ada", "a"), ("Ada", "b")]

    cur.execute("insert into t (id, name) select $1, $2 from @s/csv (file_format => 'with_header')")
    cur.execute("select id, name from t order by id")
    assert cur.fetchall() == [(1, "Ada"), (2, "Grace")]

    with pytest.raises(ProgrammingError) as e:
        cur.execute("select * from @s")
    assert (e.value.errno, e.value.sqlstate) == (1080, "42601")


def test_describe_a_query_over_staged_files(cur, tmp_path):
    (tmp_path / "a.csv").write_text("1,Ada\n")
    put(cur, tmp_path / "a.csv")
    described = cur.describe("select $1, metadata$file_row_number n from @s")
    assert [d.name for d in described] == ["$1", "N"]


def test_a_null_if_string_in_parentheses_is_one_string(cur, tmp_path):
    src = tmp_path / "a.csv"
    src.write_text("1,(x)\n2,x\n")
    put(cur, src)
    cur.execute("COPY INTO t (id, name) FROM @s FILE_FORMAT = (TYPE = CSV NULL_IF = '(x)')")
    assert cur.execute("select id, name from t order by id").fetchall() == [(1, None), (2, "x")]
