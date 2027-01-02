"""Views are read as their query; CREATE TABLE ... AS SELECT and ... LIKE make tables."""

from decimal import Decimal

import pytest
from snowflake.connector import DatabaseError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_views")
        cur.execute(
            """create table orders (
                 id int not null,
                 customer varchar(10),
                 amount number(10,2) default 0,
                 note string)"""
        )
        cur.execute(
            """insert into orders (id, customer, amount) values
                 (1, 'ann', 12.50), (2, 'bob', 7), (3, 'ann', 1.25)"""
        )
        cur.execute("create table customers (name varchar(10), city varchar(20))")
        cur.execute("insert into customers values ('ann', 'Oslo'), ('bob', 'Rome')")
        yield cur
        cur.execute("drop database if exists py_views")


def described(cur):
    """Each result column as (name, type name, precision, scale, internal size, nullable)."""
    return [
        (d.name, FIELD_ID_TO_NAME[d.type_code], d.precision, d.scale, d.internal_size, d.is_nullable)
        for d in cur.description
    ]


def test_a_view_is_read_like_its_query(cur):
    cur.execute("create view big as select id, customer, amount * 2 as doubled from orders where amount > 5")
    assert cur.fetchone() == ("View BIG successfully created.",)
    cur.execute("select * from big order by id")
    assert described(cur) == [
        ("ID", "FIXED", 38, 0, None, False),
        ("CUSTOMER", "TEXT", None, None, 10, True),
        ("DOUBLED", "FIXED", 11, 2, None, True),
    ]
    assert cur.fetchall() == [(1, "ann", Decimal("25.00")), (2, "bob", Decimal("14.00"))]
    # A view has no rows of its own: it reads the table as it is now.
    cur.execute("insert into orders (id, customer, amount) values (4, 'cy', 50)")
    assert cur.execute("select count(*), max(doubled) from py_views.public.big").fetchone() == (3, Decimal("100.00"))
    assert cur.execute("select id from big where doubled > %s order by 1", (20,)).fetchall() == [(1,), (4,)]
    cur.execute("create or replace view big as select id from orders where id < 3")
    assert cur.execute("select * from big order by 1").fetchall() == [(1,), (2,)]


def test_a_view_in_a_join_a_subquery_a_cte_and_another_view(cur):
    cur.execute(
        "create view totals (who, total) as select customer, sum(amount) from orders where id <= 3 group by customer"
    )
    cur.execute(
        "create view located as select t.who, t.total, c.city from totals t join customers c on c.name = t.who"
    )
    cur.execute(
        """create view top_city as
             with best as (select max(total) m from located)
             select city from located, best where total = m"""
    )
    assert cur.execute("select who, total from totals order by who").fetchall() == [
        ("ann", Decimal("13.75")),
        ("bob", Decimal("7.00")),
    ]
    assert cur.execute(
        "select c.city, t.total from customers c join totals t on t.who = c.name order by 1"
    ).fetchall() == [("Oslo", Decimal("13.75")), ("Rome", Decimal("7.00"))]
    assert cur.execute(
        "select name from customers where name in (select who from totals where total > 10)"
    ).fetchall() == [("ann",)]
    assert cur.execute(
        "with t as (select * from located where city = 'Rome') select who, (select count(*) from totals) from t"
    ).fetchall() == [("bob", 2)]
    assert cur.execute("select * from top_city").fetchall() == [("Oslo",)]
    assert cur.execute("select totals.who, x.who from totals join totals x on x.total < totals.total").fetchall() == [
        ("ann", "bob")
    ]


def test_names_in_a_view_resolve_in_the_views_schema(cur):
    cur.execute("create schema py_views.other")
    try:
        cur.execute("create table orders (id int)")
        cur.execute("insert into orders values (10), (20)")
        # `orders` is OTHER.ORDERS here; `public.customers` is in the view's database.
        cur.execute("create view v as select o.id, (select count(*) from public.customers) n from orders o")
        cur.execute("create view w as select id + n as s from v")
        cur.execute("create database py_views_elsewhere")
        assert cur.execute("select * from py_views.other.v order by id").fetchall() == [(10, 2), (20, 2)]
        assert cur.execute("select s from py_views.other.w order by 1").fetchall() == [(12,), (22,)]
    finally:
        cur.execute("drop database if exists py_views_elsewhere")
        cur.execute("use schema py_views.public")
    assert cur.execute("select count(*) from other.v join orders using (id)").fetchone() == (0,)


