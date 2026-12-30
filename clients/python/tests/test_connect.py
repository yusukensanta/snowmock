import re
import datetime
from datetime import timedelta
from decimal import Decimal
from zoneinfo import ZoneInfo

import pytest
from snowflake.connector import ProgrammingError
from snowflake.connector.constants import FIELD_ID_TO_NAME


def test_connects_runs_select_1_and_closes(connect):
    conn = connect()
    cur = conn.cursor()
    assert cur.execute("select 1").fetchall() == [(1,)]
    assert re.fullmatch(r"[0-9a-f-]{36}", cur.sfqid)
    conn.close()
    assert conn.is_closed()


def test_applies_the_context_requested_at_login(connect):
    # Snowflake ignores a requested database or schema that does not exist,
    # so create them first (in another session).
    with connect() as setup:
        setup.cursor().execute("create database if not exists py_analytics")
        setup.cursor().execute("create schema if not exists py_analytics.raw")

    with connect(
        user="alice", role="sysadmin", database="py_analytics", schema="raw"
    ) as conn:
        row = (
            conn.cursor()
            .execute(
                "select current_user(), current_role(), current_database(), current_schema(), current_warehouse()"
            )
            .fetchone()
        )
    assert row == ("ALICE", "SYSADMIN", "PY_ANALYTICS", "RAW", None)


def test_session_parameters_sent_at_login_show_at_session_level(connect):
    sent = {
        "timezone": "Asia/Tokyo",  # names are case-insensitive
        "QUERY_TAG": "probe",
        "CLIENT_PREFETCH_THREADS": "7",  # a number as text
        "AUTOCOMMIT": False,
        "STATEMENT_TIMEOUT_IN_SECONDS": 60,  # a warehouse parameter
        "CLIENT_RESULT_CHUNK_SIZE": "abc",  # wrong type: ignored
        "LOCK_TIMEOUT": 2.5,  # not a whole number: ignored
        "NETWORK_POLICY": "nope",  # a user object parameter: ignored
        "NOT_A_PARAMETER_XYZ": "x",  # unknown: ignored
    }
    with connect(session_parameters=sent) as conn:
        cur = conn.cursor()
        cur.execute("show parameters in session")
        names = [d.name for d in cur.description]
        rows = {r[0]: dict(zip(names, r)) for r in cur.fetchall()}
        no_scope = cur.execute("show parameters like 'TIMEZONE'").fetchall()
        in_account = cur.execute(
            "show parameters like 'TIMEZONE' in account"
        ).fetchall()

    def shown(key):
        return rows[key]["value"], rows[key]["default"], rows[key]["level"]

    assert shown("TIMEZONE") == (
        "Asia/Tokyo",
        "America/Los_Angeles",
        "SESSION",
    )
    assert shown("QUERY_TAG") == ("probe", "", "SESSION")
    assert shown("CLIENT_PREFETCH_THREADS") == ("7", "4", "SESSION")
    assert shown("AUTOCOMMIT") == ("false", "true", "SESSION")
    assert shown("STATEMENT_TIMEOUT_IN_SECONDS") == ("60", "172800", "SESSION")
    assert shown("CLIENT_RESULT_CHUNK_SIZE") == ("160", "160", "")
    assert shown("LOCK_TIMEOUT") == ("43200", "43200", "")
    assert "NETWORK_POLICY" not in rows
    assert "NOT_A_PARAMETER_XYZ" not in rows
    assert [(r[1], r[3]) for r in no_scope] == [("Asia/Tokyo", "SESSION")]
    assert [(r[1], r[3]) for r in in_account] == [("America/Los_Angeles", "")]


def test_session_parameters_default_without_any_sent(conn):
    rows = (
        conn.cursor()
        .execute("show parameters like 'TIMEZONE' in session")
        .fetchall()
    )
    assert [(r[0], r[1], r[3]) for r in rows] == [
        ("TIMEZONE", "America/Los_Angeles", "")
    ]


