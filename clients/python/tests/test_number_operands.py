import datetime as dt
from decimal import Decimal

import pytest
from snowflake.connector.errors import ProgrammingError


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


def test_nothing_above_a_set_operation_is_rounded_and_median_drops_no_value(conn):
    # A set operation of FLOAT and NUMBER columns, and MEDIAN at high precision
    # (errors recorded on Snowflake 2026-12-23, #293).
    cur = conn.cursor()

    def rows(sql):
        cur.execute(sql)
        return cur.fetchall()

    cur.execute("create or replace database set_operands")
    cur.execute("create or replace table t (n number(10,2), f float)")
    cur.execute("insert into t values (1.5, 0.25), (2.5, 0.1)")
    cur.execute("create or replace table halves (v number(10,4))")
    union = "(select f as x from t union all select n from t)"
    cur.execute(f"insert into halves select x / 2 from {union}")
    assert [float(v) for (v,) in rows("select v from halves order by v")] == [0.05, 0.125, 0.75, 1.25]
    # A FLOAT column (#934), so the sums carry a float's error.
    sums = rows(f"select max(x) + 1, sum(x * 2), sum(x - 1) from {union}")[0]
    assert sums == pytest.approx((3.5, 8.7, 0.35))

    def error(sql):
        with pytest.raises(ProgrammingError) as raised:
            cur.execute(sql)
        return raised.value.errno

    big = " union all ".join(
        f"select '{v}'::number(38,20) as x" for v in ("1", "2", "5000000000000000.5")
    )
    assert rows(f"select median(x) from ({big})") == [(Decimal("2"),)]
    assert error("select median(x) from (select '2'::number(36,35) as x)") == 100046
    assert error("select median(x) from (select '2'::number(38,37) as x)") == 1814
    seconds = "select d::timestamp_ntz from (select extract(day from '2024-05-03'::date) as d)"
    assert rows(seconds)[0][0].second == 3
    assert rows("select sum(x)::timestamp_ltz from (select 3::number(2,0) as x)")[0][0].second == 3
    cur.execute("drop database set_operands")
