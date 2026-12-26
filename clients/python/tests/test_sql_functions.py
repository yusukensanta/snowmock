"""Functions written in SQL, created and called through the connector."""

import pytest
from snowflake.connector import ProgrammingError


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_functions")
        cur.execute("create table prices (item varchar, net number(10,2))")
        cur.execute("insert into prices values ('pen', 1.50), ('ink', 7)")
        cur.execute(
            "create function gross(net number(10,2), rate number(4,3) default 0.081) returns number(12,2)"
            " as $$ round(net * (1 + rate), 2) $$"
        )
        yield cur
        cur.execute("drop database if exists py_functions")


def test_a_call_over_a_table_with_a_default_and_a_name(cur):
    rows = cur.execute("select item, gross(net), gross(net, rate => 0.026) from prices order by item").fetchall()
    assert [(item, float(a), float(b)) for item, a, b in rows] == [("ink", 7.57, 7.18), ("pen", 1.62, 1.54)]


def test_a_query_in_the_body_and_a_bind(cur):
    cur.execute("create function cheaper(n number(10,2)) returns int as 'select count(*) from prices where net < n'")
    assert cur.execute("select cheaper(%s)", (5,)).fetchone() == (1,)


def test_wrong_arguments_have_snowflakes_code(cur):
    with pytest.raises(ProgrammingError) as error:
        cur.execute("select gross(true)")
    assert error.value.errno == 1044
    assert error.value.sqlstate == "42P13"