@pytest.mark.parametrize(
    "time_zone", [None, "Asia/Tokyo", "UTC", "Europe/Paris"]
)
def test_timestamp_ltz_renders_in_the_session_time_zone(connect, time_zone):
    # Recorded on Snowflake (#103): the connector renders TIMESTAMP_LTZ in the
    # TIMEZONE the server reports, which is the one sent at login.
    sent = {"TIMEZONE": time_zone} if time_zone else {}
    with connect(session_parameters=sent) as conn:
        cur = conn.cursor()
        cur.execute("create database if not exists py_tz")
        cur.execute("show databases like 'PY_TZ'")
        names = [d.name for d in cur.description]
        created = dict(zip(names, cur.fetchone()))["created_on"]
    expected = time_zone or "America/Los_Angeles"
    assert str(created.tzinfo) == expected
    assert (
        created.utcoffset()
        == created.astimezone(ZoneInfo(expected)).utcoffset()
    )


def test_alter_session_set_timezone_changes_how_timestamps_render(conn):
    # Recorded on Snowflake (#255): the statement's own response already
    # reports the new zone, and UNSET goes back to the default.
    cur = conn.cursor()

    def now():
        return cur.execute("select current_timestamp()").fetchone()[0]

    cur.execute("alter session set timezone = 'Asia/Tokyo' query_tag = 'e2e'")
    assert cur.fetchall() == [("Statement executed successfully.",)]
    assert str(now().tzinfo) == "Asia/Tokyo"
    assert now().utcoffset() == timedelta(hours=9)
    shown = cur.execute("show parameters like 'QUERY_TAG' in session").fetchall()
    assert [(r[1], r[3]) for r in shown] == [("e2e", "SESSION")]

    with pytest.raises(ProgrammingError) as error:
        cur.execute("alter session set timezone = 'UTC', week_start = 8")
    assert (error.value.errno, error.value.sqlstate) == (1008, "22023")
    assert str(now().tzinfo) == "Asia/Tokyo"

    cur.execute("alter session unset timezone, query_tag")
    assert str(now().tzinfo) == "America/Los_Angeles"


def test_current_timestamp_is_ltz_in_the_session_time_zone(connect):
    # Recorded on Snowflake (#136): CURRENT_TIMESTAMP is TIMESTAMP_LTZ (type
    # code 6) with scale 9, with or without parentheses.
    with connect(session_parameters={"TIMEZONE": "Asia/Tokyo"}) as conn:
        cur = conn.cursor()
        row = cur.execute(
            "select current_timestamp(), current_timestamp"
        ).fetchone()
        assert [(d.type_code, d.scale) for d in cur.description] == [
            (6, 9),
            (6, 9),
        ]
    for value in row:
        assert str(value.tzinfo) == "Asia/Tokyo"
        assert value.utcoffset() == timedelta(hours=9)


def test_current_time_functions_have_snowflake_types(conn):
    # Recorded on Snowflake (#138). Type codes: 6 TIMESTAMP_LTZ, 8 TIMESTAMP_NTZ.
    cur = conn.cursor()
    row = cur.execute(
        "select current_timestamp(3), current_timestamp(0), localtimestamp(), localtimestamp,"
        " getdate(), systimestamp(), sysdate()"
    ).fetchone()
    assert [(d.type_code, d.scale) for d in cur.description] == [
        (6, 3),
        (6, 0),
        (6, 9),
        (6, 9),
        (6, 9),
        (6, 9),
        (8, 9),
    ]
    # The scale is how many fractional digits a client gets.
    assert row[1].microsecond == 0
    assert row[0].microsecond % 1000 == 0
    # SYSDATE is the statement's instant as UTC wall time.
    assert row[6].tzinfo is None
    assert row[6] == row[2].astimezone(ZoneInfo("UTC")).replace(tzinfo=None)


