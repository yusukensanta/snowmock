"""LAST_QUERY_ID and RESULT_SCAN with the ids that the driver has."""

import pytest
from snowflake.connector.errors import DatabaseError, ProgrammingError
from test_cancel import ENDLESS


def test_a_result_is_read_again_by_its_id(conn):
    cur = conn.cursor()
    cur.execute("select column1 as n, column2 as s from values (1, 'a'), (2, 'b')")
    query_id = cur.sfqid
    cur.execute("select last_query_id()")
    assert cur.fetchone() == (query_id,)
    cur.execute(f"select s from table(result_scan('{query_id}')) where n = 2")
    assert cur.fetchall() == [("b",)]
    cur.execute("select max(n) from table(result_scan(%s))", (query_id,))
    assert cur.fetchone() == (2,)


def test_show_is_filtered_by_a_query(conn):
    cur = conn.cursor()
    cur.execute("show parameters")
    cur.execute(
        'select "key", "default" from table(result_scan(last_query_id()))'
        " where \"key\" = 'TIMEZONE'"
    )
    assert cur.fetchall() == [("TIMEZONE", "America/Los_Angeles")]


def test_a_driver_fetches_an_old_result(conn):
    cur = conn.cursor()
    cur.execute("select column1 as n, column2 as s from values (1, 'a'), (2, 'b')")
    query_id = cur.sfqid
    cur.execute("select 3")

    old = conn.cursor().query_result(query_id)
    assert old.sfqid == query_id
    assert [c.name for c in old.description] == ["N", "S"]
    assert old.fetchall() == [(1, "a"), (2, "b")]

    later = conn.cursor()
    later.get_results_from_sfqid(query_id)
    assert later.fetchall() == [(1, "a"), (2, "b")]


def test_an_unknown_result_is_not_found(conn):
    with pytest.raises(ProgrammingError) as failed:
        conn.cursor().query_result("01234567-89ab-cdef-0123-456789abcdef")
    assert failed.value.errno == 709


def test_an_asynchronous_query(conn):
    cur = conn.cursor()
    query_id = cur.execute_async("select 2 as two")["queryId"]
    cur.get_results_from_sfqid(query_id)
    assert cur.fetchall() == [(2,)]
    assert not conn.is_still_running(conn.get_query_status(query_id))


def test_an_asynchronous_query_runs_after_its_answer(conn, connect):
    """It can be watched and cancelled from another session meanwhile (#1201)."""
    cur = conn.cursor()
    query_id = cur.execute_async(ENDLESS)["queryId"]
    assert conn.is_still_running(conn.get_query_status(query_id))
    other = connect().cursor()
    other.execute(f"select system$cancel_query('{query_id}')")
    with pytest.raises(DatabaseError) as cancelled:
        cur.get_results_from_sfqid(query_id)
        cur.fetchall()
    assert cancelled.value.errno == 604


def test_an_asynchronous_query_is_cancelled_by_its_own_session(conn):
    """As Snowpark's ``AsyncJob.cancel()`` does it."""
    cur = conn.cursor()
    query_id = cur.execute_async(ENDLESS)["queryId"]
    said = conn.cursor().execute(f"select system$cancel_query('{query_id}')")
    assert said.fetchone() == (f"query [{query_id}] terminated.",)
    assert conn.is_an_error(conn.get_query_status(query_id))


@pytest.mark.parametrize(
    "sql",
    ["select 1/0 from table(p())", "execute immediate $$ begin return 1/0; end $$"],
)
def test_an_asynchronous_id_is_the_whole_statements(conn, sql):
    cur = conn.cursor()
    cur.execute("create database if not exists async_ids")
    cur.execute("use schema async_ids.public")
    cur.execute(
        "create or replace temporary procedure p() returns table (a int) language sql"
        " as $$ declare r resultset default (select 1 as a); begin return table(r); end $$"
    )
    query_id = cur.execute_async(sql)["queryId"]
    with pytest.raises(DatabaseError):
        cur.get_results_from_sfqid(query_id)
        cur.fetchall()
    assert conn.is_an_error(conn.get_query_status(query_id))


def test_an_asynchronous_query_fails_when_it_is_read(conn):
    cur = conn.cursor()
    query_id = cur.execute_async("select 1/0")["queryId"]
    with pytest.raises(DatabaseError) as failed:
        cur.get_results_from_sfqid(query_id)
        cur.fetchall()
    assert failed.value.errno == 100051


def test_a_failed_statement_has_no_result(conn):
    with pytest.raises(ProgrammingError) as failed:
        conn.cursor().execute("select 1/0")
    query_id = failed.value.sfqid
    assert conn.is_an_error(conn.get_query_status(query_id))
    with pytest.raises(ProgrammingError) as again:
        conn.cursor().query_result(query_id)
    assert again.value.errno == 100051
