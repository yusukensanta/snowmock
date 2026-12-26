"""Bind variables, in the three ways Python code passes them.

- pyformat (the connector's default): the connector itself formats values into
  the SQL text, so the server sees plain literals.
- qmark / numeric: the server binds; values travel with a Snowflake type.
- executemany with qmark on INSERT: the connector first sends a describe-only
  request and, if the server reports arrayBindSupported, one request with an
  array per column (array binding).
"""

from decimal import Decimal

import pytest
from snowflake.connector import ProgrammingError

EVIL = "x'); drop table people; --"


@pytest.fixture(scope="module")
def setup(connect):
    with connect() as conn:
        conn.cursor().execute("create or replace database py_binds")
        conn.cursor().execute(
            "create table people (id int not null, name varchar(60), score number(5,1), active boolean)"
        )
        yield
        conn.cursor().execute("drop database if exists py_binds")


@pytest.fixture
def server_side(connect, setup, request):
    """A cursor whose connection binds on the server with the given paramstyle."""
    with connect(paramstyle=request.param, database="py_binds", schema="public") as conn:
        yield conn.cursor()


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_types_binds_by_the_python_type(server_side):
    row = server_side.execute("select ? i, ? r, ? t, ? s, ? d", (7, 2.5, True, "x", Decimal("1.25"))).fetchone()
    assert row == (7, 2.5, True, "x", Decimal("1.25"))
    # Recorded on Snowflake (#109): only the boolean bind is nullable.
    assert [d.is_nullable for d in server_side.description] == [False, False, True, False, False]


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_inserts_from_qmark_binds_and_stores_text_exactly(server_side):
    server_side.execute("insert into people values (?, ?, ?, ?)", (1, "Ada", Decimal("9.5"), True))
    assert server_side.rowcount == 1
    server_side.execute("insert into people (id, name) values (?, ?)", (2, EVIL))
    assert server_side.execute("select name from people where id = ?", (2,)).fetchone() == (EVIL,)


@pytest.mark.parametrize("server_side", ["numeric"], indirect=True)
def test_numeric_binds_refer_to_positions(server_side):
    assert server_side.execute("select :2, :1, :2", ("a", "b")).fetchone() == ("b", "a", "b")


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_bulk_inserts_with_executemany(server_side):
    server_side.executemany(
        "insert into people (id, name, score) values (?, ?, ?)",
        [(3, "Grace", Decimal("7.25")), (4, "Linus", None), (5, None, 3)],
    )
    assert server_side.rowcount == 3
    rows = server_side.execute("select id, name, score from people where id >= ? order by id", (3,)).fetchall()
    # 7.25 rounds half away from zero into NUMBER(5,1), as in Snowflake.
    assert rows == [(3, "Grace", Decimal("7.3")), (4, "Linus", None), (5, None, Decimal("3.0"))]


