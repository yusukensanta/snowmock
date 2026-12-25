"""DELETE, UPDATE and TRUNCATE TABLE: each writes a new table version; no partition is edited.

The result shapes (column names, the status text) and the errors are snowmock's
best knowledge of Snowflake; they are not recorded from a real account yet. The
statement type ids, which make `rowcount` the number of changed rows, are.
"""

from datetime import date
from decimal import Decimal

import pytest
import snowflake.connector
from snowflake.connector import DatabaseError


@pytest.fixture(scope="module")
def conn(connect):
    with connect() as conn:
        conn.cursor().execute("create or replace database py_dml")
        yield conn
        conn.cursor().execute("drop database if exists py_dml")


@pytest.fixture
def cur(conn):
    """A cursor over a fresh `orders` table of four rows, written by two `INSERT` statements."""
    cur = conn.cursor()
    cur.execute(
        """create or replace table orders (
             id int not null,
             price number(10,2),
             note varchar(8),
             paid boolean,
             day date,
             status string default 'new')"""
    )
    cur.execute(
        """insert into orders (id, price, note, paid, day) values
             (1, 12.50, 'first', true, '2024-02-29'),
             (2, null, null, null, null)"""
    )
    cur.execute(
        """insert into orders (id, price, note, paid, day) values
             (3, 7, 'third', false, '2024-01-01'),
             (4, 0, 'fourth', true, '2024-03-01')"""
    )
    return cur


def ids(cur):
    return [r[0] for r in cur.execute("select id from orders order by id").fetchall()]


def test_delete_reports_the_deleted_rows(cur):
    cur.execute("delete from orders where price > 5")
    assert cur.rowcount == 2
    assert [d.name for d in cur.description] == ["number of rows deleted"]
    assert cur.fetchall() == [(2,)]
    # The row whose price is NULL stays: its condition is NULL, not true.
    assert ids(cur) == [2, 4]
    cur.execute("delete from orders where id > 100")
    assert cur.rowcount == 0
    assert ids(cur) == [2, 4]


def test_delete_without_where_takes_every_row_and_the_table_lives_on(cur):
    cur.execute("delete from orders")
    assert cur.rowcount == 4
    assert ids(cur) == []
    cur.execute("insert into orders (id) values (9)")
    assert cur.execute("select * from orders").fetchall() == [(9, None, None, None, None, "new")]


def test_delete_takes_subqueries_aliases_and_qualified_names(cur):
    cur.execute("delete from py_dml.public.orders o where o.id = (select max(id) from py_dml.public.orders)")
    assert cur.rowcount == 1
    cur.execute("delete from orders where id in (select id from orders where paid)")
    assert cur.rowcount == 1
    assert ids(cur) == [2, 3]


def test_update_reports_the_updated_rows(cur):
    cur.execute("update orders set price = price * 2, note = upper(note) where paid")
    assert cur.rowcount == 2
    assert [d.name for d in cur.description] == ["number of rows updated", "number of multi-joined rows updated"]
    assert cur.fetchall() == [(2, 0)]
    assert cur.execute("select id, price, note, paid, day, status from orders order by id").fetchall() == [
        (1, Decimal("25.00"), "FIRST", True, date(2024, 2, 29), "new"),
        (2, None, None, None, None, "new"),
        (3, Decimal("7.00"), "third", False, date(2024, 1, 1), "new"),
        (4, Decimal("0.00"), "FOURTH", True, date(2024, 3, 1), "new"),
    ]


def test_update_without_where_and_with_values_of_other_types(cur):
    # Each value is converted to its column's type, as INSERT converts it.
    cur.execute("update orders set price = '1.5', day = '2025-06-07', paid = null, status = 5")
    assert cur.rowcount == 4
    assert cur.execute("select distinct price, day, paid, status from orders").fetchall() == [
        (Decimal("1.50"), date(2025, 6, 7), None, "5")
    ]
    # Every expression reads the row as it was before the statement.
    cur.execute("update orders set id = id + 10, note = 'was ' || id where id <= 2")
    assert cur.rowcount == 2
    assert cur.execute("select id, note from orders order by id").fetchall() == [
        (3, "third"),
        (4, "fourth"),
        (11, "was 1"),
        (12, "was 2"),
    ]
    cur.execute("update orders set note = 'x' where id > 100")
    assert cur.rowcount == 0


