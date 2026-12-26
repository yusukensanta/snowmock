from datetime import datetime

import pytest
from snowflake.connector import ProgrammingError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def cur(connect):
    # The server is shared by every test module, so this one uses its own database.
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_catalog")
        yield cur
        cur.execute("drop database if exists py_catalog")


def status(cur, sql):
    return cur.execute(sql).fetchone()[0]


def test_returns_snowflakes_status_messages_and_switches_the_context(cur):
    assert status(cur, "create schema sales") == "Schema SALES successfully created."
    assert status(cur, "create schema if not exists sales") == "SALES already exists, statement succeeded."
    assert cur.execute("select current_database(), current_schema()").fetchone() == ("PY_CATALOG", "SALES")


def test_creates_describes_alters_and_drops_a_table(cur):
    assert (
        status(cur, "create table orders (id int primary key, customer varchar(100) not null, amount number(12,2))")
        == "Table ORDERS successfully created."
    )
    rows = cur.execute("describe table orders").fetchall()
    names = [d.name for d in cur.description]
    described = [{k: row[names.index(k)] for k in ("name", "type", "null?", "primary key")} for row in rows]
    assert described == [
        {"name": "ID", "type": "NUMBER(38,0)", "null?": "N", "primary key": "Y"},
        {"name": "CUSTOMER", "type": "VARCHAR(100)", "null?": "N", "primary key": "N"},
        {"name": "AMOUNT", "type": "NUMBER(12,2)", "null?": "Y", "primary key": "N"},
    ]
    assert status(cur, "alter table orders add column note string") == "Statement executed successfully."
    assert status(cur, "drop table orders") == "ORDERS successfully dropped."
    assert status(cur, "drop table if exists orders") == "Drop statement executed successfully (ORDERS already dropped)."


def test_lists_databases_with_show_and_a_timestamp_created_on(cur):
    cur.execute("show databases like 'PY_CATALOG'")
    rows = cur.fetchall()
    names = [d.name for d in cur.description]
    assert [r[names.index("name")] for r in rows] == ["PY_CATALOG"]
    created_on = cur.description[names.index("created_on")]
    assert FIELD_ID_TO_NAME[created_on.type_code] == "TIMESTAMP_LTZ"
    assert isinstance(rows[0][names.index("created_on")], datetime)


def test_reports_missing_objects_with_snowflakes_error_code(cur):
    with pytest.raises(ProgrammingError) as err:
        cur.execute("describe table nope")
    assert (err.value.errno, err.value.sqlstate) == (2003, "42S02")
    with pytest.raises(ProgrammingError) as err:
        cur.execute("create database py_catalog")
    assert err.value.errno == 2002


def test_commit_and_rollback_succeed_outside_a_transaction(cur):
    # The connector's context manager sends COMMIT on exit; Snowflake accepts it
    # when no transaction is open.
    assert status(cur, "commit") == "Statement executed successfully."
    assert status(cur, "rollback") == "Statement executed successfully."


def test_get_ddl_makes_the_table_again(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute("create or replace database py_ddl")
        cur.execute("create table t (id int autoincrement, n varchar(5) default 'x')")
        text = cur.execute("select get_ddl('table', 't')").fetchone()[0]
        cur.execute("drop table t")
        cur.execute(text)
        assert cur.execute("select get_ddl('table', 't')").fetchone()[0] == text


def test_explain_runs_nothing(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute("create or replace database py_explain")
        cur.execute("create table t (a int)")
        cur.execute("explain insert into t values (1)")
        assert [c.name for c in cur.description][:2] == ["step", "id"]
        assert cur.execute("select count(*) from t").fetchone() == (0,)
