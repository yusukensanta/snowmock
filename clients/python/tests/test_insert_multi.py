"""INSERT ALL and INSERT FIRST: the result has a count for each table, and
`rowcount` is their sum.

Results and errors are as recorded from Snowflake (docs/internals/multi-table-insert.md).
"""

import pytest
from snowflake.connector import DatabaseError


@pytest.fixture
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_multi")
        cur.execute("create table small (id int, amount int)")
        cur.execute("create table large (id int not null, amount int)")
        yield cur
        cur.execute("drop database if exists py_multi")


def rows(cur, table):
    return cur.execute(f"select * from {table} order by id").fetchall()


def test_each_table_has_a_count(cur):
    cur.execute(
        "insert first when amount > %s then into large else into small "
        "select * from values (1, 10), (2, 500), (3, 700) as s(id, amount)",
        (100,),
    )
    assert [d.name for d in cur.description] == [
        "number of rows inserted into LARGE",
        "number of rows inserted into SMALL",
    ]
    assert cur.fetchall() == [(2, 1)]
    assert cur.rowcount == 3
    assert rows(cur, "small") == [(1, 10)]
    assert rows(cur, "large") == [(2, 500), (3, 700)]


def test_a_failed_statement_writes_no_table(cur):
    with pytest.raises(DatabaseError) as error:
        cur.execute("insert all into small (id) values (x) into large (id) values (null) select 1 x")
    assert error.value.errno == 100072
    assert rows(cur, "small") == []
