"""Requests of several statements with the unmodified connector (#1366)."""

import pytest
import snowflake.connector.errors


def test_each_result_is_read_in_turn(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute("select 1 as a; select 'x;' as b", num_statements=2)
        assert cur.fetchall() == [(1,)]
        assert cur.nextset()
        assert cur.fetchall() == [("x;",)]
        assert not cur.nextset()


def test_a_wrong_count_and_a_failure(connect):
    with connect() as conn, conn.cursor() as cur:
        with pytest.raises(snowflake.connector.errors.ProgrammingError) as failed:
            cur.execute("select 1; select 2", num_statements=3)
        assert failed.value.errno == 8
        with pytest.raises(snowflake.connector.errors.ProgrammingError) as failed:
            cur.execute("select 1; select * from nope.nope.nope", num_statements=0)
        assert failed.value.errno == 2003


def test_a_request_that_is_not_waited_for(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute_async("select 1; select 2", num_statements=2)
        cur.get_results_from_sfqid(cur.sfqid)
        assert cur.fetchall() == [(1,)]
        assert cur.nextset()
        assert cur.fetchall() == [(2,)]
