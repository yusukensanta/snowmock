"""MERGE: the rows a source matches are updated or deleted, the others inserted.

The result columns are those of Snowflake's documentation: one count for each
kind of action the statement names. Counts and errors are as recorded from
Snowflake (docs/internals/merge.md). The statement type id makes `rowcount` the
sum of the counts.
"""

from datetime import date
from decimal import Decimal

import pytest
import snowflake.connector
from snowflake.connector import DatabaseError, ProgrammingError


@pytest.fixture(scope="module")
def conn(connect):
    with connect() as conn:
        conn.cursor().execute("create or replace database py_merge")
        yield conn
        conn.cursor().execute("drop database if exists py_merge")


@pytest.fixture
def cur(conn):
    """A cursor over `orders` (three rows) and `staged` (one changed, one unchanged, one new row)."""
    cur = conn.cursor()
    cur.execute(
        """create or replace table orders (
             id int not null,
             price number(10,2),
             note varchar(8),
             day date,
             status string default 'new')"""
    )
    cur.execute(
        """insert into orders (id, price, note, day) values
             (1, 12.50, 'first', '2024-02-29'),
             (2, null, null, null),
             (3, 7, 'third', '2024-01-01')"""
    )
    cur.execute("create or replace table staged (id int, price varchar, note varchar, day varchar, gone boolean)")
    cur.execute(
        """insert into staged values
             (1, '99.5', 'changed', '2025-06-07', false),
             (3, '7', 'third', '2024-01-01', true),
             (4, '1', 'fourth', '2025-01-01', false)"""
    )
    return cur


def orders(cur):
    return cur.execute("select id, price, note, day, status from orders order by id").fetchall()


def test_merge_updates_deletes_and_inserts(cur):
    cur.execute(
        """merge into orders o using staged s on o.id = s.id
           when matched and s.gone then delete
           when matched then update set price = s.price, note = upper(s.note), day = s.day
           when not matched then insert (id, price, note, day) values (s.id, s.price, s.note, s.day)"""
    )
    assert [d.name for d in cur.description] == [
        "number of rows inserted",
        "number of rows updated",
        "number of rows deleted",
    ]
    assert cur.fetchall() == [(1, 1, 1)]
    assert cur.rowcount == 3
    assert orders(cur) == [
        (1, Decimal("99.50"), "CHANGED", date(2025, 6, 7), "new"),
        (2, None, None, None, "new"),
        (4, Decimal("1.00"), "fourth", date(2025, 1, 1), "new"),
    ]


def test_merge_reports_only_the_kinds_of_action_it_names(cur):
    cur.execute("merge into orders o using staged s on o.id = s.id when matched then update set note = 'seen'")
    assert [d.name for d in cur.description] == ["number of rows updated"]
    assert cur.fetchall() == [(2,)]
    cur.execute("merge into orders o using staged s on o.id = s.id when not matched then insert (id) values (s.id)")
    assert [d.name for d in cur.description] == ["number of rows inserted"]
    assert cur.rowcount == 1
    cur.execute("merge into orders o using staged s on o.id = s.id when matched and s.gone then delete")
    assert [d.name for d in cur.description] == ["number of rows deleted"]
    assert cur.rowcount == 1
    assert [row[:3] for row in orders(cur)] == [(1, Decimal("12.50"), "seen"), (2, None, None), (4, None, None)]


def test_the_merge_of_a_dbt_incremental_model(conn, cur):
    """What dbt-snowflake sends for `materialized='incremental'` with a `unique_key`."""
    cur.execute("create or replace table orders__dbt_tmp (id int, price number(10,2), note varchar(8), day date, status string)")
    cur.execute(
        """insert into orders__dbt_tmp values
             (3, 8, 'third', '2024-01-02', 'paid'),
             (5, 5, 'fifth', '2024-01-02', 'new')"""
    )
    cur.execute(
        """merge into py_merge.public.orders as DBT_INTERNAL_DEST
        using py_merge.public.orders__dbt_tmp as DBT_INTERNAL_SOURCE
        on ((DBT_INTERNAL_SOURCE.id = DBT_INTERNAL_DEST.id))

    when matched then update set
        "ID" = DBT_INTERNAL_SOURCE."ID","PRICE" = DBT_INTERNAL_SOURCE."PRICE","NOTE" = DBT_INTERNAL_SOURCE."NOTE","DAY" = DBT_INTERNAL_SOURCE."DAY","STATUS" = DBT_INTERNAL_SOURCE."STATUS"

    when not matched then insert
        ("ID", "PRICE", "NOTE", "DAY", "STATUS")
    values
        ("ID", "PRICE", "NOTE", "DAY", "STATUS")

"""
    )
    assert cur.fetchall() == [(1, 1)]
    assert cur.rowcount == 2
    assert orders(cur)[2:] == [
        (3, Decimal("8.00"), "third", date(2024, 1, 2), "paid"),
        (5, Decimal("5.00"), "fifth", date(2024, 1, 2), "new"),
    ]
    conn.commit()


def test_a_target_row_that_two_source_rows_update_is_an_error(cur):
    cur.execute("insert into staged values (1, '5', 'again', null, false)")
    merge = "merge into orders o using staged s on o.id = s.id when matched then update set note = s.note"
    with pytest.raises(ProgrammingError) as error:
        cur.execute(merge)
    assert (error.value.errno, error.value.sqlstate) == (100090, "42P18")
    assert "Duplicate row detected during DML action" in error.value.msg
    assert orders(cur)[0][2] == "first"
    # Source rows without a target row are all inserted, and a source with one row for each target row works.
    cur.execute("merge into orders o using staged s on o.id = s.id + 10 when not matched then insert (id) values (s.id)")
    assert cur.rowcount == 4
    cur.execute(
        """merge into orders o using (select id, max(note) note from staged group by id) s on o.id = s.id
           when matched then update set note = s.note"""
    )
    # With the parameter off one of the source rows is used.
    cur.execute("alter session set error_on_nondeterministic_merge = false")
    try:
        cur.execute(merge)
        # Three rows with id 1, two with id 3 and one with id 4, each counted once.
        assert cur.rowcount == 6
    finally:
        cur.execute("alter session unset error_on_nondeterministic_merge")


