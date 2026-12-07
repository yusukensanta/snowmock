"""Table data: INSERT writes micro-partitions; SELECT reads them through the engine."""

from datetime import date, datetime
from decimal import Decimal

import pytest
from snowflake.connector import DatabaseError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_data")
        cur.execute(
            """create table orders (
                 id int not null,
                 price number(10,2),
                 ratio float,
                 note varchar(20),
                 paid boolean,
                 day date,
                 placed_at timestamp_ntz,
                 status string default 'new')"""
        )
        cur.execute(
            """insert into orders (id, price, ratio, note, paid, day, placed_at) values
                 (1, 12.50, 0.25, 'first', true, '2024-02-29', '2024-02-29 13:45:01.123'),
                 (2, null, null, null, null, null, null),
                 (3, 7, 1.5, 'third', false, '2024-01-01', '2024-01-01 00:00:00')"""
        )
        assert cur.rowcount == 3
        yield cur
        cur.execute("drop database if exists py_data")


def test_reads_rows_back_with_python_types(cur):
    rows = cur.execute("select * from orders order by id").fetchall()
    assert [r[0] for r in rows] == [1, 2, 3]
    assert rows[0] == (
        1,
        Decimal("12.50"),
        0.25,
        "first",
        True,
        date(2024, 2, 29),
        datetime(2024, 2, 29, 13, 45, 1, 123000),
        "new",
    )
    assert rows[1] == (2, None, None, None, None, None, None, "new")
    types = {d.name: FIELD_ID_TO_NAME[d.type_code] for d in cur.description}
    assert types == {
        "ID": "FIXED",
        "PRICE": "FIXED",
        "RATIO": "REAL",
        "NOTE": "TEXT",
        "PAID": "BOOLEAN",
        "DAY": "DATE",
        "PLACED_AT": "TIMESTAMP_NTZ",
        "STATUS": "TEXT",
    }


def test_filters_aggregates_and_copies_with_insert_select(cur):
    assert cur.execute("select count(*), sum(price) from orders where paid is not null").fetchone() == (
        2,
        Decimal("19.50"),
    )
    cur.execute("create table archive (id int, note varchar(20))")
    cur.execute("insert into archive select id, note from orders where id > 1")
    assert cur.rowcount == 2
    assert cur.execute("select id, note from archive order by id").fetchall() == [(2, None), (3, "third")]


@pytest.mark.parametrize(
    ("sql", "errno"),
    [
        ("insert into orders (price) values (1)", 100072),  # NOT NULL column omitted
        ("insert into orders (id, note) values (9, 'this note is far too long')", 100074),
        ("insert into orders (id) values ('abc')", 100038),
        ("select * from nope", 2003),
        ("select nope from orders", 904),
    ],
)
def test_reports_snowflakes_errors_for_bad_data(cur, sql, errno):
    # The connector picks the subclass from the SQLSTATE (22000 is an
    # IntegrityError, 42S02 a ProgrammingError); all are DatabaseErrors.
    with pytest.raises(DatabaseError) as err:
        cur.execute(sql)
    assert err.value.errno == errno
