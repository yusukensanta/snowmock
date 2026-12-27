"""Snowflake Scripting through the connector."""

import pytest
from snowflake.connector import ProgrammingError


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_scripting")
        cur.execute("create table t (a int, b varchar)")
        yield cur
        cur.execute("drop database if exists py_scripting")


def test_execute_immediate_answers_as_the_statement_in_it(cur):
    cur.execute("execute immediate $$insert into t values (1, 'x'), (2, 'y')$$")
    assert cur.rowcount == 2
    cur.execute("execute immediate 'select a, b from t order by a'")
    assert [c.name for c in cur.description] == ["A", "B"]
    assert cur.fetchall() == [(1, "x"), (2, "y")]


def test_the_query_id_is_that_of_the_answer(cur):
    cur.execute("execute immediate 'select max(a) as m from t'")
    assert cur.execute(f"select m from table(result_scan('{cur.sfqid}'))").fetchone() == (2,)


def test_the_text_in_a_variable(cur):
    cur.execute("set q = 'select count(*) from t'")
    assert cur.execute("execute immediate $q").fetchone() == (2,)


def test_an_error_is_that_of_the_text(cur):
    with pytest.raises(ProgrammingError) as error:
        cur.execute("execute immediate 'select nosuch from t'")
    assert error.value.errno == 904


def test_a_file_transfer_is_refused(cur):
    with pytest.raises(ProgrammingError, match="SNOWMOCK-0001|not supported"):
        cur.execute("execute immediate 'put file:///tmp/nosuch @~'")


def test_a_block_has_one_value(cur):
    cur.execute("""
        declare
            n int default 0;
        begin
            insert into t values (3, 'z');
            select sum(a) into :n from t;
            if (n > 5) then
                return 'sum ' || n;
            end if;
        end;
    """)
    assert [c.name for c in cur.description] == ["anonymous block"]
    assert cur.fetchall() == [("sum 6",)]


def test_a_block_in_dollar_quotes(cur):
    assert cur.execute("execute immediate $$ begin let x := 2; return x * 21; end $$").fetchone() == (42,)


def test_an_error_in_a_block_says_where_it_was(cur):
    with pytest.raises(ProgrammingError, match="Uncaught exception of type 'EXPRESSION_ERROR' on line 1 at position 13") as error:
        cur.execute("begin return 1/0; end")
    assert error.value.errno == 100051


def test_a_block_returns_a_table(cur):
    cur.execute("""
        begin
            let r resultset := (select a, b from t where a < 3 order by a);
            return table(r);
        end;
    """)
    assert [c.name for c in cur.description] == ["A", "B"]
    assert cur.fetchall() == [(1, "x"), (2, "y")]


def test_a_loop_over_a_cursor_with_a_handler(cur):
    row = cur.execute("""
        declare
            c cursor for select a from t order by a;
            log varchar default '';
            odd exception (-20001, 'odd');
        begin
            for x in c do
                if (x.a = 2) then raise odd; end if;
                log := log || x.a;
            end for;
            return log;
        exception
            when odd continue then log := log || '!';
        end;
    """).fetchone()
    assert row == ("1!23",)


def test_a_function_whose_body_is_a_block(cur):
    cur.execute("""
        create function spelled(n int) returns varchar as
        $$
        declare
            s varchar := '';
        begin
            for i in 1 to n do
                s := s || i;
            end for;
            return s;
        end;
        $$
    """)
    rows = cur.execute("select a, spelled(a) from t order by a").fetchall()
    assert rows[-1] == (3, "123")


def test_a_procedure(cur):
    cur.execute("""
        create procedure total(least int, label varchar default 'sum')
        returns varchar language sql as
        $$
        declare
            n int;
        begin
            select sum(a) into :n from t where a >= :least;
            return label || ' ' || n;
        end;
        $$
    """)
    cur.execute("call total(2)")
    assert [c.name for c in cur.description] == ["TOTAL"]
    assert cur.fetchone() == ("sum 5",)
    assert cur.execute("call total(%s, %s)", (1, "all")).fetchone() == ("all 6",)
    assert cur.callproc("total", (3, "last")) is not None
    assert cur.fetchone() == ("last 3",)


def test_a_loop_over_an_array(cur):
    cur.execute("""
        declare
            total int default 0;
            names varchar default '';
        begin
            for v in [1, 2, 3] do
                total := total + v;
            end for;
            for v in array_construct('"a"', '"b"') do
                names := names || v;
            end for;
            return total || ' ' || names;
        end;
    """)
    assert cur.fetchone() == ("6 ab",)


def test_a_loop_over_strings_that_are_no_json_fails_as_on_snowflake(cur):
    with pytest.raises(ProgrammingError) as error:
        cur.execute("begin for v in split('a,b', ',') do return v || 'x'; end for; end")
    assert error.value.errno == 100069


def test_a_procedure_of_one_statement(cur):
    cur.execute("""
        with twice as procedure (n int) returns int language sql as $$
            begin
                return n * 2;
            end
        $$
        call twice(%s)
    """, (21,))
    assert cur.fetchone() == (42,)