def test_a_view_that_cannot_be_read_and_a_view_that_is_written_to(cur):
    with pytest.raises(DatabaseError) as err:
        cur.execute("select * from no_such_view")
    assert (err.value.errno, err.value.sqlstate) == (2003, "42S02")
    with pytest.raises(DatabaseError) as err:
        cur.execute("create view broken as select * from nowhere")
    assert (err.value.errno, err.value.sqlstate) == (2003, "42S02")
    cur.execute("create table nowhere (x int)")
    cur.execute("create view broken as select * from nowhere")
    cur.execute("drop table nowhere")
    with pytest.raises(DatabaseError) as err:
        cur.execute("select * from broken")
    assert (err.value.errno, err.value.sqlstate) == (2037, "42601")
    assert "BROKEN" in err.value.msg and "NOWHERE" in err.value.msg
    cur.execute("create view readonly as select id from orders")
    before = cur.execute("select count(*) from orders").fetchone()
    for sql in ["insert into readonly values (9)", "insert into readonly select id from orders"]:
        with pytest.raises(DatabaseError) as err:
            cur.execute(sql)
        assert (err.value.errno, err.value.sqlstate) == (1759, "42601"), sql
    assert cur.execute("select count(*) from orders").fetchone() == before
    assert cur.execute("select count(*) from readonly").fetchone() == before


def test_show_describe_and_drop_view(cur):
    cur.execute("create view listed comment = 'for show' as select id from orders")
    cur.execute("show views like 'listed'")
    names = [d.name for d in cur.description]
    row = cur.fetchone()
    assert row[names.index("name")] == "LISTED"
    assert row[names.index("comment")] == "for show"
    assert [r[0] for r in cur.execute("describe view listed").fetchall()] == ["ID"]
    assert cur.execute("select count(*) from listed").fetchone()[0] > 0
    assert cur.execute("drop view listed").fetchone() == ("LISTED successfully dropped.",)
    assert cur.execute("show views like 'listed'").fetchall() == []
    with pytest.raises(DatabaseError) as err:
        cur.execute("select * from listed")
    assert err.value.errno == 2003


def test_create_table_as_select_has_the_columns_and_rows_of_its_query(cur):
    query = """select customer, count(*) as n, sum(amount) as total, 'x' as tag
                 from orders where id <= 3 group by customer"""
    cur.execute(f"create table summary as {query}")
    assert cur.fetchone() == ("Table SUMMARY successfully created.",)
    cur.execute(f"{query} order by customer")
    expected_columns, expected_rows = described(cur), cur.fetchall()
    cur.execute("select * from summary order by customer")
    # Every column of the table takes NULL, whatever the query says.
    assert described(cur) == [(*column[:-1], True) for column in expected_columns]
    assert cur.fetchall() == expected_rows == [("ann", 2, Decimal("13.75"), "x"), ("bob", 1, Decimal("7.00"), "x")]
    # Columns that come straight from a table keep their type, but not NOT NULL.
    cur.execute("create transient table copied as select * from orders where id < 3")
    cur.execute("select * from copied order by id")
    assert described(cur)[:3] == [
        ("ID", "FIXED", 38, 0, None, True),
        ("CUSTOMER", "TEXT", None, None, 10, True),
        ("AMOUNT", "FIXED", 10, 2, None, True),
    ]
    assert [r[0] for r in cur.fetchall()] == [1, 2]
    # It is a table like any other.
    cur.execute("insert into copied (id, customer) values (7, 'di')")
    assert cur.execute("select count(*) from copied").fetchone() == (3,)
    cur.execute("show tables like 'copied'")
    names = [d.name for d in cur.description]
    row = cur.fetchone()
    assert (row[names.index("kind")], row[names.index("rows")]) == ("TRANSIENT", 3)


