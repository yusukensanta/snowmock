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


@pytest.mark.parametrize("query_id", ["00000000-0000-0000-0000-000000000000"])
def test_cancel_query_that_does_not_run(connect, query_id):
    row = connect().cursor().execute(f"select system$cancel_query('{query_id}')").fetchone()
    assert row == ("Identified SQL statement is not currently executing.",)
