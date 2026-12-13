import re
from decimal import Decimal

import pytest
from snowflake.connector import ProgrammingError
from snowflake.connector.constants import FIELD_ID_TO_NAME


def test_connects_runs_select_1_and_closes(connect):
    conn = connect()
    cur = conn.cursor()
    assert cur.execute("select 1").fetchall() == [(1,)]
    assert re.fullmatch(r"[0-9a-f-]{36}", cur.sfqid)
    conn.close()
    assert conn.is_closed()


def test_applies_the_context_requested_at_login(connect):
    # Snowflake ignores a requested database or schema that does not exist,
    # so create them first (in another session).
    with connect() as setup:
        setup.cursor().execute("create database if not exists py_analytics")
        setup.cursor().execute("create schema if not exists py_analytics.raw")

    with connect(user="alice", role="sysadmin", database="py_analytics", schema="raw") as conn:
        row = conn.cursor().execute(
            "select current_user(), current_role(), current_database(), current_schema(), current_warehouse()"
        ).fetchone()
    assert row == ("ALICE", "SYSADMIN", "PY_ANALYTICS", "RAW", None)


def test_session_parameters_sent_at_login_show_at_session_level(connect):
    sent = {
        "timezone": "Asia/Tokyo",  # names are case-insensitive
        "QUERY_TAG": "probe",
        "CLIENT_PREFETCH_THREADS": "7",  # a number as text
        "AUTOCOMMIT": False,
        "STATEMENT_TIMEOUT_IN_SECONDS": 60,  # a warehouse parameter
        "CLIENT_RESULT_CHUNK_SIZE": "abc",  # wrong type: ignored
        "LOCK_TIMEOUT": 2.5,  # not a whole number: ignored
        "NETWORK_POLICY": "nope",  # a user object parameter: ignored
        "NOT_A_PARAMETER_XYZ": "x",  # unknown: ignored
    }
    with connect(session_parameters=sent) as conn:
        cur = conn.cursor()
        cur.execute("show parameters in session")
        names = [d.name for d in cur.description]
        rows = {r[0]: dict(zip(names, r)) for r in cur.fetchall()}
        no_scope = cur.execute("show parameters like 'TIMEZONE'").fetchall()
        in_account = cur.execute("show parameters like 'TIMEZONE' in account").fetchall()

    def shown(key):
        return rows[key]["value"], rows[key]["default"], rows[key]["level"]

    assert shown("TIMEZONE") == ("Asia/Tokyo", "America/Los_Angeles", "SESSION")
    assert shown("QUERY_TAG") == ("probe", "", "SESSION")
    assert shown("CLIENT_PREFETCH_THREADS") == ("7", "4", "SESSION")
    assert shown("AUTOCOMMIT") == ("false", "true", "SESSION")
    assert shown("STATEMENT_TIMEOUT_IN_SECONDS") == ("60", "172800", "SESSION")
    assert shown("CLIENT_RESULT_CHUNK_SIZE") == ("160", "160", "")
    assert shown("LOCK_TIMEOUT") == ("43200", "43200", "")
    assert "NETWORK_POLICY" not in rows
    assert "NOT_A_PARAMETER_XYZ" not in rows
    assert [(r[1], r[3]) for r in no_scope] == [("Asia/Tokyo", "SESSION")]
    assert [(r[1], r[3]) for r in in_account] == [("America/Los_Angeles", "")]


def test_session_parameters_default_without_any_sent(conn):
    rows = conn.cursor().execute("show parameters like 'TIMEZONE' in session").fetchall()
    assert [(r[0], r[1], r[3]) for r in rows] == [("TIMEZONE", "America/Los_Angeles", "")]


def test_decodes_each_type_the_way_snowflake_sends_it(conn):
    cur = conn.cursor()
    row = cur.execute(
        "select 42 as i, 12.50 as d, -0.005 as n, 1e3 as f, true as t, false as ff, 'héllo' as s, null as z"
    ).fetchone()
    # NUMBER with a scale comes back as Decimal, exactly; REAL as float.
    assert row == (42, Decimal("12.50"), Decimal("-0.005"), 1000.0, True, False, "héllo", None)
    assert type(row[1]) is Decimal and type(row[3]) is float

    described = {d.name: (FIELD_ID_TO_NAME[d.type_code], d.scale) for d in cur.description}
    assert described["I"] == ("FIXED", 0)
    assert described["D"] == ("FIXED", 2)
    assert described["N"] == ("FIXED", 3)
    assert described["F"][0] == "REAL"
    assert described["T"][0] == "BOOLEAN"
    assert described["S"][0] == "TEXT"


def test_names_unaliased_columns_after_the_upper_cased_expression(conn):
    cur = conn.cursor()
    cur.execute("select 'abc', current_version()")
    assert [d.name for d in cur.description] == ["'ABC'", "CURRENT_VERSION()"]


def test_reports_syntax_errors_with_snowflakes_code_and_sqlstate(conn):
    with pytest.raises(ProgrammingError) as err:
        conn.cursor().execute("select 1 +")
    assert err.value.errno == 1003
    assert err.value.sqlstate == "42000"
    assert err.value.sfqid


def test_dict_cursor_uses_column_names(conn):
    from snowflake.connector import DictCursor

    row = conn.cursor(DictCursor).execute("select 1 as a, 'x' as b").fetchone()
    assert row == {"A": 1, "B": "x"}
