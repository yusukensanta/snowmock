"""A table column of type TIMESTAMP_TZ keeps the offset of each value (#221)."""

import datetime as dt

import pytest

INDIA = dt.datetime(2024, 5, 6, 7, 8, 9, 123456, tzinfo=dt.timezone(dt.timedelta(hours=5, minutes=30)))
OLD = dt.datetime(1969, 5, 6, 7, 8, 9, 999999, tzinfo=dt.timezone(dt.timedelta(hours=-3, minutes=-30)))


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_tz_columns")
        cur.execute("create table t (id int, tz timestamp_tz, tz3 timestamp_tz(3) not null)")
        yield cur
        cur.execute("drop database if exists py_tz_columns")


def test_aware_datetimes_come_back_with_their_offsets(cur):
    # The connector writes these into the statement as text.
    cur.execute("insert into t values (%s, %s, %s)", (1, INDIA, INDIA))
    cur.executemany("insert into t values (%s, %s, %s)", [(2, OLD, OLD), (3, None, INDIA)])
    rows = cur.execute("select id, tz, tz3 from t order by id").fetchall()
    cut = [moment.replace(microsecond=moment.microsecond // 1000 * 1000) for moment in (INDIA, OLD)]
    assert rows == [(1, INDIA, cut[0]), (2, OLD, cut[1]), (3, None, cut[0])]
    # Aware datetimes are equal when their instants are.
    assert [row[1].utcoffset() for row in rows[:2]] == [INDIA.utcoffset(), OLD.utcoffset()]

    assert [(c.name, c.type_code, c.scale, c.is_nullable) for c in cur.description[1:]] == [
        ("TZ", 7, 9, True),
        ("TZ3", 7, 3, False),
    ]


def test_an_aware_datetime_finds_its_instant(cur):
    cur.execute("create table f (id int, tz timestamp_tz)")
    cur.execute("insert into f values (%s, %s)", (1, INDIA))
    found = "select id from f where tz = %s"
    assert cur.execute(found, (INDIA.astimezone(dt.timezone.utc),)).fetchall() == [(1,)]
    assert cur.execute(found, (INDIA + dt.timedelta(microseconds=1),)).fetchall() == []
