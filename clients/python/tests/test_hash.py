"""HASH and HASH_AGG, as a client compares tables with them (ADR 0018)."""


def test_equal_tables_have_equal_hashes(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute("CREATE DATABASE IF NOT EXISTS hashes")
        cur.execute("CREATE OR REPLACE TABLE hashes.public.a (i INT, s STRING)")
        cur.execute("INSERT INTO hashes.public.a VALUES (1, 'x'), (2, NULL)")
        cur.execute(
            "CREATE OR REPLACE TABLE hashes.public.b AS "
            "SELECT * FROM hashes.public.a ORDER BY i DESC"
        )
        cur.execute(
            "SELECT (SELECT HASH_AGG(*) FROM hashes.public.a)"
            " = (SELECT HASH_AGG(*) FROM hashes.public.b)"
        )
        assert cur.fetchone() == (True,)


def test_distinct_counts_an_instant_once(connect):
    values = (
        "(SELECT '2000-01-01 01:00 +01:00'::TIMESTAMP_TZ AS t"
        " UNION ALL SELECT '2000-01-01 00:00 +00:00'::TIMESTAMP_TZ)"
    )
    with connect() as conn, conn.cursor() as cur:
        cur.execute(f"SELECT HASH_AGG(DISTINCT t) FROM {values}")
        alone = cur.fetchone()
        cur.execute(f"SELECT HASH_AGG(DISTINCT t), COUNT(*) FROM {values}")
        assert cur.fetchone()[0] == alone[0]
        cur.execute(f"SELECT HASH_AGG(t) FROM {values}")
        assert cur.fetchone() != alone


def test_a_star_over_a_using_join_has_the_key_once(connect):
    with connect() as conn, conn.cursor() as cur:
        cur.execute(
            "SELECT HASH(*) = HASH(x, y, z), HASH(* EXCLUDE (y)) = HASH(x, z)"
            " FROM (SELECT 1 AS x, 2 AS y) JOIN (SELECT 1 AS x, 3 AS z) USING (x)"
        )
        assert cur.fetchone() == (True, True)
