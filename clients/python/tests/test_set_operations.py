"""A string beside a number in a set operation is converted to a number."""

from decimal import Decimal

import pytest
import snowflake.connector


@pytest.fixture
def mixed(conn):
    with conn.cursor() as cur:
        cur.execute("create or replace database set_operations")
        cur.execute("create table t (s varchar, i int)")
        cur.execute("insert into t values ('1', 1), ('2.5', 2)")
        cur.execute("create view mixed as select i v from t union all select s from t")
        yield cur


def test_strings_become_numbers(mixed):
    mixed.execute("select v from mixed order by v")
    assert [row[0] for row in mixed.fetchall()] == [Decimal(n) for n in ("1", "1", "2", "2.5")]


def test_text_functions_get_the_text_of_the_number(mixed):
    mixed.execute("select listagg(v, ',') within group (order by v), max(upper(v)) from mixed")
    assert mixed.fetchone() == ("1.00000,1.00000,2.00000,2.50000", "2.50000")
    mixed.execute("select listagg(v, ',') over () from mixed limit 1")
    assert sorted(mixed.fetchone()[0].split(",")) == ["1.00000", "1.00000", "2.00000", "2.50000"]


def test_text_that_is_not_a_number_fails(mixed):
    with pytest.raises(snowflake.connector.errors.ProgrammingError) as error:
        mixed.execute("select 1 union all select 'a'")
    assert error.value.errno == 100038
