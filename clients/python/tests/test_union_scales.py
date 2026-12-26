"""A conditional over a UNION column keeps every fraction of a second."""

import datetime

import pytest

FINE = "select '01:02:03.123'::time(3) h"
COARSE = "select '01:02:03'::time(0) h"


@pytest.mark.parametrize("branches", [(FINE, COARSE), (COARSE, FINE)])
@pytest.mark.parametrize(
    "expr",
    ["coalesce(h, h)", "nvl(h, h)", "iff(true, h, h)", "case when true then h end"],
)
def test_conditionals_keep_the_widest_scale(conn, branches, expr):
    source = f"({branches[0]} union all {branches[1]})"
    with conn.cursor() as cur:
        cur.execute(f"select max({expr}) from {source}")
        assert cur.fetchone() == (datetime.time(1, 2, 3, 123000),)
        cur.execute(f"select coalesce((select max(h) from {source}), null)")
        assert cur.fetchone() == (datetime.time(1, 2, 3, 123000),)


@pytest.mark.parametrize(
    "expr, scale",
    [
        ("greatest(n, n)", 3),
        ("least(n, d)", 3),
        ("nullif(n, d)", 3),
        ("greatest(t2, t5)", 5),
        ("least(t2, null)", 2),
        ("nullif(t2, t5)", 2),
        ("nullif(t5, t2)", 5),
    ],
)
def test_greatest_least_and_nullif_keep_the_scale_of_times(conn, expr, scale):
    source = (
        "(select '2024-01-02'::timestamp_ntz(3) n, '2023-01-01'::date d, "
        "'01:02:03'::time(2) t2, '02:02:03'::time(5) t5)"
    )
    with conn.cursor() as cur:
        cur.execute(f"select {expr} from {source}")
        assert cur.description[0].scale == scale, expr


@pytest.mark.parametrize("branches", [(FINE, COARSE), (COARSE, FINE)])
def test_greatest_over_a_union_keeps_its_fractions(conn, branches):
    with conn.cursor() as cur:
        cur.execute(f"select max(greatest(h, h)) from ({branches[0]} union all {branches[1]})")
        assert cur.fetchone() == (datetime.time(1, 2, 3, 123000),)


def test_nullif_takes_no_scale_from_a_null(conn):
    with conn.cursor() as cur:
        cur.execute("select nullif(null, n) from (select '2024-01-02'::timestamp_ntz(6) n)")
        assert cur.description[0].scale == 9


def test_nullif_of_a_string_and_a_timestamp_is_the_string(conn):
    text = "2024-05-05 01:02:03.123456"
    with conn.cursor() as cur:
        cur.execute(f"select nullif('{text}', n) from (select '2024-01-02'::timestamp_ntz(6) n)")
        assert cur.fetchone() == (text,)
