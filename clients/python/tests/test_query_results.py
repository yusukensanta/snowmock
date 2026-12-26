"""LAST_QUERY_ID and RESULT_SCAN with the ids that the driver has."""


def test_a_result_is_read_again_by_its_id(conn):
    cur = conn.cursor()
    cur.execute("select column1 as n, column2 as s from values (1, 'a'), (2, 'b')")
    query_id = cur.sfqid
    cur.execute("select last_query_id()")
    assert cur.fetchone() == (query_id,)
    cur.execute(f"select s from table(result_scan('{query_id}')) where n = 2")
    assert cur.fetchall() == [("b",)]
    cur.execute("select max(n) from table(result_scan(%s))", (query_id,))
    assert cur.fetchone() == (2,)
    # What the driver itself offers for a query that ran before.
    cur.get_results_from_sfqid(query_id)
    assert sorted(cur.fetchall()) == [(1, "a"), (2, "b")]


def test_show_is_filtered_by_a_query(conn):
    cur = conn.cursor()
    cur.execute("show parameters")
    cur.execute(
        'select "key", "default" from table(result_scan(last_query_id()))'
        " where \"key\" = 'TIMEZONE'"
    )
    assert cur.fetchall() == [("TIMEZONE", "America/Los_Angeles")]