def test_server_side_binds_keep_their_order(connect, cur, monkeypatch):
    monkeypatch.setattr(snowflake.connector, "paramstyle", "qmark")
    with connect(database="py_merge", schema="public") as conn:
        qmark = conn.cursor()
        upsert = """merge into orders o using (select ? as id, ? as note) s on o.id = s.id
                    when matched and o.note <> ? then update set note = s.note, price = ?
                    when not matched then insert (id, note, price) values (s.id, s.note, ?)"""
        qmark.execute(upsert, (1, "bound", "nope", 3.25, 0))
        assert qmark.fetchall() == [(0, 1)]
        qmark.execute(upsert, (9, "ninth", "nope", 0, 9.75))
        assert qmark.fetchall() == [(1, 0)]
        assert qmark.execute("select id, note, price from orders where id in (1, 9) order by id").fetchall() == [
            (1, "bound", Decimal("3.25")),
            (9, "ninth", Decimal("9.75")),
        ]


@pytest.mark.parametrize(
    ("clauses", "errno"),
    [
        # Names: the errors SELECT, INSERT and UPDATE give.
        ("when matched then update set nope = 1", 904),
        ("when matched then update set note = s.nope", 904),
        ("when not matched then insert (id, nope) values (s.id, 1)", 904),
        ("when not matched then insert (id, note) values (s.id)", 2020),
        # A WHEN NOT MATCHED clause reads the source only.
        ("when not matched then insert (id) values (o.id)", 904),
        ("when not matched and o.id is null then insert (id) values (s.id)", 904),
        # Values: converted and checked as INSERT and UPDATE do.
        ("when matched then update set note = 'much too long'", 100078),
        ("when matched then update set price = 'abc'", 100038),
        ("when matched then update set id = null", 100072),
        ("when not matched then insert (note) values (s.note)", 100072),
    ],
)
def test_errors_change_nothing(cur, clauses, errno):
    before = orders(cur)
    with pytest.raises(DatabaseError) as error:
        cur.execute(f"merge into orders o using staged s on o.id = s.id {clauses}")
    assert error.value.errno == errno
    assert orders(cur) == before


def test_all_by_name_pairs_the_columns(cur):
    cur.execute(
        """merge into orders o using (
             select 'by name' note, 1 price, id, day::date day, 'x' status from staged
           ) s on o.id = s.id
           when matched and o.id = 1 then update all by name
           when not matched then insert all by name"""
    )
    assert cur.fetchall() == [(1, 1)]
    assert [(row[0], row[2], row[4]) for row in orders(cur)] == [
        (1, "by name", "x"),
        (2, None, "new"),
        (3, "third", "new"),
        (4, "by name", "x"),
    ]


@pytest.mark.parametrize(
    ("clauses", "errno"),
    [
        ("when matched then update all by name", 2033),
        ("when matched then delete when matched then delete", 2045),
        ("when matched then insert (id) values (s.id)", 2047),
        ("when not matched then delete", 2048),
        ("", 1003),
    ],
)
def test_clauses_that_do_not_fit_are_refused(cur, clauses, errno):
    before = orders(cur)
    with pytest.raises(ProgrammingError) as error:
        cur.execute(f"merge into orders o using staged s on o.id = s.id {clauses}")
    assert error.value.errno == errno, error.value
    assert orders(cur) == before


def test_a_missing_table_is_an_error(cur):
    for sql in (
        "merge into no_such_table o using staged s on o.id = s.id when matched then delete",
        "merge into orders o using no_such_table s on o.id = s.id when matched then delete",
    ):
        with pytest.raises(ProgrammingError) as error:
            cur.execute(sql)
        assert error.value.errno == 2003


def test_update_from_and_delete_using_join_another_table(cur):
    cur.execute("update orders o set price = s.price, note = s.note from staged s where o.id = s.id and not s.gone")
    assert [d.name for d in cur.description] == ["number of rows updated", "number of multi-joined rows updated"]
    assert cur.fetchall() == [(1, 0)]
    assert cur.rowcount == 1
    assert orders(cur)[0] == (1, Decimal("99.50"), "changed", date(2024, 2, 29), "new")
    # Two source rows for one target row: one of them is used, and the row counts as multi-joined.
    cur.execute("insert into staged values (1, '5', 'again', null, false)")
    cur.execute("update orders set status = 'seen' from staged s where orders.id = s.id")
    assert cur.fetchall() == [(2, 1)]
    cur.execute("alter session set error_on_nondeterministic_update = true")
    try:
        with pytest.raises(ProgrammingError) as error:
            cur.execute("update orders set note = s.note from staged s where orders.id = s.id")
        assert error.value.errno == 100090
    finally:
        cur.execute("alter session unset error_on_nondeterministic_update")
    cur.execute("delete from orders using (select id from staged where not gone) s where orders.id = s.id")
    assert [d.name for d in cur.description] == ["number of rows deleted"]
    assert cur.fetchall() == [(1,)]
    assert cur.rowcount == 1
    assert [row[0] for row in orders(cur)] == [2, 3]
