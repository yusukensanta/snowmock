"""Sequences: CREATE SEQUENCE, NEXTVAL in queries and defaults, SHOW SEQUENCES."""

import pytest
from snowflake.connector import ProgrammingError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def cur(connect):
    # The server is shared by every test module, so this one uses its own database.
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_sequences")
        yield cur
        cur.execute("drop database if exists py_sequences")


def test_nextval_starts_at_start_and_steps_by_increment(cur):
    assert cur.execute("create sequence plain").fetchone() == ("Sequence PLAIN successfully created.",)
    cur.execute("create sequence by_five start = 1 increment = 5")
    cur.execute("create sequence down start with 10 increment by -3")
    assert cur.execute("select plain.nextval").fetchone() == (1,)
    assert [d.name for d in cur.description] == ["NEXTVAL"]
    assert FIELD_ID_TO_NAME[cur.description[0].type_code] == "FIXED"
    assert cur.execute("select plain.nextval").fetchone() == (2,)
    assert cur.execute("select down.nextval, py_sequences.public.down.nextval").fetchone() == (10, 7)
    # Every occurrence gets its own value, as in Snowflake's documentation.
    assert cur.execute("select by_five.nextval a, by_five.nextval b, by_five.nextval c, by_five.nextval d").fetchone() == (
        1,
        6,
        11,
        16,
    )


def test_every_row_gets_a_value_of_its_own(cur):
    cur.execute("create sequence from_clause")
    rows = cur.execute("select per_row.nextval, x from (values (10), (20), (30)) v(x)").fetchall()
    assert sorted(value for value, _ in rows) == [1, 2, 3]
    later = cur.execute("select per_row.nextval").fetchone()[0]
    assert later > 3


def test_a_sequence_is_a_column_default_and_an_insert_value(cur):
    cur.execute("create sequence order_ids start 100")
    cur.execute("create table orders (id int default order_ids.nextval, item varchar)")
    cur.execute("insert into orders (item) values ('a')")
    cur.execute("insert into orders (item) values ('b'), ('c')")
    cur.executemany("insert into orders (item) values (%s)", [("d",), ("e",)])
    cur.execute("insert into orders (item) select item from orders where item = 'a'")
    cur.execute("insert into orders values (order_ids.nextval, 'g')")
    cur.execute("insert into orders values (1000, 'explicit')")
    rows = cur.execute("select id, item from orders order by id").fetchall()
    ids = [row[0] for row in rows]
    assert len(set(ids)) == 8 and ids[-1] == 1000
    assert ids[:7] == list(range(100, 107))
    assert rows[0] == (100, "a")


def test_default_is_a_value(cur):
    cur.execute("create sequence keyword_ids start 10")
    cur.execute("create table keyword (id int default keyword_ids.nextval, n int identity, note varchar default 'none')")
    cur.execute("insert into keyword values (default, default, default), (1, 2, 'x')")
    cur.execute("insert into keyword (note, id) values (%s, default)", ("bound",))
    cur.execute("update keyword set note = default where id = 1")
    rows = cur.execute("select * from keyword order by id").fetchall()
    assert rows == [(1, 2, "none"), (10, 1, "none"), (11, 2, "bound")]
    # DECODE reads the sequence once for each row.
    cur.execute("create sequence decoded")
    assert cur.execute("select decode(decoded.nextval, 1, 'one', 2, 'two', 'more')").fetchone() == ("one",)


def test_show_and_describe_sequences(cur):
    cur.execute("create sequence shown start 7 increment 3 comment = 'seven'")
    cur.execute("select shown.nextval")
    row = cur.execute("show sequences like 'shown'").fetchone()
    names = [d.name for d in cur.description]
    assert names == [
        "name",
        "database_name",
        "schema_name",
        "next_value",
        "interval",
        "created_on",
        "owner",
        "comment",
        "owner_role_type",
        "ordered",
    ]
    shown = dict(zip(names, row))
    assert (shown["name"], shown["database_name"], shown["schema_name"]) == ("SHOWN", "PY_SEQUENCES", "PUBLIC")
    assert (shown["next_value"], shown["interval"], shown["comment"], shown["ordered"]) == (307, 3, "seven", "N")
    assert cur.execute("describe sequence shown").fetchone() == row


def test_alter_sequence_changes_the_increment(cur):
    cur.execute("create sequence altered")
    assert cur.execute("select altered.nextval").fetchone() == (1,)
    cur.execute("alter sequence altered set increment = 10")
    assert cur.execute("select altered.nextval, altered.nextval").fetchone() == (101, 111)
    cur.execute("alter sequence altered rename to renamed")
    assert cur.execute("select renamed.nextval").fetchone() == (121,)
    cur.execute("drop sequence renamed")
    with pytest.raises(ProgrammingError) as gone:
        cur.execute("select renamed.nextval")
    assert gone.value.errno == 904


def test_getnextval_in_a_from_clause(cur):
    cur.execute("create sequence from_clause")
    rows = cur.execute(
        "select t.x, s.nextval, s.nextval from values (1), (2), (3) t(x), table(getnextval(from_clause)) s"
    ).fetchall()
    assert [first == second for _, first, second in rows] == [True, True, True]
    assert len({value for _, value, _ in rows}) == 3
    assert cur.execute("select * from table(getnextval(from_clause))").fetchone()[0] is None


def test_what_snowmock_does_not_do_fails(cur):
    cur.execute("create sequence refused")
    for sql, errno in [
        ("create sequence zero increment 0", 1422),
        ("create sequence cycling cycle", 1003),
        ("alter sequence refused set start = 5", 1420),
        ("alter sequence refused set order", 2008),
    ]:
        with pytest.raises(ProgrammingError) as failed:
            cur.execute(sql)
        assert failed.value.errno == errno, sql
