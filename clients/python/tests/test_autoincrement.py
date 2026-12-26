"""AUTOINCREMENT and IDENTITY columns in INSERT and COPY INTO."""

import pytest
from snowflake.connector import ProgrammingError


@pytest.fixture(scope="module")
def cur(connect):
    # The server is shared by every test module, so this one uses its own database.
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_autoincrement")
        yield cur
        cur.execute("drop database if exists py_autoincrement")


def ids(cur, table):
    return [row[0] for row in cur.execute(f"select id from {table} order by id").fetchall()]


def test_a_row_that_leaves_the_column_out_gets_the_next_value(cur):
    cur.execute("create table plain (id int autoincrement, name varchar)")
    cur.execute("insert into plain (name) values ('a')")
    cur.execute("insert into plain (name) values ('b'), ('c')")
    cur.executemany("insert into plain (name) values (%s)", [("d",), ("e",)])
    cur.execute("insert into plain (name) select name from plain where name < 'c'")
    assert ids(cur, "plain") == [1, 2, 3, 4, 5, 6, 7]
    assert cur.execute("select name from plain where id = 1").fetchone() == ("a",)


def test_start_and_increment_in_both_spellings(cur):
    cur.execute("create table stepped (id int identity(5, 2), v int)")
    cur.execute("create table down (id number(10,0) autoincrement start 3 increment -4 noorder, v int)")
    cur.execute("insert into stepped (v) values (1), (2), (3)")
    cur.execute("insert into down (v) values (1), (2)")
    assert ids(cur, "stepped") == [5, 7, 9]
    assert ids(cur, "down") == [-1, 3]


def test_a_given_value_is_kept_and_does_not_move_the_column(cur):
    cur.execute("create table given (id int autoincrement, v int)")
    cur.execute("insert into given values (2, 0)")
    cur.execute("insert into given (v) values (1), (2)")
    # Snowflake documents that this can repeat a value; here it does.
    assert ids(cur, "given") == [1, 2, 2]


def test_copy_into_fills_the_column(cur, tmp_path):
    src = tmp_path / "names.csv"
    src.write_text("Ada\nGrace\nEdsger\n")
    cur.execute("create table loaded (id int identity start 100 increment 10, name varchar)")
    cur.execute("create stage names")
    cur.execute(f"PUT file://{src} @names")
    assert cur.execute("copy into loaded (name) from @names").fetchone()[1] == "LOADED"
    rows = cur.execute("select id, name from loaded order by id").fetchall()
    assert [row[0] for row in rows] == [100, 110, 120]
    assert sorted(row[1] for row in rows) == ["Ada", "Edsger", "Grace"]
    cur.execute("insert into loaded (name) values ('Barbara')")
    assert ids(cur, "loaded")[-1] == 130


def test_describe_and_information_schema_show_the_identity(cur):
    cur.execute("create table shown (id int identity(5, 2) order, v int)")
    rows = cur.execute("describe table shown").fetchall()
    names = [d.name for d in cur.description]
    assert rows[0][names.index("default")] == "IDENTITY START 5 INCREMENT 2 ORDER"
    assert rows[1][names.index("default")] is None
    rows = cur.execute(
        "select column_name, is_identity, identity_start, identity_increment, identity_ordered"
        " from information_schema.columns where table_name = 'SHOWN' order by ordinal_position"
    ).fetchall()
    assert rows == [("ID", "YES", 5, 2, "YES"), ("V", "NO", None, None, None)]


def test_what_snowflake_refuses_fails(cur):
    cur.execute("create table existing (v int)")
    # While the table is empty the column can be added.
    cur.execute("alter table existing add column n int autoincrement")
    cur.execute("insert into existing (v) values (1)")
    assert cur.execute("select * from existing").fetchall() == [(1, 1)]
    for sql, errno in [
        ("create table bad (id varchar autoincrement)", 2261),
        ("create table bad (id int autoincrement default 5)", 2092),
        ("create table bad (id int identity(1, 0))", 1422),
        ("alter table existing add column id int autoincrement", 2201),
    ]:
        with pytest.raises(ProgrammingError) as failed:
            cur.execute(sql)
        assert failed.value.errno == errno, sql
