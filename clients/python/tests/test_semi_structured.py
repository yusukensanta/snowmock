"""VARIANT, OBJECT and ARRAY columns: the connector gets them as JSON text.

The texts (line breaks, two spaces of indentation, sorted keys, the form of a
double) were recorded from Snowflake on 2026-12-25
(docs/internals/semi-structured.md).
"""

import datetime
import json
from decimal import Decimal

import pytest
import snowflake.connector
from snowflake.connector import DatabaseError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def conn(connect):
    with connect() as conn:
        conn.cursor().execute("create or replace database py_semi")
        yield conn
        conn.cursor().execute("drop database if exists py_semi")


@pytest.fixture
def cur(conn):
    cur = conn.cursor()
    cur.execute("create or replace table events (id int, v variant, o object, a array)")
    return cur


def types(cur):
    return [FIELD_ID_TO_NAME[c.type_code] for c in cur.description]


def test_semi_structured_columns_round_trip(cur):
    doc = {"name": "Ada", "tags": ["x", "y"], "n": 1.5, "nested": {"deep": True}, "nil": None}
    cur.execute(
        "insert into events select 1, parse_json(%s), parse_json(%s), parse_json(%s)",
        (json.dumps(doc), '{"k": 1}', '[1, "a", null]'),
    )
    cur.execute("insert into events (id, v) select 2, 'plain text'::variant")
    cur.execute("insert into events (id, v) values (3, 7)")
    cur.execute("insert into events (id) values (4)")
    assert cur.rowcount == 1

    cur.execute("select id, v, o, a from events order by id")
    assert types(cur) == ["FIXED", "VARIANT", "OBJECT", "ARRAY"]
    rows = cur.fetchall()
    assert [r[0] for r in rows] == [1, 2, 3, 4]
    # The connector hands the text over as it is; it parses as the document.
    assert json.loads(rows[0][1]) == doc
    assert rows[0][1].startswith('{\n  "n": 1.5,\n  "name": "Ada",\n  "nested": {\n    "deep": true\n  },')
    assert rows[0][2] == '{\n  "k": 1\n}'
    assert rows[0][3] == '[\n  1,\n  "a",\n  null\n]'
    # A string cast to VARIANT is a string, not parsed JSON.
    assert rows[1][1:] == ('"plain text"', None, None)
    assert rows[2][1:] == ("7", None, None)
    assert rows[3][1:] == (None, None, None)

    cur.execute("describe table events")
    assert [(r[0], r[1]) for r in cur.fetchall()] == [
        ("ID", "NUMBER(38,0)"),
        ("V", "VARIANT"),
        ("O", "OBJECT"),
        ("A", "ARRAY"),
    ]


def test_parse_json_to_json_and_casts(conn):
    cur = conn.cursor()
    cur.execute(
        """select parse_json('{"b": 1, "a": [true, null]}'), to_json(parse_json('{"b": 1, "a": [true, null]}')),
                  to_variant(1.50), 'x'::variant, parse_json('1.912e2'), parse_json('null'), parse_json(''),
                  parse_json('[1]')::array, parse_json('{}')::object"""
    )
    assert types(cur) == ["VARIANT", "TEXT", "VARIANT", "VARIANT", "VARIANT", "VARIANT", "VARIANT", "ARRAY", "OBJECT"]
    assert cur.fetchone() == (
        '{\n  "a": [\n    true,\n    null\n  ],\n  "b": 1\n}',
        '{"a":[true,null],"b":1}',
        "1.5",
        '"x"',
        "1.912000000000000e+02",
        "null",
        None,
        "[\n  1\n]",
        "{}",
    )

    cur.execute(
        """select parse_json('"Ada"')::varchar, parse_json('12.5')::number(5,1), parse_json('"7"')::int,
                  parse_json('2.5e0')::float, parse_json('true')::boolean, parse_json('"2024-02-29"')::date,
                  parse_json('null')::varchar, parse_json('{"a":1}')::varchar"""
    )
    row = cur.fetchone()
    assert row[:5] == ("Ada", Decimal("12.5"), 7, 2.5, True)
    assert str(row[5]) == "2024-02-29"
    assert row[6:] == (None, '{"a":1}')


