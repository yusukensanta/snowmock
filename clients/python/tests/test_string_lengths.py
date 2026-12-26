"""Lengths of grouping set keys, as Snowflake gives them."""


def test_grouping_set_keys_keep_their_lengths(conn):
    with conn.cursor() as cur:
        cur.execute("create or replace database string_lengths")
        cur.execute("create table t (u varchar(5), s varchar(20))")
        for sql, want in [
            ("select upper(u), lower(s) from t group by rollup(upper(u), lower(s))", [15, 20]),
            ("select upper(u), lower(s) from t group by cube(upper(u), lower(s))", [15, 20]),
            ("select upper(u), u || s from t group by grouping sets (upper(u), u || s)", [15, 25]),
        ]:
            cur.execute(sql)
            assert [column.internal_size for column in cur.description] == want, sql
