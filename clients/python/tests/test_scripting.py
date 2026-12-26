"""Snowflake Scripting through the connector."""

import pytest
from snowflake.connector import ProgrammingError


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_scripting")
        cur.execute("create table t (a int, b varchar)")
        yield cur
        cur.execute("drop database if exists py_scripting")


def test_execute_immediate_answers_as_the_statement_in_it(cur):
    cur.execute("execute immediate $$insert into t values (1, 'x'), (2, 'y')$$")
    assert cur.rowcount == 2
    cur.execute("execute immediate 'select a, b from t order by a'")
    assert [c.name for c in cur.description] == ["A", "B"]
    assert cur.fetchall() == [(1, "x"), (2, "y")]


def test_the_query_id_is_that_of_the_answer(cur):
    cur.execute("execute immediate 'select max(a) as m from t'")
    assert cur.execute(f"select m from table(result_scan('{cur.sfqid}'))").fetchone() == (2,)


def test_the_text_in_a_variable(cur):
    cur.execute("set q = 'select count(*) from t'")
    assert cur.execute("execute immediate $q").fetchone() == (2,)


def test_an_error_is_that_of_the_text(cur):
    with pytest.raises(ProgrammingError) as error:
        cur.execute("execute immediate 'select nosuch from t'")
    assert error.value.errno == 904


def test_a_file_transfer_is_refused(cur):
    with pytest.raises(ProgrammingError, match="SNOWMOCK-0001|not supported"):
        cur.execute("execute immediate 'put file:///tmp/nosuch @~'")
