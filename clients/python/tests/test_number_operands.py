import datetime as dt
from decimal import Decimal


def test_numbers_beside_dates_averages_floats_and_booleans(conn):
    # Recorded on Snowflake 2026-12-23 (#293).
    cur = conn.cursor()

    def rows(sql):
        cur.execute(sql)
        return cur.fetchall()

    d = "(select to_date('2024-05-17') as d, 2 as i)"
    assert rows(f"select d - extract(day from d) + 1, d - day(d) + 1, i + d from {d}") == [
        (dt.date(2024, 5, 1), dt.date(2024, 5, 1), dt.date(2024, 5, 19))
    ]
    assert rows(f"select 1 from {d} where to_date('2024-06-01') - extract(day from d) > d") == []

    cur.execute("create or replace database number_operands")
    cur.execute("create or replace table averages (y number(4,0), f float, b boolean)")
    cur.execute("insert into averages values (2022, 1e30, null), (2023, 1e30, null)")
    cur.execute("insert into averages (b) select y from averages where y = 2022")
    assert rows("select b from averages where y is null") == [(True,)]
    assert rows(
        "select avg(y) - 1, coalesce(avg(y), 0), median(y), y_float.c from averages,"
        " (select case when true then 2024 else 1e30::float end as c) as y_float"
        " group by y_float.c"
    ) == [(Decimal("2021.500000"), Decimal("2022.500000"), Decimal("2022.500"), 2024.0)]
    assert [(d.precision, d.scale) for d in cur.description[:3]] == [(23, 6), (22, 6), (7, 3)]
    assert rows("select avg(y) over (), avg(y) over (order by y) from averages where y = 2022") == [
        (Decimal("2022.000"), Decimal("2022.000000"))
    ]
    assert rows("select avg(y) - 1 from (select 1 as y union all select 2.5)") == [
        (Decimal("0.7500000"),)
    ]
    assert rows(
        "select decode(true, true, y, f), coalesce(y, f), y = f, y in (select f from averages)"
        " from averages where y = 2022"
    ) == [(2022.0, 2022.0, False, None)]
    cur.execute("drop database number_operands")