# The connector's own default for CLIENT_STAGE_ARRAY_BINDING_THRESHOLD. At or
# above it, it uploads the binds to a stage unless the server reports a higher
# threshold at login (#86).
DRIVER_DEFAULT_STAGE_THRESHOLD = 65280


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_executemany_above_the_stage_threshold_binds_inline(server_side):
    server_side.execute("create table bulk (id int, name varchar)")
    rows = [(i, f"n{i}") for i in range(DRIVER_DEFAULT_STAGE_THRESHOLD // 2 + 1)]
    server_side.executemany("insert into bulk (id, name) values (?, ?)", rows)
    assert server_side.rowcount == len(rows)
    # The stage path creates this before uploading (and falls back to inline
    # binds when the upload fails), so its absence shows binds went inline.
    assert server_side.execute("show stages like 'SYSTEM$BIND'").fetchall() == []
    last = rows[-1]
    assert server_side.execute("select count(*), max(id) from bulk").fetchone() == (len(rows), last[0])
    assert server_side.execute("select name from bulk where id = ?", (last[0],)).fetchone() == (last[1],)


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_reports_a_missing_bind(server_side):
    with pytest.raises(ProgrammingError) as err:
        server_side.execute("select ?, ?", (1,))
    assert err.value.errno == 2049


def test_pyformat_binds_are_formatted_by_the_connector(connect, setup):
    with connect(database="py_binds", schema="public") as conn:
        cur = conn.cursor()
        cur.execute("insert into people (id, name) values (%s, %s)", (10, EVIL))
        assert cur.execute("select name from people where id = %(id)s", {"id": 10}).fetchone() == (EVIL,)


# An unaliased item is named after its text, so these get into a column name too.
@pytest.mark.parametrize(
    "value",
    [
        '\\", name from people --',
        '\\"x',
        'a"b',
        '""',
        "\\",
        "\\\\' or 1=1 --",
        "\\\\'x",
        "it's \\ \"q\"",
        "a''b",
        "a\nb\\n",
    ],
)
def test_pyformat_values_stay_values(connect, setup, value):
    with connect(database="py_binds", schema="public") as conn:
        cur = conn.cursor()
        cur.execute("create or replace table quotes (id int, v varchar)")
        cur.execute("insert into quotes values (1, 'one'), (2, 'two')")
        plain = "select upper(%s) from quotes where id = 1"
        # As the connector writes it into the statement.
        written = value.replace("\\", "\\\\").replace("\n", "\\n").replace("'", "\\'")
        name = f"UPPER('{written}')".upper()
        for sql in (plain, f"select * from ({plain})", f"with c as ({plain}) select * from c"):
            assert cur.execute(sql, (value,)).fetchall() == [(value.upper(),)]
            assert [column.name for column in cur.description] == [name]
        cur.execute(f"{plain} union all {plain}", (value, value))
        assert cur.fetchall() == [(value.upper(),)] * 2
        assert cur.execute("select id from quotes where v = %s", (value,)).fetchall() == []
        # The parser also reads names in single quotes: an alias, the key of an object.
        cur.execute("select id as %s from quotes where id = 1", (value,))
        assert [column.name for column in cur.description] == [value]
        assert cur.fetchall() == [(1,)]
        cur.execute("select id, {%s: v} is null from quotes where id = 1", (value,))
        assert cur.fetchall() == [(1, False)]
        # A clause that the engine would drop is refused, whatever it holds (#354).
        with pytest.raises(ProgrammingError) as err:
            cur.execute("select * from (select id from quotes where id = 1 for xml path(%s)) q", (value,))
        assert err.value.sqlstate == "0A000"
        cur.execute("insert into quotes values (3, %s)", (value,))
        assert cur.execute("select id, v from quotes where v = %s", (value,)).fetchall() == [(3, value)]
        # A backslash in a pattern is plain text.
        assert cur.execute("select id from quotes where v like %s", (value,)).fetchall() == [(3,)]


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_a_backslash_in_a_bound_pattern_is_text(server_side):
    cur = server_side
    for value, pattern, want in [
        ("a\\b", "a\\b", True),
        ("a%b", "a\\%b", False),
        ("a\\xb", "a\\%b", True),
    ]:
        assert cur.execute("select ? like ?", (value, pattern)).fetchall() == [(want,)]


@pytest.mark.parametrize("server_side", ["qmark"], indirect=True)
def test_binds_inside_the_new_aggregates(server_side):
    # The engine gets a copy of these arguments, but the bind is one.
    sql = """select ratio_to_report(column1 * ?) over () r, column1 + ? n
             from values (1), (3) order by 1"""
    assert server_side.execute(sql, (2, 10)).fetchall() == [(Decimal("0.250000"), 11), (Decimal("0.750000"), 13)]
    sql = """select percentile_disc(0.5) within group (order by column1 * ?), listagg(column1, ?)
             within group (order by column1) from values (1), (3)"""
    assert server_side.execute(sql, (2, "-")).fetchall() == [(2, "1-3")]
