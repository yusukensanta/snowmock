import datetime as dt


def test_timestamp_ltz_casts_follow_the_session_time_zone(conn):
    # Recorded on Snowflake (#294).
    cur = conn.cursor()
    sql = (
        "select ltz::date, ltz::varchar"
        " from (select '2024-05-17 23:30:00 +0000'::timestamp_ltz as ltz)"
    )
    cur.execute("alter session set timezone = 'Asia/Tokyo'")
    cur.execute(sql)
    assert cur.fetchone() == (dt.date(2024, 5, 18), "2024-05-18 08:30:00.000 +0900")
    cur.execute("alter session set timezone = 'America/Los_Angeles'")
    cur.execute(sql)
    assert cur.fetchone() == (dt.date(2024, 5, 17), "2024-05-17 16:30:00.000 -0700")
    cur.execute("alter session unset timezone")
