"""A tuple IN list compares part by part."""

import pytest


@pytest.fixture
def table(conn):
    with conn.cursor() as cur:
        cur.execute("create or replace database tuple_in")
        cur.execute("create table t (a int, b int)")
        cur.execute("insert into t values (1, 1), (2, null)")
        yield cur


def test_not_in_with_a_null_keeps_no_row(table):
    table.execute("select a from t where (a, b) not in ((1, 2), (2, 3)) order by a")
    assert table.fetchall() == [(1,)]


# The longest list that is written out, and a long one: neither overflows the stack.
@pytest.mark.parametrize("pairs", [100, 2000])
def test_long_lists_run_in_writes_and_subqueries(table, pairs):
    values = ", ".join(f"({i}, {i})" for i in range(pairs))
    lists = f"(a, b) in ({values})"
    table.execute(f"update t set b = b where {lists} or {lists} or {lists}")
    assert table.rowcount == 1
    table.execute(f"select count(*) from t where exists (select 1 from t u where u.a = t.a and (u.a, u.b) in ({values}))")
    assert table.fetchone() == (1,)
    table.execute(f"delete from t where {lists}")
    assert table.rowcount == 1