def test_qmark_binds_reach_parse_json(connect):
    snowflake.connector.paramstyle = "qmark"
    try:
        with connect(database="py_semi", schema="public") as conn:
            cur = conn.cursor()
            cur.execute("create or replace table q (v variant)")
            cur.execute("insert into q select parse_json(?)", ('{"a": [1, 2]}',))
            cur.execute("select v, to_json(v) from q")
            assert cur.fetchone() == ('{\n  "a": [\n    1,\n    2\n  ]\n}', '{"a":[1,2]}')
    finally:
        snowflake.connector.paramstyle = "pyformat"


@pytest.mark.parametrize(
    "sql, errno",
    [
        ("select parse_json('{a 1}')", 100069),
        ("""select parse_json('{"a": 1, "a": 2}')""", 100069),
        ("""select parse_json('"abc"')::int""", 100071),
        ("select parse_json('[1]')::int", 100071),
        ("select parse_json('[1]')::object", 100071),
        ("insert into events (v) values (parse_json('1'))", 2014),
        ("insert into events (v) values ('x')", 2023),
        ("insert into events (a) values ('x')", 2023),
        ("insert into events (o) select parse_json('[1]')", 100071),
        ("select id from events e left join lateral flatten(input => e.v) f on true", 2),
        ("select (select count(*) from table(flatten(e.v))) from events e", 2031),
    ],
)
def test_errors(cur, sql, errno):
    with pytest.raises(DatabaseError) as e:
        cur.execute(sql)
    assert e.value.errno == errno


@pytest.mark.parametrize(
    "sql",
    [
        "select array_agg(v) within group (order by v) over () from events",
        "select id from events where v",
    ],
)
def test_what_is_not_emulated_fails(cur, sql):
    with pytest.raises(DatabaseError) as e:
        cur.execute(sql)
    assert "is not supported by snowmock yet" in str(e.value)


def test_dates_and_binary_in_a_variant(cur):
    cur.execute(
        """select to_variant('2024-02-29'::date), array_construct('01:02:03'::time, '00FF'::binary),
                  typeof(to_variant('2024-02-29 01:02:03.5'::timestamp_ntz)), as_date(to_variant('2024-02-29'::date))"""
    )
    assert types(cur) == ["VARIANT", "ARRAY", "TEXT", "DATE"]
    assert cur.fetchall() == [
        ('"2024-02-29"', '[\n  "01:02:03",\n  "00FF"\n]', "TIMESTAMP_NTZ", datetime.date(2024, 2, 29))
    ]


def test_paths_and_comparisons(cur):
    cur.execute(
        """insert into events (id, v) select column1, parse_json(column2) from values
             (1, '{"user": {"name": "Ada", "tags": ["x", "y"]}, "n": 1.5}'),
             (2, '{"user": {"name": "Bob"}, "n": 2}'),
             (3, '[10, 20]')"""
    )
    cur.execute("select v:user.name, v['user']['tags'][1], get(v, 'n'), get_path(v, 'user.tags[0]'), v[0], v:USER from events order by id")
    assert [c.name for c in cur.description][:2] == ["V:USER.NAME", "V['USER']['TAGS'][1]"]
    assert types(cur) == ["VARIANT"] * 6
    assert cur.fetchall() == [
        ('"Ada"', '"y"', "1.5", '"x"', None, None),
        ('"Bob"', None, "2", None, None, None),
        (None, None, None, None, "10", None),
    ]
    cur.execute("select id, v:user.name::varchar from events where v:n > 1 and v:user.name <> 'Bob'")
    assert cur.fetchall() == [(1, "Ada")]
    cur.execute("select id from events where v:user.name = %s", ("Bob",))
    assert cur.fetchall() == [(2,)]
    cur.execute("select v:user.name::string as name, v:n::float as n from events where v:n is not null order by n desc")
    assert cur.fetchall() == [("Bob", 2.0), ("Ada", 1.5)]