def test_create_table_as_select_with_names_modes_binds_and_views(cur):
    cur.execute('create table renamed (a, "b") as select id, customer from orders where id = 1')
    assert cur.execute('select a, "b" from renamed').fetchall() == [(1, "ann")]
    with pytest.raises(DatabaseError) as err:
        cur.execute("create table renamed as select 1 as a")
    assert (err.value.errno, err.value.sqlstate) == (2002, "42710")
    cur.execute("create table if not exists renamed as select 1 as z")
    assert cur.fetchone() == ("RENAMED already exists, statement succeeded.",)
    assert cur.execute("select a from renamed").fetchall() == [(1,)]
    # A query may read the table it replaces.
    cur.execute("create or replace table renamed as select a + 1 as a, 'x' as c from renamed")
    assert cur.execute("select * from renamed").fetchall() == [(2, "x")]
    cur.execute("create view small as select id, amount from orders where id <= 3")
    cur.execute("create table from_view as select id, amount from small where id > %s", (1,))
    assert cur.execute("select * from from_view order by id").fetchall() == [
        (2, Decimal("7.00")),
        (3, Decimal("1.25")),
    ]
    cur.execute("create table nothing as select * from orders where false")
    assert cur.execute("select count(*) from nothing").fetchone() == (0,)


def test_a_create_table_as_select_that_fails_leaves_no_table(cur):
    for sql, errno in [
        ("create table bad as select * from nowhere", 2003),
        ("create table bad as select id, id from orders", 2025),
        ("create table bad (a) as select id, customer from orders", 2026),
        ("create table bad as select id + 1 from orders", 2022),
        ("create table bad as select customer::int as n from orders", 100038),
    ]:
        with pytest.raises(DatabaseError) as err:
            cur.execute(sql)
        assert err.value.errno == errno, sql
    with pytest.raises(DatabaseError) as err:
        cur.execute("select * from bad")
    assert err.value.errno == 2003
    cur.execute("create table kept as select 1 as a")
    with pytest.raises(DatabaseError):
        cur.execute("create or replace table kept as select customer::int as n from orders")
    assert cur.execute("select a from kept").fetchall() == [(1,)]


def test_create_table_like_copies_columns_defaults_and_nullability(cur):
    cur.execute("create table shaped like orders")
    assert cur.fetchone() == ("Table SHAPED successfully created.",)
    assert cur.execute("select count(*) from shaped").fetchone() == (0,)
    assert cur.execute("describe table shaped").fetchall() == cur.execute("describe table orders").fetchall()
    cur.execute("insert into shaped (id) values (5)")
    assert cur.execute("select id, amount, note from shaped").fetchall() == [(5, Decimal("0.00"), None)]
    with pytest.raises(DatabaseError) as err:
        cur.execute("insert into shaped (customer) values ('x')")
    assert err.value.errno == 100072
    with pytest.raises(DatabaseError) as err:
        cur.execute("create table shaped like orders")
    assert err.value.errno == 2002
    cur.execute("create or replace table shaped like py_views.public.customers")
    cur.execute("select * from shaped")
    assert [d.name for d in cur.description] == ["NAME", "CITY"]
    with pytest.raises(DatabaseError) as err:
        cur.execute("create table shaped2 like nowhere")
    assert (err.value.errno, err.value.sqlstate) == (2003, "42S02")


def test_a_clone_has_the_rows_and_changes_alone(cur):
    cur.execute("create or replace table origin (id int autoincrement order, note string)")
    cur.execute("insert into origin (note) values ('a'), ('b')")
    cur.execute("create or replace table copied clone origin")
    assert cur.fetchone() == ("Table COPIED successfully created.",)
    cur.execute("insert into copied (note) values ('c')")
    cur.execute("delete from origin")
    deleted = cur.sfqid
    cur.execute("select id, note from copied order by id")
    assert cur.fetchall() == [(1, "a"), (2, "b"), (3, "c")]
    cur.execute("create table travelled clone origin before (statement => %s)", (deleted,))
    cur.execute("select note from travelled order by id")
    assert cur.fetchall() == [("a",), ("b",)]
    with pytest.raises(DatabaseError) as err:
        cur.execute("create table travelled2 clone origin at (offset => -86400)")
    assert err.value.errno == 707


