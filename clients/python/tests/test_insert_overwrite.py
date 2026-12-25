"""INSERT OVERWRITE: the new rows replace the table's, in one statement.

Not recorded from a real account yet; docs/internals/micro-partitions.md lists what to check.
"""

import pytest
from snowflake.connector import DatabaseError


@pytest.fixture
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_overwrite")
        cur.execute("create table t (id int not null, v varchar(3) default 'new')")
        cur.execute("insert into t values (1, 'a'), (2, 'b'), (3, 'c')")
        yield cur
        cur.execute("drop database if exists py_overwrite")


def rows(cur):
    return cur.execute("select * from t order by id").fetchall()


def test_overwrite_replaces_the_rows_and_counts_the_new_ones(cur):
    cur.execute("insert overwrite into t values (10, 'x'), (11, 'y')")
    assert [d.name for d in cur.description] == ["number of rows inserted"]
    assert cur.fetchall() == [(2,)]
    assert cur.rowcount == 2
    assert rows(cur) == [(10, "x"), (11, "y")]
    # The source reads the table as it was; a column left out gets its default.
    cur.execute("insert overwrite into t (id) select id + 1 from t where id > 10")
    assert cur.rowcount == 1
    assert rows(cur) == [(12, "new")]
    cur.execute("insert overwrite into t select * from t where false")
    assert cur.rowcount == 0
    assert rows(cur) == []


@pytest.mark.parametrize(
    ("sql", "errno"),
    [
        ("insert overwrite into t values (4, 'much too long')", 100074),
        ("insert overwrite into t values (null, 'd')", 100072),
        ("insert overwrite into t values (4)", 2020),
        ("insert overwrite into no_such_table values (4, 'd')", 2003),
    ],
)
def test_a_failed_overwrite_keeps_the_old_rows(cur, sql, errno):
    with pytest.raises(DatabaseError) as error:
        cur.execute(sql)
    assert error.value.errno == errno
    assert rows(cur) == [(1, "a"), (2, "b"), (3, "c")]


def test_a_copy_loads_the_same_file_again_after_an_overwrite(cur, tmp_path):
    src = tmp_path / "rows.csv"
    src.write_text("7,g\n8,h\n")
    cur.execute("create stage s")
    cur.execute(f"PUT file://{src} @s")
    cur.execute("copy into t from @s")
    assert cur.fetchall()[0][1] == "LOADED"
    cur.execute("insert overwrite into t values (1, 'a')")
    cur.execute("copy into t from @s")
    assert cur.fetchall()[0][1] == "LOADED"
    assert rows(cur) == [(1, "a"), (7, "g"), (8, "h")]
