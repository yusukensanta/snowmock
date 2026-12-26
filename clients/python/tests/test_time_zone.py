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


def test_fractions_of_a_second_before_1970(conn):
    # Sent as one signed number of seconds, as recorded on Snowflake (#461).
    cur = conn.cursor()
    text = "'1968-12-31 23:59:59.999'"
    cur.execute(
        f"select {text}::timestamp_ntz, {text}::timestamp_ntz(3),"
        " '1968-12-31 23:59:59.999 +0100'::timestamp_tz,"
        " '1968-12-31 23:59:59.999 +0000'::timestamp_ltz,"
        " '1969-12-31 23:59:59.5'::timestamp_ntz"
    )
    ntz, ntz3, tz, ltz, last = cur.fetchone()
    want = dt.datetime(1968, 12, 31, 23, 59, 59, 999000)
    assert (ntz, ntz3) == (want, want)
    assert tz == want.replace(tzinfo=dt.timezone(dt.timedelta(hours=1)))
    assert ltz == want.replace(tzinfo=dt.timezone.utc)
    assert last == dt.datetime(1969, 12, 31, 23, 59, 59, 500000)


def test_a_statement_has_parameters_of_its_own(conn):
    cur = conn.cursor()
    cur.execute("alter session set timezone = 'UTC'")
    sql = "select '2024-05-17 23:30:00 +0000'::timestamp_tz::timestamp_ltz::varchar"
    cur.execute(sql, statement_parameters={"TIMEZONE": "Asia/Tokyo"})
    assert cur.fetchone() == ("2024-05-18 08:30:00.000 +0900",)
    cur.execute(sql)
    assert cur.fetchone() == ("2024-05-17 23:30:00.000 Z",)
    cur.execute("alter session unset timezone")