def test_a_cloned_schema_has_its_own_tables(cur):
    cur.execute("create or replace schema cloned_from")
    cur.execute("create table cloned_from.t (id int)")
    cur.execute("insert into cloned_from.t values (1)")
    cur.execute("create or replace schema cloned_to clone cloned_from")
    assert cur.fetchone() == ("Schema CLONED_TO successfully created.",)
    cur.execute("insert into cloned_to.t values (2)")
    cur.execute("select id from cloned_from.t")
    assert cur.fetchall() == [(1,)]
    cur.execute("use schema py_views.public")


def test_a_dropped_table_comes_back(cur):
    cur.execute("create or replace table kept (id int)")
    cur.execute("insert into kept values (1)")
    cur.execute("drop table kept")
    cur.execute("undrop table kept")
    assert cur.fetchone() == ("Table KEPT successfully restored.",)
    cur.execute("select id from kept")
    assert cur.fetchall() == [(1,)]
    cur.execute("create or replace schema passing")
    cur.execute("create table passing.t (id int)")
    cur.execute("drop schema passing")
    cur.execute("undrop schema passing")
    assert cur.fetchone() == ("Schema PASSING successfully restored.",)
    cur.execute("select count(*) from passing.t")
    assert cur.fetchall() == [(0,)]
    cur.execute("use schema py_views.public")
    with pytest.raises(DatabaseError) as err:
        cur.execute("undrop table never_there")
    assert (err.value.errno, err.value.sqlstate) == (90025, "02000")


def test_forms_that_are_not_supported_say_so(cur):
    for sql in [
        "create table typed (a int) default_ddl_collation = 'de' as select id from orders",
        "create table shaped3 (a int) like orders",
    ]:
        with pytest.raises(DatabaseError) as err:
            cur.execute(sql)
        assert "not supported by snowmock" in err.value.msg, sql


def test_a_recursive_view(cur):
    cur.execute("create recursive view counted (n) as (select 1 union all select n + 1 from counted where n < 3)")
    assert cur.execute("select n from counted order by n").fetchall() == [(1,), (2,), (3,)]


@pytest.fixture(scope="module")
def notes(cur):
    cur.execute("create table notes (id int, note string)")
    cur.execute(r"insert into notes values (1, 'room 12'), (2, 'a\\b'), (3, 'it''s')")
    return cur


def test_a_view_keeps_its_string_literals_as_written(notes):
    cur = notes
    cur.execute("create view quoted as select 'it''s' as a")
    assert cur.execute("select * from quoted").fetchall() == [("it's",)]
    assert cur.execute("select id from notes where note in (select a from quoted)").fetchall() == [(3,)]
    # Backslashes, doubled quotes, dollar quotes and comments mean in a view what they mean in a SELECT.
    for name, query in [
        ("digits", r"select id, regexp_replace(note, '\\d+', '') as n from notes order by id"),
        ("slashes", r"select replace(note, '\\', '/') as n, 'x''y\'z' as q, 'a\tb' as t from notes where id = 2"),
        ("dollars", "select $$it's \\d$$ as a, '--' as c /* 'x */ from notes where id = 1 -- 'end"),
    ]:
        expected = cur.execute(query).fetchall()
        cur.execute(f"create view {name} as {query}")
        assert cur.execute(f"select * from {name}").fetchall() == expected, name
    assert cur.execute("select n from digits where id = 1").fetchall() == [("room ",)]
    assert cur.execute("select * from slashes").fetchall() == [("a/b", "x'y'z", "a\tb")]
    assert cur.execute("select * from dollars").fetchall() == [("it's \\d", "--")]
    # What is inside a literal never becomes SQL.
    cur.execute("create view literal as select 'a'' , note from notes --' as x from customers")
    cur.execute("select * from literal")
    assert [d.name for d in cur.description] == ["X"]
    assert cur.fetchall() == [("a' , note from notes --",)] * 2


