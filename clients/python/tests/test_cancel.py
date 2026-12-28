"""Cancelling a statement from another connection (#1068)."""

import threading

import pytest
import snowflake.connector

ROWS = "(select seq8() s from table(generator(rowcount => 1000000)))"
# A join of a million rows with a million: it does not end by itself.
ENDLESS = f"select sum(x.s + y.s) from {ROWS} x cross join {ROWS} y"


def test_cancel_all_queries_of_another_session(connect):
    busy, other = connect(), connect()
    failed = []

    def run():
        try:
            busy.cursor().execute(ENDLESS)
        except snowflake.connector.errors.ProgrammingError as error:
            failed.append(error)

    statement = threading.Thread(target=run)
    statement.start()
    cancel = f"select system$cancel_all_queries({busy.session_id})"
    # The server may not have the statement yet when the first one arrives.
    while statement.is_alive():
        if other.cursor().execute(cancel).fetchone()[0] != "0 cancelled.":
            break
    statement.join(60)
    assert not statement.is_alive()
    assert [(error.errno, error.sqlstate) for error in failed] == [(604, "57014")]
    assert busy.cursor().execute("select 1").fetchone() == (1,)


def test_a_statement_past_the_session_timeout_is_cancelled(connect):
    cursor = connect().cursor()
    cursor.execute("alter session set statement_timeout_in_seconds = 2")
    with pytest.raises(snowflake.connector.errors.ProgrammingError) as failed:
        cursor.execute(ENDLESS)
    assert (failed.value.errno, failed.value.sqlstate) == (630, "57014")
    assert cursor.execute("select 1").fetchone() == (1,)


def test_the_timeout_of_execute(connect):
    """5.x sends the timeout with the statement; 4.x waits itself and then aborts it."""
    cursor = connect().cursor()
    with pytest.raises(snowflake.connector.errors.ProgrammingError) as failed:
        cursor.execute(ENDLESS, timeout=2)
    sends_it = int(snowflake.connector.__version__.split(".")[0]) >= 5
    assert (failed.value.errno, failed.value.sqlstate) == (630 if sends_it else 604, "57014")
    assert cursor.execute("select 1").fetchone() == (1,)


@pytest.mark.parametrize("query_id", ["00000000-0000-0000-0000-000000000000"])
def test_cancel_query_that_does_not_run(connect, query_id):
    row = connect().cursor().execute(f"select system$cancel_query('{query_id}')").fetchone()
    assert row == ("Identified SQL statement is not currently executing.",)