@pytest.mark.parametrize(
    ("sql", "errno"),
    [
        ("select current_timestamp(10)", 1813),
        ("select current_timestamp(1+2)", 1046),
        ("select getdate(3)", 939),
        ("select getdate", 904),  # a column name without parentheses
        ("select current_time(10)", 1815),
        ("select localtime(1+1)", 1046),
        ("select current_date(1)", 939),
    ],
)
def test_current_time_functions_reject_bad_arguments(conn, sql, errno):
    with pytest.raises(ProgrammingError) as err:
        conn.cursor().execute(sql)
    assert err.value.errno == errno


@pytest.mark.parametrize("time_zone", ["Asia/Tokyo", "Asia/Kathmandu"])
def test_current_time_is_the_time_of_day_in_the_session_time_zone(
    connect, time_zone
):
    # Recorded on Snowflake (#147): CURRENT_TIME and LOCALTIME are TIME (type
    # code 12) in the session's TIMEZONE, with an optional precision.
    with connect(session_parameters={"TIMEZONE": time_zone}) as conn:
        cur = conn.cursor()
        row = cur.execute(
            "select current_timestamp(), current_time(), localtime, current_time(3), localtime(0)"
        ).fetchone()
        assert [(d.type_code, d.scale) for d in cur.description[1:]] == [
            (12, 9),
            (12, 9),
            (12, 3),
            (12, 0),
        ]
    now = row[0]
    assert str(now.tzinfo) == time_zone
    assert row[1] == row[2] == now.time()
    assert row[3] == now.time().replace(
        microsecond=now.microsecond // 1000 * 1000
    )
    assert row[4] == now.time().replace(microsecond=0)


def test_decodes_each_type_the_way_snowflake_sends_it(conn):
    cur = conn.cursor()
    row = cur.execute(
        "select 42 as i, 12.50 as d, -0.005 as n, 1e3 as f, true as t, false as ff, 'héllo' as s, null as z"
    ).fetchone()
    # NUMBER with a scale comes back as Decimal, exactly. A numeric literal is
    # typed by its value: 12.50 is 12.5, and 1e3 is the integer 1000.
    assert row == (
        42,
        Decimal("12.5"),
        Decimal("-0.005"),
        1000,
        True,
        False,
        "héllo",
        None,
    )
    assert type(row[1]) is Decimal and type(row[3]) is int

    described = {
        d.name: (FIELD_ID_TO_NAME[d.type_code], d.scale)
        for d in cur.description
    }
    assert described["I"] == ("FIXED", 0)
    assert described["D"] == ("FIXED", 1)
    assert described["N"] == ("FIXED", 3)
    assert described["F"] == ("FIXED", 0)
    assert described["T"][0] == "BOOLEAN"
    assert described["S"][0] == "TEXT"


