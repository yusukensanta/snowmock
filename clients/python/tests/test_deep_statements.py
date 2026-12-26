import socket

import pytest
import snowflake.connector

SHAPES = {
    "or": (lambda n: "select a from deep where " + " or ".join(f"a = {i}" for i in range(n)), 1796),
    "pairs": (
        lambda n: "select a from deep where " + " or ".join(f"(a = {i} and b = 1)" for i in range(n)),
        1796,
    ),
    "sum": (lambda n: "select " + " + ".join(["1"] * n), 13),
    "concat": (lambda n: "select " + " || ".join(["'a'"] * n), 13),
    "cast": (lambda n: "select 1" + "::int" * n, 13),
    "brackets": (lambda n: "select " + "(" * n + "1" + ")" * n, 13),
    "not": (lambda n: "select " + "not " * n + "true", 13),
    "calls": (lambda n: "select " + "abs(" * n + "1" + ")" * n, 13),
    "case": (lambda n: "select " + "case when true then " * n + "1" + " end" * n, 13),
    "subqueries": (lambda n: "select * from (" * n + "select 1" + ")" * n, 13),
    "unions": (lambda n: " union all ".join(["select 1"] * n), 13),
    "names": (lambda n: " union ".join(["select 1, t.as"] * n), 13),
    "using": (lambda n: "select 1 from deep" + " join deep using (a, b)" * n, 13),
    "joins": (lambda n: "select 1 from deep" + " cross join deep" * n, 13),
    "direct joins": (lambda n: "select 1 from deep" + " join deep" * n, 13),
    "joins with ON last": (lambda n: "select 1 from deep" + " join deep" * n + " on a" * n, 13),
    "insert": (lambda n: "insert into deep values (" + " + ".join(["1"] * n) + ", 1)", 13),
    "set": (lambda n: "set v = " + "(" * n + "1" + ")" * n, 13),
    "create": (lambda n: "create table d (a int default " + " + ".join(["1"] * n) + ")", 13),
    "with": (
        lambda n: "with c0 as (select 1 a)"
        + "".join(f", c{i + 1} as (select x.a from c{i} x, c{i} y)" for i in range(n // 1000))
        + f" select a from c{n // 1000}",
        13,
    ),
}


@pytest.fixture(scope="module")
def sessions(connect):
    # Without these the connector repeats requests for minutes when the server is gone.
    timeouts = {"request_timeout": 20, "query_timeout": 20}
    with connect(**timeouts) as one, connect(**timeouts) as other:
        cur = one.cursor()
        cur.execute("create database deep_statements")
        cur.execute("create table deep (a int, b int)")
        cur.execute("insert into deep values (1, 1), (9999, 1), (20000, 1), (null, 1)")
        yield one, other
        cur.execute("drop database deep_statements")


@pytest.fixture(autouse=True)
def running(snowmock_port):
    """Fails at once, without the connector's retries, if an earlier test ended the server."""
    socket.create_connection(("127.0.0.1", snowmock_port), timeout=5).close()


@pytest.mark.parametrize("shape", SHAPES)
def test_a_statement_that_is_too_deep_leaves_the_server_usable(sessions, shape):
    # The server used to exit (#341).
    sql, errno = SHAPES[shape]
    one, other = sessions
    with pytest.raises(snowflake.connector.errors.ProgrammingError) as e:
        one.cursor().execute(sql(50_000))
    assert e.value.errno == errno
    for session in (one, other):
        assert session.cursor().execute("select 1").fetchone() == (1,)


def test_ten_thousand_conditions(sessions):
    cur = sessions[0].cursor()
    cur.execute(SHAPES["or"][0](10_000) + " order by a")
    assert cur.fetchall() == [(1,), (9999,)]
    cur.execute("select a from deep where " + " and ".join(f"a <> {i}" for i in range(10_000)))
    assert cur.fetchall() == [(20000,)]
    # The side that can fail reads only the rows that the others leave open.
    guards = " and ".join(f"a <> {i}" for i in range(10_000))
    cur.execute(f"select iff({guards} and ln(a - 9999) > 0, 1, 0) from deep order by a nulls first")
    assert cur.fetchall() == [(0,), (0,), (0,), (1,)]


@pytest.mark.parametrize("statement", ["select {}", "select count(*) from deep having {}", "set v = {}"])
def test_chains_of_conditions_inside_each_other(sessions, statement):
    condition = "1 = 0"
    for level in range(16):
        op = " or " if level % 2 else " and "
        condition = f"({condition})" + "".join(f"{op}1 <> {i}" for i in range(498))
    sessions[0].cursor().execute(statement.format(condition))
    assert sessions[1].cursor().execute("select 1").fetchone() == (1,)
