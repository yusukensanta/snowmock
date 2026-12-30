"""Transactions with the unmodified connector: BEGIN, COMMIT, ROLLBACK and autocommit."""

import pytest


@pytest.fixture
def table(conn, request):
    db = f"txn_{request.node.name}"
    with conn.cursor() as cur:
        cur.execute(f"create or replace database {db}")
        cur.execute("create table t (id number, name varchar)")
    yield conn
    with conn.cursor() as cur:
        cur.execute(f"drop database {db}")


def ids(conn):
    with conn.cursor() as cur:
        cur.execute("select id from t order by id")
        return [row[0] for row in cur.fetchall()]


def test_begin_and_rollback(table):
    cur = table.cursor()
    cur.execute("insert into t values (1, 'kept')")
    cur.execute("begin")
    cur.execute("insert into t values (2, 'gone')")
    cur.execute("update t set name = 'changed' where id = 1")
    cur.execute("delete from t where id = 1")
    assert ids(table) == [2]
    cur.execute("rollback")
    cur.execute("select id, name from t")
    assert cur.fetchall() == [(1, "kept")]

    cur.execute("start transaction")
    cur.execute("insert into t values (3, 'stays')")
    cur.execute("commit")
    cur.execute("rollback")
    assert ids(table) == [1, 3]


def test_autocommit_off_and_the_connection_methods(table):
    table.autocommit(False)
    cur = table.cursor()
    cur.execute("insert into t values (1, 'a')")
    table.rollback()
    assert ids(table) == []
    cur.execute("insert into t values (2, 'b')")
    table.commit()
    table.rollback()
    assert ids(table) == [2]
    table.autocommit(True)
    cur.execute("insert into t values (3, 'c')")
    table.rollback()
    assert ids(table) == [2, 3]


def test_closing_a_connection_rolls_back(table, connect):
    other = connect(database=table.database)
    cur = other.cursor()
    cur.execute("begin")
    cur.execute("insert into t values (1, 'a')")
    other.close()
    assert ids(table) == []

    with connect(database=table.database) as kept:
        cur = kept.cursor()
        cur.execute("begin")
        cur.execute("insert into t values (2, 'b')")
    # With autocommit on the connector leaves an open transaction alone, and the
    # logout rolls it back, as recorded on a real account (#1358).
    assert ids(table) == []

    with connect(database=table.database, autocommit=False) as kept:
        cur = kept.cursor()
        cur.execute("insert into t values (3, 'c')")
    assert ids(table) == [3]