# Recorded from Snowflake with the Python connector 5.4.0 (#93):
# (literal, column name, type, precision, scale, internal_size, nullable, value).
# A numeric literal is an exact NUMBER typed by its value while it fits 38
# digits, otherwise a FLOAT; only boolean and NULL literals are nullable; a
# bare NULL is a zero-length VARCHAR and an empty string a VARCHAR(1).
RECORDED_LITERALS = [
    ("1", "1", "FIXED", 1, 0, None, False, 1),
    ("-2.50", "-2.50", "FIXED", 2, 1, None, False, Decimal("-2.5")),
    ("'ab'", "'AB'", "TEXT", None, None, 2, False, "ab"),
    ("true", "TRUE", "BOOLEAN", None, None, None, True, True),
    ("null", "NULL", "TEXT", None, None, 0, True, None),
    ("1.5e3", "1.5E3", "FIXED", 4, 0, None, False, 1500),
    ("0.0", "0.0", "FIXED", 1, 0, None, False, 0),
    ("100.00", "100.00", "FIXED", 3, 0, None, False, 100),
    ("-0.10", "-0.10", "FIXED", 2, 1, None, False, Decimal("-0.1")),
    ("0.5", "0.5", "FIXED", 2, 1, None, False, Decimal("0.5")),
    ("1.50", "1.50", "FIXED", 2, 1, None, False, Decimal("1.5")),
    ("1.0", "1.0", "FIXED", 1, 0, None, False, 1),
    ("007", "007", "FIXED", 1, 0, None, False, 7),
    ("1e3", "1E3", "FIXED", 4, 0, None, False, 1000),
    ("1.5e-3", "1.5E-3", "FIXED", 5, 4, None, False, Decimal("0.0015")),
    ("1.0e0", "1.0E0", "FIXED", 1, 0, None, False, 1),
    ("2.5e1", "2.5E1", "FIXED", 2, 0, None, False, 25),
    ("1e20", "1E20", "FIXED", 21, 0, None, False, 100000000000000000000),
    (
        "12345678901234567890123",
        "12345678901234567890123",
        "FIXED",
        23,
        0,
        None,
        False,
        12345678901234567890123,
    ),
    ("false", "FALSE", "BOOLEAN", None, None, None, True, False),
    # Edge cases from the second recording.
    ("-5", "-5", "FIXED", 1, 0, None, False, -5),
    ("+5", "+5", "FIXED", 2, 0, None, False, 5),
    ("+(5)", "+(5)", "FIXED", 2, 0, None, False, 5),
    ("-0", "-0", "FIXED", 1, 0, None, False, 0),
    ("-0.0", "-0.0", "FIXED", 1, 0, None, False, 0),
    (".5", ".5", "FIXED", 2, 1, None, False, Decimal("0.5")),
    ("5.", "5.", "FIXED", 1, 0, None, False, 5),
    ("0e0", "0E0", "FIXED", 1, 0, None, False, 0),
    ("-1.5e3", "-1.5E3", "FIXED", 4, 0, None, False, -1500),
    ("0.000001", "0.000001", "FIXED", 7, 6, None, False, Decimal("0.000001")),
    ("1e37", "1E37", "FIXED", 38, 0, None, False, 10**37),
    ("9" * 38, "9" * 38, "FIXED", 38, 0, None, False, int("9" * 38)),
    ("1e38", "1E38", "REAL", None, None, None, False, 1e38),
    ("1e40", "1E40", "REAL", None, None, None, False, 1e40),
    ("1e-38", "1E-38", "REAL", None, None, None, False, 1e-38),
    ("1E-40", "1E-40", "REAL", None, None, None, False, 1e-40),
    ("1e400", "1E400", "REAL", None, None, None, False, float("inf")),
    (
        "1.23456789012345678901234567890123456789",
        "1.23456789012345678901234567890123456789",
        "REAL",
        None,
        None,
        None,
        False,
        1.2345678901234567,
    ),
    ("''", "''", "TEXT", None, None, 1, False, ""),
    ("'héllo'", "'HÉLLO'", "TEXT", None, None, 5, False, "héllo"),
    ("'日本'", "'日本'", "TEXT", None, None, 2, False, "日本"),
    ("'it''s'", "'IT''S'", "TEXT", None, None, 4, False, "it's"),
    ("(1.50)", "(1.50)", "FIXED", 2, 1, None, False, Decimal("1.5")),
    ("-(2.50)", "-(2.50)", "FIXED", 2, 1, None, False, Decimal("-2.5")),
]


@pytest.mark.parametrize(
    "recorded", RECORDED_LITERALS, ids=[r[0] for r in RECORDED_LITERALS]
)
def test_types_literals_the_way_snowflake_does(conn, recorded):
    (
        literal,
        name,
        type_name,
        precision,
        scale,
        internal_size,
        nullable,
        value,
    ) = recorded
    cur = conn.cursor()
    (fetched,) = cur.execute(f"select {literal}").fetchone()
    (d,) = cur.description
    assert (
        d.name,
        FIELD_ID_TO_NAME[d.type_code],
        d.precision,
        d.scale,
        d.internal_size,
        d.is_nullable,
    ) == (
        name,
        type_name,
        precision,
        scale,
        internal_size,
        nullable,
    )
    assert fetched == value
    assert type(fetched) is type(value)


