import datetime as dt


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
