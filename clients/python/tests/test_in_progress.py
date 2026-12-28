"""A statement that isn't answered at once is asked for by the driver (#1257).

The server here says of every statement that doesn't end at once that it still
runs, as it does after 45 seconds otherwise.
"""

import os
import subprocess
from pathlib import Path

import pytest
import snowflake.connector
from conftest import REPO, _free_port, _wait_for_health

ROWS = "(select seq8() s from table(generator(rowcount => 1000000)))"
ENDLESS = f"select sum(x.s + y.s) from {ROWS} x cross join {ROWS} y"


@pytest.fixture(scope="module")
def cursor():
    binary = Path(os.environ.get("SNOWMOCK_BIN", REPO / "target" / "debug" / "snowmock"))
    port = _free_port()
    env = {**os.environ, "SNOWMOCK_LOG": "warn"}
    proc = subprocess.Popen(
        [binary, "--host", "127.0.0.1", "--port", str(port), "--answer-within", "0"], env=env
    )
    try:
        _wait_for_health(f"http://127.0.0.1:{port}/healthz", proc)
        connection = snowflake.connector.connect(
            account="snowmock",
            user="tester",
            # snowmock accepts any credentials; this is not a secret.
            password=os.environ.get("SNOWMOCK_PASSWORD", "tester"),
            host="127.0.0.1",
            port=port,
            protocol="http",
            enable_server_session_keep_alive_auto_detection=False,
        )
        with connection, connection.cursor() as cursor:
            yield cursor
    finally:
        proc.terminate()
        proc.wait(timeout=10)


def test_a_statement_that_is_polled_gives_its_rows_once(cursor):
    cursor.execute("create or replace database polled")
    cursor.execute("create table t (a int, s varchar)")
    cursor.execute("insert into t select seq4(), 'x' from table(generator(rowcount => 20000))")
    assert cursor.fetchone() == (20000,)
    cursor.execute("select a, s from t order by a")
    assert cursor.fetchall() == [(i, "x") for i in range(20000)]


def test_the_error_of_a_statement_that_is_polled(cursor):
    with pytest.raises(snowflake.connector.errors.ProgrammingError) as failed:
        cursor.execute("select * from nothing_here")
    assert (failed.value.errno, failed.value.sqlstate) == (2003, "42S02")


def test_the_timeout_of_a_statement_that_is_polled(cursor):
    with pytest.raises(snowflake.connector.errors.ProgrammingError) as failed:
        cursor.execute(ENDLESS, timeout=2)
    assert failed.value.sqlstate == "57014"
    assert cursor.execute("select 1").fetchone() == (1,)