def test_rejects_an_integer_literal_over_38_digits(conn):
    # Recorded from Snowflake (#93): a decimal or exponent literal this large
    # becomes a FLOAT, but a plain integer literal is a compilation error.
    with pytest.raises(ProgrammingError) as err:
        conn.cursor().execute("select 123456789012345678901234567890123456789")
    assert (err.value.errno, err.value.sqlstate) == (1067, "42601")
    assert "Error line 1 at position 7" in err.value.msg
    assert (
        "Integer literal is out of representable range: 1234" in err.value.msg
    )


@pytest.mark.parametrize(
    ("sql", "op"),
    [
        ("select -+5", "-"),
        ("select +-5", "+"),
        ("select - -5", "-"),
        ("select +-5 from (select 1)", "+"),
    ],
)
def test_rejects_stacked_signs_over_a_literal(conn, sql, op):
    # Recorded from Snowflake (#123, #247); `-(-5)` is fine.
    with pytest.raises(ProgrammingError) as err:
        conn.cursor().execute(sql)
    assert (err.value.errno, err.value.sqlstate) == (1005, "42P13")
    assert f"invalid function '{op}'" in err.value.msg


def test_types_literals_in_one_select_like_snowflake(conn):
    cur = conn.cursor()
    row = cur.execute("select 1, -2.50, 'ab', true, null, 1.5e3").fetchone()
    assert row == (1, Decimal("-2.5"), "ab", True, None, 1500)
    assert [
        (
            d.name,
            FIELD_ID_TO_NAME[d.type_code],
            d.precision,
            d.scale,
            d.internal_size,
            d.is_nullable,
        )
        for d in cur.description
    ] == [
        ("1", "FIXED", 1, 0, None, False),
        ("-2.50", "FIXED", 2, 1, None, False),
        ("'AB'", "TEXT", None, None, 2, False),
        ("TRUE", "BOOLEAN", None, None, None, True),
        ("NULL", "TEXT", None, None, 0, True),
        ("1.5E3", "FIXED", 4, 0, None, False),
    ]


def test_names_unaliased_columns_after_the_upper_cased_expression(conn):
    cur = conn.cursor()
    cur.execute("select 'abc', current_version()")
    assert [d.name for d in cur.description] == ["'ABC'", "CURRENT_VERSION()"]


def test_reports_syntax_errors_with_snowflakes_code_and_sqlstate(conn):
    with pytest.raises(ProgrammingError) as err:
        conn.cursor().execute("select 1 +")
    assert err.value.errno == 1003
    assert err.value.sqlstate == "42000"
    assert err.value.sfqid


def test_dict_cursor_uses_column_names(conn):
    from snowflake.connector import DictCursor

    row = conn.cursor(DictCursor).execute("select 1 as a, 'x' as b").fetchone()
    assert row == {"A": 1, "B": "x"}


def test_unions_take_the_widest_branch(conn):
    # Recorded on Snowflake (#191): a UNION takes the largest scale and the
    # longest length of its branches, in either order.
    cur = conn.cursor()
    for sql, expected in [
        (
            "select current_time(2) union all select current_time(5)",
            (12, None, 5),
        ),
        (
            "select current_timestamp(6) union all select current_timestamp(3)",
            (6, None, 6),
        ),
        ("select 'abc' union all select 'abcdef'", (2, 6, None)),
    ]:
        cur.execute(sql)
        assert [
            (d.type_code, d.internal_size, d.scale) for d in cur.description
        ] == [expected], sql


def test_casts_to_time_take_the_targets_scale(conn):
    # Recorded on Snowflake (#187): a cast to TIME(n) truncates to n digits and
    # has scale n; TIME is TIME(9), whatever the input's scale.
    cur = conn.cursor()
    row = cur.execute(
        "select '12:34:56.987654321'::time(9)::time(3), '23:59:59.9999'::time(4)::time(0),"
        " current_time(3)::time, try_cast('01:02:03.456789' as time(3))"
    ).fetchone()
    assert row[:2] == (
        datetime.time(12, 34, 56, 987000),
        datetime.time(23, 59, 59),
    )
    assert row[3] == datetime.time(1, 2, 3, 456000)
    assert [
        (d.type_code, d.scale, d.is_nullable) for d in cur.description
    ] == [
        (12, 3, False),
        (12, 0, False),
        (12, 9, False),
        (12, 3, True),
    ]


