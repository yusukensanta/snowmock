import datetime as dt

import pytest
import snowflake.connector


def test_week_start_changes_dayofweek_week_and_date_trunc(conn):
    # Recorded on Snowflake (#255): 2024-12-31 is a Tuesday.
    cur = conn.cursor()

    def read():
        cur.execute(
            "select dayofweek(d), week(d), date_trunc('week', d)"
            " from (select to_date('2024-12-31') as d)"
        )
        return cur.fetchone()

    assert read() == (2, 1, dt.date(2024, 12, 30))
    cur.execute("alter session set week_start = 7, week_of_year_policy = 1")
    assert read() == (3, 53, dt.date(2024, 12, 29))
    assert [(d.name, d.type_code, d.precision) for d in cur.description[:2]] == [
        ("DAYOFWEEK(D)", 0, 2),
        ("WEEK(D)", 0, 2),
    ]
    cur.execute("alter session unset week_start, week_of_year_policy")
    assert read() == (2, 1, dt.date(2024, 12, 30))


def test_date_parts_follow_the_week_parameters_and_session_zone(conn):
    # Recorded on Snowflake (#293).
    cur = conn.cursor()
    cur.execute("alter session set timezone = 'Asia/Kolkata', week_start = 7")
    cur.execute(
        "select date_part(dow, d), extract(week from d), year(d), date_part(epoch_second, d),"
        " year(l), hour(l), date_part(tzm, l)"
        " from (select to_date('2023-12-31') as d,"
        " '2023-12-31 20:45:56 +0000'::timestamp_ltz as l)"
    )
    assert cur.fetchone() == (1, 1, 2023, 1703980800, 2024, 2, 30)
    assert [(d.name, d.precision) for d in cur.description[:3]] == [
        ("DATE_PART(DOW, D)", 2),
        ("EXTRACT(WEEK FROM D)", 2),
        ("YEAR(D)", 4),
    ]
    cur.execute("alter session unset timezone, week_start")

    with pytest.raises(snowflake.connector.ProgrammingError) as err:
        cur.execute("select date_part(fortnight, to_date('2024-01-01'))")
    assert (err.value.errno, err.value.sqlstate) == (1008, "22023")
