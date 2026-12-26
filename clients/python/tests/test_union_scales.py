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