def test_create_table_as_select_with_parentheses_in_the_query(cur):
    # Only a list right after the table's name names the columns.
    for table, query, expected in [
        ("p_max", "select max(id) as m from orders where id <= 3", [(3,)]),
        ("p_upper", "select upper(customer) as c from orders where id = 2", [("BOB",)]),
        ("p_nested", "select (id) as b from orders where id = 1", [(1,)]),
        ("p_with", "with c (x) as (select 1) select x + 1 as y from c", [(2,)]),
    ]:
        cur.execute(f"create table {table} as {query}")
        assert cur.fetchone() == (f"Table {table.upper()} successfully created.",)
        assert cur.execute(f"select * from {table}").fetchall() == expected, table
    cur.execute("create table p_named (n) comment = 'how many' as select count(*) from customers")
    assert cur.execute("select n from p_named").fetchall() == [(2,)]
    cur.execute("create table p_clustered cluster by (a) as select 1 a")
    cur.execute("show tables like 'p_clustered'")
    columns = [d.name for d in cur.description]
    assert cur.fetchone()[columns.index("cluster_by")] == "LINEAR(a)"


def test_create_table_as_select_keeps_its_string_literals_as_written(notes):
    cur = notes
    cur.execute("create table s_quote (a) as select 'it''s'")
    assert cur.execute("select a from s_quote").fetchall() == [("it's",)]
    query = r"select replace(note, '\\', '/'), 'x\'y\\d' from notes where id = 2"
    expected = cur.execute(query).fetchall()
    cur.execute(f"create table s_slash (p, q) as {query}")
    assert cur.execute("select p, q from s_slash").fetchall() == expected == [("a/b", "x'y\\d")]


def test_describe_of_a_view(cur):
    """dbt describes a temporary view, as a table, to find a model's new columns."""
    cur.execute("create or replace table described (id int not null, name varchar(10))")
    cur.execute(
        "create or replace temporary view described__tmp "
        "(\"ID\" COMMENT $$the order's number$$, \"NAME\" COMMENT $$$$) as (select * from described)"
    )
    expected = [("ID", "NUMBER(38,0)", "N", "the order's number"), ("NAME", "VARCHAR(10)", "Y", "")]
    for kind in ("table", "view"):
        rows = cur.execute(f"describe {kind} described__tmp").fetchall()
        assert [(r[0], r[1], r[3], r[9]) for r in rows] == expected
        assert [c.name for c in cur.description][:4] == ["name", "type", "kind", "null?"]
    assert cur.execute("select count(*) from described__tmp").fetchall() == [(0,)]


def test_a_model_with_a_contract(cur):
    """dbt gives the columns of a model with a contract types and keys."""
    cur.execute("create or replace table raw_people (id int, name varchar)")
    cur.execute("insert into raw_people values (1, 'ann'), (2, null)")
    cur.execute(
        "create or replace transient table people (id integer not null, name varchar(10), primary key (id)) "
        "as (select id, name from (select id, name from raw_people) as model_subq)"
    )
    rows = cur.execute("describe table people").fetchall()
    assert [(r[0], r[1], r[3], r[5]) for r in rows] == [
        ("ID", "NUMBER(38,0)", "N", "Y"),
        ("NAME", "VARCHAR(10)", "Y", "N"),
    ]
    assert cur.execute("select * from people order by id").fetchall() == [(1, "ann"), (2, None)]
    with pytest.raises(DatabaseError) as err:
        cur.execute("create or replace table people (id int, name varchar not null) as select * from raw_people")
    assert (err.value.errno, err.value.sqlstate) == (100072, "22000")
    assert cur.execute("select count(*) from people").fetchone() == (2,)
