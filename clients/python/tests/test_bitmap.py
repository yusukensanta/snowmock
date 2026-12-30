"""The bitmap aggregates, as a client counts distinct values with them (#1204)."""

import json


def test_bitmaps_count_distinct_values(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute(
            "SELECT BITMAP_COUNT(BITMAP_OR_AGG(bitmap)) FROM ("
            "  SELECT g, BITMAP_CONSTRUCT_AGG(v) AS bitmap"
            "  FROM (VALUES (1, 1), (1, 2), (2, 2), (2, 3)) t(g, v) GROUP BY g)"
        )
        assert cur.fetchone() == (3,)


def test_pivot_takes_a_bitmap_aggregate(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute(
            """SELECT BITMAP_COUNT("'a'") FROM (SELECT 'a' k, 3 v) """
            "PIVOT (BITMAP_CONSTRUCT_AGG(v) FOR k IN ('a'))"
        )
        assert cur.fetchone() == (1,)


def test_a_bitmap_is_read_as_an_array(connect):
    with connect() as con, con.cursor() as cur:
        cur.execute(
            "SELECT BITMAP_TO_ARRAY(BITMAP_AND_AGG(bitmap)) FROM ("
            "  SELECT g, BITMAP_CONSTRUCT_AGG(v) AS bitmap"
            "  FROM VALUES (1, 1), (1, 2), (2, 2), (2, 3) AS t(g, v) GROUP BY g)"
        )
        assert json.loads(cur.fetchone()[0]) == [3]