def test_current_date_is_the_date_in_the_session_time_zone(connect):
    # Recorded on Snowflake (#186): CURRENT_DATE is a non-null DATE (type
    # code 3) in the session's TIMEZONE. UTC+14 and UTC-12 are 26 hours
    # apart, so at any instant one of them is on a different date from UTC.
    dates = {}
    for time_zone in ["Pacific/Kiritimati", "Etc/GMT+12", "UTC"]:
        with connect(session_parameters={"TIMEZONE": time_zone}) as conn:
            cur = conn.cursor()
            row = cur.execute(
                "select current_timestamp(), current_date, current_date()"
            ).fetchone()
            assert [
                (d.type_code, d.is_nullable) for d in cur.description[1:]
            ] == [(3, False), (3, False)]
        assert row[1] == row[2] == row[0].date()
        dates[time_zone] = row[1]
    assert (
        dates["Pacific/Kiritimati"] != dates["UTC"]
        or dates["Etc/GMT+12"] != dates["UTC"]
    )


def test_conditionals_take_the_widest_branch(conn):
    # Recorded on Snowflake (#177): CASE, COALESCE, NVL and IFF are as long or
    # as precise as their widest branch; a NULL beside a string is unsized.
    cur = conn.cursor()
    cur.execute("create database if not exists py_widths")
    cur.execute(
        "create or replace table py_widths.public.t (c boolean, s varchar(20) not null, u varchar(5), t2 time(2), t5 time(5))"
    )
    cur.execute(
        "insert into py_widths.public.t values (true, 'abcdefghijklmnopqrst', null, null, '01:02:03.45678')"
    )
    row = cur.execute(
        "select coalesce(u, s), nvl(u, s), case when c then u else s end, case when c then u end,"
        " iff(c, t2, t5), coalesce(t2, t5) from py_widths.public.t"
    ).fetchone()
    assert row[:2] == ("abcdefghijklmnopqrst", "abcdefghijklmnopqrst")
    assert [
        (d.type_code, d.internal_size, d.scale) for d in cur.description
    ] == [
        (2, 20, None),
        (2, 20, None),
        (2, 20, None),
        (2, 134217728, None),
        (12, None, 5),
        (12, None, 5),
    ]


def test_substr_left_and_right_take_negative_arguments_like_snowflake(conn):
    # Recorded on Snowflake (#182): a negative position counts from the end,
    # 0 is 1, and a negative length or count gives an empty string.
    cur = conn.cursor()
    cur.execute(
        "select substr('abcd', -2), substr('abcd', -3, 2), substr('abcd', -5), substr('abcd', 0, 2), "
        "substr('abcd', 2, -1), substring('héllo', -3, 2), left('abc', -1), right('abc', -1)"
    )
    assert cur.fetchone() == ("cd", "bc", "", "ab", "", "ll", "", "")
    cur.execute(
        "select substr(s, p) from (select 'abcd' s, -2 p union all select 'xy', -2 "
        "union all select 'xy', -3 union all select 'abc', 0) order by 1"
    )
    assert [r[0] for r in cur.fetchall()] == ["", "abc", "cd", "xy"]


def test_truncate_is_trunc(conn):
    # Recorded on Snowflake (#185): TRUNCATE gives TRUNC's values, named as
    # written, typed as Snowflake does (#197).
    cur = conn.cursor()
    cur.execute(
        "select truncate(1.567, 1), trunc(1.567, 1), truncate(-1.567), truncate(1.567, 2.5)"
    )
    assert [d.name for d in cur.description] == [
        "TRUNCATE(1.567, 1)",
        "TRUNC(1.567, 1)",
        "TRUNCATE(-1.567)",
        "TRUNCATE(1.567, 2.5)",
    ]
    assert cur.fetchone() == (
        Decimal("1.5"),
        Decimal("1.5"),
        Decimal("-1"),
        Decimal("1.567"),
    )
    # NUMBER(5,1), NUMBER(5,1), NUMBER(5,0), NUMBER(18,3)
    assert [(d.precision, d.scale) for d in cur.description] == [
        (5, 1),
        (5, 1),
        (5, 0),
        (18, 3),
    ]