def test_update_computes_values_for_the_matching_rows_only(cur):
    # Row 4 has price 0 and row 2 has NULL; neither is divided by.
    cur.execute("update orders set price = 100 / price where price <> 0")
    assert cur.rowcount == 2
    assert cur.execute("select id, price from orders order by id").fetchall() == [
        (1, Decimal("8.00")),
        (2, None),
        (3, Decimal("14.29")),
        (4, Decimal("0.00")),
    ]


def test_server_side_binds_keep_their_order(connect, cur, monkeypatch):
    monkeypatch.setattr(snowflake.connector, "paramstyle", "qmark")
    with connect(database="py_dml", schema="public") as conn:
        qmark = conn.cursor()
        qmark.execute("update orders set note = ?, price = ? where id = ?", ("bound", 3.25, 2))
        assert qmark.rowcount == 1
        qmark.execute("delete from orders where id = ? or note = ?", (1, "third"))
        assert qmark.rowcount == 2
        assert qmark.execute("select id, note, price from orders order by id").fetchall() == [
            (2, "bound", Decimal("3.25")),
            (4, "fourth", Decimal("0.00")),
        ]


def test_truncate_empties_the_table(cur):
    cur.execute("truncate table orders")
    assert cur.fetchall() == [("Statement executed successfully.",)]
    assert ids(cur) == []
    cur.execute("insert into orders (id) values (1)")
    cur.execute("truncate orders")
    cur.execute("truncate table if exists orders")
    cur.execute("truncate table if exists no_such_table")
    assert ids(cur) == []
    assert cur.execute("show tables like 'orders'").fetchall()[0][1] == "ORDERS"


def test_changes_survive_columns_added_and_dropped(cur):
    cur.execute("alter table orders add column extra int default 5")
    cur.execute("alter table orders drop column note")
    cur.execute("update orders set price = 1 where id = 1")
    cur.execute("delete from orders where id = 4")
    assert cur.execute("select id, price, extra from orders order by id").fetchall() == [
        (1, Decimal("1.00"), 5),
        (2, None, 5),
        (3, Decimal("7.00"), 5),
    ]


@pytest.mark.parametrize(
    ("sql", "errno"),
    [
        # Names: the errors SELECT and INSERT give.
        ("delete from no_such_table", 2003),
        ("update no_such_table set a = 1", 2003),
        ("truncate table no_such_table", 2003),
        ("delete from orders where nope = 1", 904),
        ("update orders set nope = 1", 904),
        ("update orders set price = nope", 904),
        # Values: the errors INSERT gives.
        ("update orders set id = null where id = 1", 100072),
        ("update orders set note = 'much too long'", 100074),
        ("update orders set price = 'abc'", 100038),
        ("update orders set day = 'not a date'", 100040),
    ],
)
def test_errors_and_nothing_changes(cur, sql, errno):
    with pytest.raises(DatabaseError) as err:
        cur.execute(sql)
    assert err.value.errno == errno, err.value
    assert cur.execute("select id, price, note from orders order by id").fetchall() == [
        (1, Decimal("12.50"), "first"),
        (2, None, None),
        (3, Decimal("7.00"), "third"),
        (4, Decimal("0.00"), "fourth"),
    ]


@pytest.mark.parametrize(
    "sql",
    [
        "delete from orders using orders o where orders.id = o.id",
        "update orders set price = o.price from orders o where orders.id = o.id",
        "merge into orders using orders o on orders.id = o.id when matched then delete",
        "update orders set (price, note) = (1, 'x')",
    ],
)
def test_forms_out_of_scope_say_so(cur, sql):
    with pytest.raises(DatabaseError) as err:
        cur.execute(sql)
    assert "not supported" in str(err.value).lower() or "SNOWMOCK-0001" in str(err.value), err.value
    assert ids(cur) == [1, 2, 3, 4]
