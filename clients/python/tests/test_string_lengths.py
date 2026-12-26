"""Lengths of grouping set keys, as Snowflake gives them."""


def test_grouping_set_keys_keep_their_lengths(conn):
    with conn.cursor() as cur:
        cur.execute("create or replace database string_lengths")
        cur.execute("create table t (u varchar(5), s varchar(20))")
        for sql, want in [
            ("select upper(u), initcap(s) from t group by rollup(upper(u), initcap(s))", [15, 60]),
            ("select upper(u), initcap(s) from t group by cube(upper(u), initcap(s))", [15, 60]),
            ("select upper(u), u || s from t group by grouping sets (upper(u), u || s)", [15, 25]),
        ]:
            cur.execute(sql)
            assert [column.internal_size for column in cur.description] == want, sql


def test_a_value_longer_than_lower_reports_is_still_stored(conn):
    with conn.cursor() as cur:
        cur.execute("create or replace database string_lengths")
        cur.execute("create table t (u varchar(5))")
        cur.execute("insert into t values ('\u0130\u0130\u0130\u0130\u0130')")
        cur.execute("create table k as select max(lower(u)) l from t")
        cur.execute("select length(l) from k")
        assert cur.fetchone() == (10,)