def test_repeat_and_pad_stop_at_the_longest_string(conn):
    # Recorded on Snowflake (#184): past 134217728 characters REPEAT, LPAD and
    # RPAD fail with 100078; a NULL result doesn't fail.
    cur = conn.cursor()
    for sql in [
        "select repeat('a', 200000000)",
        "select lpad('a', 134217729, 'x')",
        "select rpad('a', 200000000)",
    ]:
        with pytest.raises(ProgrammingError) as e:
            cur.execute(sql)
        assert (e.value.errno, e.value.sqlstate) == (100078, "22000"), sql
    cur.execute(
        "select repeat('', 200000000), repeat(null, 200000000), lpad('a', 200000000, null)"
    )
    assert cur.fetchone() == ("", None, None)


def test_values_tables_name_columns_column1_upwards(conn):
    # Recorded on Snowflake (#200): a VALUES table's columns are COLUMN1, …
    cur = conn.cursor()
    cur.execute("select column1, column2 from values ('a', 1), ('b', 2) order by 1")
    assert [d.name for d in cur.description] == ["COLUMN1", "COLUMN2"]
    assert cur.fetchall() == [("a", 1), ("b", 2)]
    cur.execute("select * from values ('a', 1), ('b', 2) order by 1")
    assert [d.name for d in cur.description] == ["COLUMN1", "COLUMN2"]
    cur.execute("select v.column1 from values (1), (2) as v order by 1")
    assert cur.fetchall() == [(1,), (2,)]
    cur.execute("select x from values (1), (2) as v(x) order by 1")
    assert [d.name for d in cur.description] == ["X"]
    cur.execute("select column1 from (values (1), (2)) order by 1")
    assert [d.name for d in cur.description] == ["COLUMN1"]
    assert cur.fetchall() == [(1,), (2,)]


def test_values_tables_can_be_joined_without_aliases(conn):
    cur = conn.cursor()
    cur.execute("select * from values (1) cross join values (2)")
    assert cur.fetchall() == [(1, 2)]


def test_context_functions_of_the_connection(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute("select current_client(), current_ip_address(), current_statement()")
        client, address, statement = cur.fetchone()
    assert client.startswith("PythonConnector ")
    assert address == "127.0.0.1"
    assert statement.startswith("select current_client()")


def test_context_functions_in_statements(connect):
    with connect(user="alice", role="sysadmin") as conn, conn.cursor() as cur:
        cur.execute("create or replace database py_ctx")
        cur.execute("create table t (who varchar default current_user(), r varchar)")
        cur.execute("insert into t (r) values (current_role())")
        cur.execute("create view v as select who, r, current_schema() s from t")
        row = cur.execute("select * from v where who = current_user()").fetchone()
    assert row == ("ALICE", "SYSADMIN", "PUBLIC")


def test_semi_structured_columns_have_no_length(conn):
    cur = conn.cursor()
    # Recorded on Snowflake (#1367).
    cur.execute("select to_variant(1) v, object_construct('a', 1) o, array_construct(1) a")
    assert [d.internal_size for d in cur.description] == [None, None, None]


def test_put_quotes_a_refused_boolean_as_written(conn, tmp_path):
    cur = conn.cursor()
    # Recorded on Snowflake (#1367).
    path = tmp_path / "a.csv"
    path.write_text("1\n")
    cur.execute("create database if not exists put_words")
    cur.execute("create stage put_words.public.s")
    with pytest.raises(ProgrammingError) as refused:
        cur.execute(f"put file://{path} @put_words.public.s overwrite = maybe")
    assert refused.value.errno == 1008
    assert "invalid value [maybe] for parameter 'OVERWRITE'" in refused.value.msg