def test_constructors_and_array_agg(cur):
    cur.execute(
        """insert into events (id, o, a)
           select column1, object_construct('k', column1, 'tag', column2, 'gone', null), array_construct(column1, column2, null)
           from values (1, 'x'), (2, 'y'), (3, null)"""
    )
    cur.execute("select o, a, array_size(a), typeof(o:k), is_array(a::variant), object_keys(o) from events order by id")
    assert types(cur) == ["OBJECT", "ARRAY", "FIXED", "TEXT", "BOOLEAN", "ARRAY"]
    rows = cur.fetchall()
    assert rows[0] == ('{\n  "k": 1,\n  "tag": "x"\n}', '[\n  1,\n  "x",\n  undefined\n]', 3, "INTEGER", True, '[\n  "k",\n  "tag"\n]')
    assert rows[2][0] == '{\n  "k": 3\n}'
    cur.execute(
        """select array_agg(o:tag) within group (order by id desc), array_agg(id) within group (order by id),
                  array_agg(o:missing), try_parse_json('{oops'), try_parse_json('[1]')
           from events"""
    )
    assert types(cur) == ["ARRAY", "ARRAY", "ARRAY", "VARIANT", "VARIANT"]
    assert cur.fetchone() == ('[\n  "y",\n  "x"\n]', "[\n  1,\n  2,\n  3\n]", "[]", None, "[\n  1\n]")


def test_flatten(cur):
    cur.execute(
        """insert into events (id, v) select column1, parse_json(column2) from values
             (1, '{"tags": ["x", "y"], "dims": {"w": 2, "h": 3}}'), (2, '{"tags": []}'), (3, null)"""
    )
    cur.execute("select * from table(flatten(input => parse_json('[10, {\"k\": 1}]'))) order by index")
    assert [c.name for c in cur.description] == ["SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"]
    assert types(cur) == ["FIXED", "TEXT", "TEXT", "FIXED", "VARIANT", "VARIANT"]
    rows = cur.fetchall()
    assert [r[:4] for r in rows] == [(1, None, "[0]", 0), (1, None, "[1]", 1)]
    assert rows[1][4] == '{\n  "k": 1\n}'

    cur.execute("select e.id, t.index, t.value::string from events e, lateral flatten(input => e.v:tags) t order by e.id, t.index")
    assert cur.fetchall() == [(1, 0, "x"), (1, 1, "y")]
    cur.execute("select id, f.value::string from events, table(flatten(input => v:tags, outer => true)) f order by id, f.index")
    assert cur.fetchall() == [(1, "x"), (1, "y"), (2, None), (3, None)]
    cur.execute("select d.key, d.value::int from events e, lateral flatten(input => e.v:dims) d where e.id = %s order by d.key", (1,))
    assert cur.fetchall() == [("h", 3), ("w", 2)]


def test_order_group_and_implicit_casts(cur):
    cur.execute(
        """insert into events (id, v) select column1, parse_json(column2) from values
             (1, '{"k": "b", "n": 2}'), (2, '{"k": "a", "n": 1.0}'), (3, '{"k": "b", "n": 1}'), (4, '{"n": "1"}')"""
    )
    cur.execute("select id from events order by v:n desc, id")
    assert [r[0] for r in cur.fetchall()] == [4, 1, 2, 3]
    cur.execute("select v:n, count(*) from events group by v:n order by 1")
    assert cur.fetchall() == [("1", 2), ("2", 1), ('"1"', 1)]
    cur.execute("select a.id, b.id from events a join events b on a.v:k = b.v:k and a.id < b.id")
    assert cur.fetchall() == [(1, 3)]
    cur.execute("select upper(v:k), v:n + 1, coalesce(v:k, 'none'), v:k in ('a', 'c') from events order by id")
    assert cur.fetchall() == [("B", 3.0, "b", False), ("A", 2.0, "a", True), ("B", 2.0, "b", False), (None, 2.0, "none", None)]
    cur.execute("select array_contains(2, [1, 2]), object_insert({'a': 1}, 'b', 2):b, split('x-y', '-')[1]::varchar")
    assert cur.fetchone() == (True, "2", "y")

