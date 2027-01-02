"""Table data: INSERT writes micro-partitions; SELECT reads them through the engine."""

from datetime import date, datetime
from decimal import Decimal

import pytest
from snowflake.connector import DatabaseError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def cur(connect):
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_data")
        cur.execute(
            """create table orders (
                 id int not null,
                 price number(10,2),
                 ratio float,
                 note varchar(20),
                 paid boolean,
                 day date,
                 placed_at timestamp_ntz,
                 status string default 'new')"""
        )
        cur.execute(
            """insert into orders (id, price, ratio, note, paid, day, placed_at) values
                 (1, 12.50, 0.25, 'first', true, '2024-02-29', '2024-02-29 13:45:01.123'),
                 (2, null, null, null, null, null, null),
                 (3, 7, 1.5, 'third', false, '2024-01-01', '2024-01-01 00:00:00')"""
        )
        assert cur.rowcount == 3
        yield cur
        cur.execute("drop database if exists py_data")


def test_reads_rows_back_with_python_types(cur):
    rows = cur.execute("select * from orders order by id").fetchall()
    assert [r[0] for r in rows] == [1, 2, 3]
    assert rows[0] == (
        1,
        Decimal("12.50"),
        0.25,
        "first",
        True,
        date(2024, 2, 29),
        datetime(2024, 2, 29, 13, 45, 1, 123000),
        "new",
    )
    assert rows[1] == (2, None, None, None, None, None, None, "new")
    types = {d.name: FIELD_ID_TO_NAME[d.type_code] for d in cur.description}
    assert types == {
        "ID": "FIXED",
        "PRICE": "FIXED",
        "RATIO": "REAL",
        "NOTE": "TEXT",
        "PAID": "BOOLEAN",
        "DAY": "DATE",
        "PLACED_AT": "TIMESTAMP_NTZ",
        "STATUS": "TEXT",
    }


def test_filters_aggregates_and_copies_with_insert_select(cur):
    assert cur.execute("select count(*), sum(price) from orders where paid is not null").fetchone() == (
        2,
        Decimal("19.50"),
    )
    cur.execute("create table archive (id int, note varchar(20))")
    cur.execute("insert into archive select id, note from orders where id > 1")
    assert cur.rowcount == 2
    assert cur.execute("select id, note from archive order by id").fetchall() == [(2, None), (3, "third")]


def test_results_may_repeat_a_column_name(cur):
    # Recorded on Snowflake (#139): repeated names come back as written.
    cur.execute("select id, id, note, note, 7, 7 from orders where id = 1")
    assert [d.name for d in cur.description] == ["ID", "ID", "NOTE", "NOTE", "7", "7"]
    assert [d.internal_size for d in cur.description][2:4] == [20, 20]
    assert cur.fetchall() == [(1, 1, "first", "first", 7, 7)]
    cur.execute("create table pairs (a int, b int)")
    cur.execute("insert into pairs select id, id from orders where id = 1")
    assert cur.execute("select * from (select a, a from pairs)").fetchall() == [(1, 1)]
    assert [d.name for d in cur.description] == ["A", "A"]


def test_wildcards_may_repeat_names_but_naming_a_repeat_is_ambiguous(cur):
    # Recorded on Snowflake (#142).
    cur.execute("create table pairs2 (a int, b varchar(5))")
    cur.execute("insert into pairs2 values (1, 'x')")
    cur.execute("select *, a from pairs2")
    assert [d.name for d in cur.description] == ["A", "B", "A"]
    assert cur.fetchall() == [(1, "x", 1)]
    cur.execute("select t.*, t.* from pairs2 t")
    assert [d.name for d in cur.description] == ["A", "B", "A", "B"]
    assert cur.fetchall() == [(1, "x", 1, "x")]
    assert cur.execute("select * from (select *, a from pairs2)").fetchall() == [(1, "x", 1)]
    for sql in [
        "select a from (select 1 as a, 2 as a)",
        "select a from (select *, a from pairs2)",
        "with c as (select 1 as a, 2 as a) select a from c",
        "select 1 as a, 2 as a order by a",
    ]:
        with pytest.raises(DatabaseError) as err:
            cur.execute(sql)
        assert err.value.errno == 2028, sql
        assert err.value.sqlstate == "42601", sql
    assert cur.execute("select 1 as a, 2 as a order by 1").fetchall() == [(1, 2)]
    # Over a subquery or CTE, GROUP BY and a subquery of the outer query
    # (recorded on Snowflake, #236).
    for sql, names, rows in [
        ("select *, a from (select 1 a)", ["A", "A"], [(1, 1)]),
        ("select d.*, a from (select 1 a) d", ["A", "A"], [(1, 1)]),
        ("with c as (select 1 a, 2 b) select b, *, a from c", ["B", "A", "B", "A"], [(2, 1, 2, 1)]),
        ("select * from (select *, a from (select 1 a))", ["A", "A"], [(1, 1)]),
        ("select 1 as a, 2 as a from (select 5 a) group by a", ["A", "A"], [(1, 2)]),
        ("select 1 as a, 2 as a group by 1", ["A", "A"], [(1, 2)]),
        ("select (select a from (select 9 a)) from (select 1 a, 2 a) x", None, [(9,)]),
        ("select (select 5 a order by a) from (select 1 a, 2 a)", None, [(5,)]),
        ("select 1 group by 1", ["1"], [(1,)]),
    ]:
        cur.execute(sql)
        if names:
            assert [d.name for d in cur.description] == names, sql
        if rows is not None:
            assert cur.fetchall() == rows, sql
    cur.execute("select current_user() group by 1")
    assert len(cur.fetchall()) == 1
    for sql in [
        "select a from (select *, a from (select 1 a))",
        "with c as (select 1 a) select a from (select *, a from c)",
        "select 1 as a, 2 as a group by a",
        "select a as x, b as x from pairs2 group by x",
        "select (select a) from (select 1 a, 2 a)",
        "select (select x.a) from (select 1 a, 2 a) x",
        "select (select 1 where a = 1) from (select 1 a, 2 a)",
    ]:
        with pytest.raises(DatabaseError) as err:
            cur.execute(sql)
        assert err.value.errno == 2028, sql
    # A CTE's column list renames what it repeats; a derived table's doesn't.
    assert cur.execute("with c(b, a) as (select 1 as a, 2 as a) select a from c").fetchall() == [(2,)]
    with pytest.raises(DatabaseError) as err:
        cur.execute("select a from (select 1 as a, 2 as a) d(b, a)")
    assert err.value.errno == 2028


def test_computed_columns_are_named_from_the_text(cur, connect):
    # Recorded on Snowflake (#149): an unaliased computed item is named after
    # its text as written, upper-cased; a column in parentheses keeps its name.
    cur.execute("select id+1, (id), price * 2 /* x */, note||'é', 1+1 , id::number(10,2) from orders where id = 1")
    assert [d.name for d in cur.description] == ["ID+1", "ID", "PRICE * 2", "NOTE||'É'", "1+1", "ID::NUMBER(10,2)"]
    assert cur.execute("select note  ||  'x' from orders where id = 1").fetchone() == ("firstx",)
    assert [d.name for d in cur.describe("select id+1 from orders")] == ["ID+1"]
    # CRLF line breaks inside an item stay in the name; 'ß' upper-cases to 'SS'.
    assert [d.name for d in cur.describe("select\r\n 'é',\r\n 1+\r\n 2, 'straße'")] == ["'É'", "1+\r\n 2", "'STRASSE'"]
    with connect(paramstyle="qmark", database="py_data", schema="public") as conn:
        bound = conn.cursor().execute("select id+? from orders where id = 1", (2,))
        assert [d.name for d in bound.description] == ["ID+?"]
        assert bound.fetchall() == [(3,)]


def test_qualified_wildcards_and_exclude(cur):
    # Recorded on Snowflake (#143): the qualifier and EXCLUDE names follow the
    # identifier rules like any other name.
    cur.execute("select o.* exclude (price, ratio, paid, day, placed_at, status) from orders o where id = 1")
    assert [d.name for d in cur.description] == ["ID", "NOTE"]
    assert cur.fetchall() == [(1, "first")]
    cur.execute("select orders.* exclude (price, ratio, paid, day, placed_at, status) from orders where id = 1")
    assert cur.fetchall() == [(1, "first")]
    cur.execute("select x.* from (select id from orders where id = 1) x")
    assert cur.fetchall() == [(1,)]


@pytest.mark.parametrize(
    ("sql", "errno"),
    [
        ("insert into orders (price) values (1)", 100072),  # NOT NULL column omitted
        ("insert into orders (id, note) values (9, 'this note is far too long')", 100078),
        ("insert into orders (id) values ('abc')", 100038),
        ("select * from nope", 2003),
        ("select nope from orders", 904),
    ],
)
def test_reports_snowflakes_errors_for_bad_data(cur, sql, errno):
    # The connector picks the subclass from the SQLSTATE (22000 is an
    # IntegrityError, 42S02 a ProgrammingError); all are DatabaseErrors.
    with pytest.raises(DatabaseError) as err:
        cur.execute(sql)
    assert err.value.errno == errno


@pytest.mark.parametrize(
    ("sql", "nullable"),
    [
        # Recorded on a real account (#109): `id` is NOT NULL, `price` is not.
        ("select id, price from orders", [False, True]),
        ("select id + 1, price + 1, id / 2, coalesce(price, 0) from orders", [False, True, False, False]),
        ("select 1, 'x', null, id = 1 from orders", [False, False, True, True]),
        ("select count(*), sum(id), max(id) from orders", [False, True, True]),
        ("select case when id > 0 then 1 end, case when id > 0 then 1 else 2 end from orders", [True, False]),
        ("select x.id, y.id from orders x left join orders y on x.id = y.id", [False, True]),
        ("select id from orders union all select price from orders", [True]),
    ],
)
def test_result_nullability_follows_not_null_columns(cur, sql, nullable):
    assert [d.is_nullable for d in cur.execute(sql).description] == nullable
    assert [d.is_nullable for d in cur.describe(sql)] == nullable


def test_added_columns_fill_existing_rows(cur):
    # Recorded on Snowflake (#153).
    cur.execute("create table widen (a int)")
    cur.execute("insert into widen values (1)")
    cur.execute("alter table widen add column b int")
    cur.execute("alter table widen add column c number(10,1) default 1.5")
    cur.execute("alter table widen add column z varchar(3) default 'x'")
    cur.execute("alter table widen drop column z")
    cur.execute("alter table widen add column z varchar(3)")
    cur.execute("insert into widen (a, z) values (2, 'new')")
    assert cur.execute("select a, b, c, z from widen order by a").fetchall() == [
        (1, None, Decimal("1.5"), None),
        (2, None, Decimal("1.5"), "new"),
    ]
    with pytest.raises(DatabaseError) as e:
        cur.execute("alter table widen add column d int not null")
    assert (e.value.errno, e.value.sqlstate) == (2200, "22023")
    with pytest.raises(DatabaseError) as e:
        cur.execute("alter table widen add column d int default 1+1")
    assert (e.value.errno, e.value.sqlstate) == (2263, "22000")


def test_casts_round_and_type_as_snowflake_does(cur):
    # Recorded on Snowflake (#109).
    cur.execute(
        "select 1.5::int, -2.5::int, -2.50::number(10,2), '12.345'::number(5,2), "
        "try_cast('abc' as int), '1.1'::float, substr('abcd', 2::int)"
    )
    assert cur.fetchone() == (2, -3, Decimal("-2.50"), Decimal("12.35"), None, 1.1, "bcd")
    meta = [(c.precision, c.scale) for c in cur.description[:4]]
    assert meta == [(38, 0), (38, 0), (10, 2), (5, 2)]


@pytest.mark.parametrize(
    ("sql", "errno", "sqlstate"),
    [
        ("select 'abc'::number", 100038, "22018"),
        ("select 'x'::boolean", 100037, "22018"),
        ("select 'nope'::date", 100040, "22007"),
        ("select 'nope'::time", 100108, "22007"),
        ("select 'nope'::timestamp", 100035, "22007"),
        ("select '123456'::number(3,0)", 100039, "22003"),
        ("select 123456::number(3,0)", 100046, "22003"),
    ],
)
def test_failed_casts_report_snowflakes_codes(cur, sql, errno, sqlstate):
    with pytest.raises(DatabaseError) as e:
        cur.execute(sql)
    assert (e.value.errno, e.value.sqlstate) == (errno, sqlstate)


def test_arithmetic_types_and_rounds_as_snowflake_does(cur):
    # Recorded on Snowflake (#109).
    cur.execute("select 1 + 1, 1.50 + 1, 2 * 3.5, 10 / 4, 2 / 3 * 3, -7 % 3, 0.5, 1.5::float + 1")
    assert cur.fetchone() == (
        2,
        Decimal("2.5"),
        Decimal("7.0"),
        Decimal("2.500000"),
        Decimal("2.000001"),
        -1,
        Decimal("0.5"),
        2.5,
    )
    meta = [(c.precision, c.scale) for c in cur.description[:7]]
    assert meta == [(2, 0), (4, 1), (3, 1), (8, 6), (8, 6), (2, 0), (2, 1)]
    for sql, errno, sqlstate in [
        ("select 1 / 0", 100051, "22012"),
        ("select 99999999999999999999999999999999999999 * 10", 100046, "22003"),
    ]:
        with pytest.raises(DatabaseError) as e:
            cur.execute(sql)
        assert (e.value.errno, e.value.sqlstate) == (errno, sqlstate)


def test_string_columns_in_arithmetic_and_under_minus(cur):
    # Recorded on a Snowflake table column (#257, #268): a string column beside
    # a number is NUMBER(18,5), beside a string a FLOAT; unary minus is a FLOAT.
    cur.execute("create or replace temporary table sc (s varchar, t varchar)")
    cur.execute("insert into sc values ('1.5', '4')")
    cur.execute("select s + 1, s / 2, s * t, -s, abs(s) from sc")
    assert cur.fetchone() == (Decimal("2.50000"), Decimal("0.75000000000"), 6.0, -1.5, 1.5)
    assert [c.name for c in cur.description] == ["S + 1", "S / 2", "S * T", "-S", "ABS(S)"]
    assert [(c.precision, c.scale) for c in cur.description[:2]] == [(19, 5), (24, 11)]
    cur.execute("insert into sc values ('abc', '1')")
    with pytest.raises(DatabaseError) as e:
        cur.execute("select s + 1 from sc")
    assert (e.value.errno, e.value.sqlstate) == (100038, "22018")


def test_string_and_binary_casts_keep_their_length(cur):
    # Recorded on Snowflake (#109).
    cur.execute("select 'ab'::varchar(10), 'ab'::varchar, x'4142'::binary(5), '4142'::binary")
    assert [c.internal_size for c in cur.description] == [10, 134217728, 5, 67108864]
    assert cur.fetchone() == ("ab", "ab", b"AB", b"AB")
    assert cur.execute("select try_cast('abcdef' as varchar(3))").fetchone() == (None,)
    for sql, errno in [
        ("select 'abcdef'::varchar(3)", 100078),
        ("select x'41424344'::binary(2)", 100145),
        ("select 'abc'::binary", 100115),
    ]:
        with pytest.raises(DatabaseError) as e:
            cur.execute(sql)
        assert (e.value.errno, e.value.sqlstate) == (errno, "22000")


def test_literals_in_table_queries_have_their_lengths(cur):
    # Recorded on Snowflake (#109).
    cur.execute(
        "select 'abc', x'4142', null, time '03:04:05', placed_at from orders where id = 1"
    )
    assert [c.internal_size for c in cur.description[:3]] == [3, 2, 0]
    assert [(c.precision, c.scale) for c in cur.description[3:]] == [(0, 9), (0, 9)]
    assert cur.fetchone()[:3] == ("abc", b"AB", None)


def test_recursive_ctes_widen_numbers(cur):
    # Recorded on Snowflake (#163).
    cur.execute(
        "with recursive r as (select 1 n union all select n + 1 from r where n < 3) "
        "select n from r order by n"
    )
    assert [(c.precision, c.scale) for c in cur.description] == [(38, 0)]
    assert cur.fetchall() == [(1,), (2,), (3,)]


def test_iff_types_and_evaluates_as_snowflake_does(cur):
    # Recorded on Snowflake (#150).
    cur.execute(
        "select iff(id > 1, 1, 1.5), iff(paid, 'yes', 'no'), iff(id = 2, null, 10 / id), "
        "iff(id > 0, 'a', 'bcd') from orders order by id"
    )
    assert [(c.precision, c.scale) for c in cur.description[:1]] == [(2, 1)]
    assert [c.is_nullable for c in cur.description] == [False, False, True, False]
    assert cur.description[3].internal_size == 3
    assert cur.fetchall() == [
        (Decimal("1.5"), "yes", Decimal("10.000000"), "a"),
        (Decimal("1.0"), "no", None, "a"),
        (Decimal("1.0"), "no", Decimal("3.333333"), "a"),
    ]
    for sql, errno, sqlstate in [
        ("select iff(id, 1, 2) from orders", 1044, "42P13"),
        ("select iff(true, 1)", 938, "22023"),
        ("select iff(true, 1, 2, 3)", 939, "22023"),
    ]:
        with pytest.raises(DatabaseError) as e:
            cur.execute(sql)
        assert (e.value.errno, e.value.sqlstate) == (errno, sqlstate)


def test_join_using_reads_unquoted_names_in_upper_case(cur):
    t = "(select column1 id, column2 k from values (1, 'a'), (2, 'b'), (3, 'c')) t"
    u = "(select column1 id, column2 v from values (1, 10), (3, 30), (4, 40)) u"
    w = "(select column1 id, column2 w from values (3, 300)) w"
    for sql, want in [
        (f"select id, k, v from {t} join {u} using (id) order by id", [(1, "a", 10), (3, "c", 30)]),
        (f"select id, v from {t} left join {u} using (Id) order by id", [(1, 10), (2, None), (3, 30)]),
        (f"select * from {t} join {u} using (id) join {w} using (id)", [(3, "c", 30, 300)]),
        (f"select k from {t} join ({u} join {w} using (id)) on t.id = u.id", [("c",)]),
        (f"select id from {t} where exists (select 1 from {u} join {w} using (id) where u.id = t.id)", [(3,)]),
        ('select "x" from (select 1 "x") a join (select 1 "x") b using ("x")', [(1,)]),
    ]:
        assert cur.execute(sql).fetchall() == want, sql


def test_using_and_natural_joins_merge_the_key(cur):
    # Recorded on Snowflake 2026-12-24 (#350), with the same rows in CTEs.
    ctes = """with a1 as (select column1 id, column2 x from values (1, 11), (2, 12)),
        z1 as (select column1 id, column2 y from values (1, 21), (3, 23)),
        k1 as (select column1 id, column2 k from values (1, 2)),
        m1 as (select column1 id, column2 k, column3 x from values (1, 2, 3)),
        none as (select column1 q from values (1) where false),
        o1 as (select column1 id from values (5)),
        o2 as (select column1 id from values (-9), (1)) """
    left = (["ID", "Y", "X"], [(1, 21, 11), (3, 23, None)])
    for sql, names, rows in [
        ("select * from z1 left join a1 using (id) order by y", *left),
        ("select * from z1 natural left join a1 order by y", *left),
        (
            "select * from z1 full join a1 using (id) order by y, x",
            ["ID", "Y", "X"],
            [(1, 21, 11), (3, 23, None), (2, None, 12)],
        ),
        ("select id from a1 right join z1 using (id) order by y", ["ID"], [(1,), (3,)]),
        ("select id from a1 full join z1 using (id) order by y", ["ID"], [(1,), (3,), (2,)]),
        ("select * from k1 join m1 using (k, id)", ["K", "ID", "X"], [(2, 1, 3)]),
        ("select id from a1 join z1 using (id) where id = 1", ["ID"], [(1,)]),
        ("select * exclude (id) from a1 join z1 using (id)", ["X", "Y"], [(11, 21)]),
        ("select x from a1 where id in (select id from z1 join z1 zz using (id))", ["X"], [(11,)]),
        (
            "select * from a1 full join z1 using (id) full join m1 using (id) order by id",
            ["ID", "X", "Y", "K", "X"],
            [(1, 11, 21, 2, 3), (2, 12, None, None, None), (3, None, 23, None, None)],
        ),
        (
            "select id, a1.id, z1.id from a1 full join z1 using (id) order by y",
            ["ID", "ID", "ID"],
            [(1, 1, 1), (3, None, 3), (2, 2, None)],
        ),
        (
            "select id, count(*) from a1 full join z1 using (id) group by id order by id",
            ["ID", "COUNT(*)"],
            [(1, 1), (2, 1), (3, 1)],
        ),
        ("select id from a1 full join z1 using (id) where id = 3", ["ID"], [(3,)]),
        ("select a1.*, z1.* from a1 join z1 using (id)", ["ID", "X", "ID", "Y"], [(1, 11, 1, 21)]),
        ("select * from a1 join z1 using (a1.id)", ["ID", "X", "Y"], [(1, 11, 21)]),
        ("select * from a1 join z1 using (zz.id)", ["ID", "X", "Y"], [(1, 11, 21)]),
        ("select * from m1 natural join k1", ["ID", "K", "X"], [(1, 2, 3)]),
        ("select * from k1 natural join m1", ["ID", "K", "X"], [(1, 2, 3)]),
        # Without a common column the outer side keeps its rows.
        ("select id, q from a1 natural left join none order by id", ["ID", "Q"], [(1, None), (2, None)]),
        ("select id, q from none natural right join a1 order by id", ["ID", "Q"], [(1, None), (2, None)]),
        ("select id, q from a1 natural full join none order by id", ["ID", "Q"], [(1, None), (2, None)]),
        # ORDER BY can read a table's own column beside the key.
        (
            "select id, y from a1 full join z1 using (id) order by a1.id nulls last",
            ["ID", "Y"],
            [(1, 21), (2, None), (3, 23)],
        ),
        (
            "select id from a1 full join z1 using (id) order by abs(z1.id) desc nulls last, id",
            ["ID"],
            [(3,), (1,), (2,)],
        ),
        (
            "select id from a1 full join z1 using (id) group by id, a1.id order by a1.id nulls last, id",
            ["ID"],
            [(1,), (2,), (3,)],
        ),
        (
            "select * from (select * from a1 full join z1 using (id) "
            "order by z1.id desc nulls last limit 1) q",
            ["ID", "X", "Y"],
            [(3, None, 23)],
        ),
        # A LIMIT outside the parentheses takes the first rows of the order inside.
        ("(select id from a1 right join z1 using (id) order by z1.id desc) limit 1", ["ID"], [(3,)]),
        ("(select id from a1 full join z1 using (id) order by a1.id desc nulls last) limit 1", ["ID"], [(2,)]),
        (
            "((select id, x from a1 left join z1 using (id) order by z1.id nulls first)) limit 1",
            ["ID", "X"],
            [(2, 12)],
        ),
        (
            "select * from ((select id from a1 full join z1 using (id) order by z1.id desc nulls last) limit 1) q",
            ["ID"],
            [(3,)],
        ),
        (
            "((select id from a1 full join z1 using (id) order by z1.id desc nulls last) limit 1) order by id",
            ["ID"],
            [(3,)],
        ),
        # Beside a wildcard that repeats a name.
        (
            "(select id, x, id as j, y from a1 full join z1 using (id) order by z1.id, x limit 3) "
            "intersect select * from a1 join z1 on a1.id = z1.id order by x",
            ["ID", "X", "J", "Y"],
            [(1, 11, 1, 21)],
        ),
        (
            "select * from a1 join z1 on a1.id = z1.id "
            "except (select id, x, id as j, y from a1 full join z1 using (id) order by z1.id desc nulls last limit 1) order by x",
            ["ID", "X", "ID", "Y"],
            [(1, 11, 1, 21)],
        ),
        # A subquery whose wildcard repeats a name.
        (
            "select * from (select * from a1 join z1 on a1.id = z1.id) q natural join (select 7 as o)",
            ["ID", "X", "ID", "Y", "O"],
            [(1, 11, 1, 21, 7)],
        ),
        # Inside an expression too, ORDER BY reads the output column.
        ("select o1.id from o1 full join o2 using (id) order by abs(id)", ["ID"], [(5,), (None,), (None,)]),
        (
            "select * from (select * from (select id, x from a1)) q natural join z1",
            ["ID", "X", "Y"],
            [(1, 11, 21)],
        ),
    ]:
        cur.execute(ctes + sql)
        assert ([c.name for c in cur.description], cur.fetchall()) == (names, rows), sql
    for sql, errno, sqlstate, message in [
        ("select * from a1 join z1 using (nope)", 2004, "42601", "Invalid identifier NOPE"),
        ("select * from a1 join z1 using (id, id)", 2025, "42S21", "duplicate column name 'ID'"),
        ("select * from a1 a join a1 a using (id)", 2027, "42601", "duplicate alias 'A'"),
        ("select * from a1 a join z1 a using (id)", 2027, "42601", "duplicate alias 'A'"),
        (
            "select q.id from (a1 join z1 using (id)) q",
            989,
            "42601",
            "[TOK_JOIN] is not a valid FROM item",
        ),
        ("select * exclude (nope) from a1 join z1 using (id)", 1431, "42601", "column 'NOPE' does not exist"),
        (
            "select * from a1 join z1 on a1.id = z1.id join k1 using (id)",
            2028,
            "42601",
            "ambiguous column name 'ID'",
        ),
        (
            "select * exclude (x) from a1 join m1 using (id)",
            2028,
            "42601",
            "ambiguous column name 'X'",
        ),
    ]:
        with pytest.raises(DatabaseError) as e:
            cur.execute(ctes + sql)
        assert (e.value.errno, e.value.sqlstate) == (errno, sqlstate), sql
        assert message in e.value.msg, sql


@pytest.mark.parametrize(
    ("sql", "errno", "message"),
    [
        # Snowflake's own error for it, recorded in #354.
        ("select id from orders for update", 2, "Unsupported feature 'FOR UPDATE clause'."),
        # snowmock's code isn't a number, which the connector shows as 000013.
        ("select count(*) from orders changes(information => default) at(offset => -1)", 13, "CHANGES"),
        ("select id from orders start with id = 1 connect by id = prior id union all select 1", 13, "CONNECT BY"),
    ],
)
def test_refuses_clauses_that_it_does_not_apply(cur, sql, errno, message):
    # Each of these returned the whole current table before (#354).
    with pytest.raises(DatabaseError) as err:
        cur.execute(sql)
    assert err.value.errno == errno, sql
    assert err.value.sqlstate == "0A000", sql
    assert message in err.value.msg, sql


def test_an_old_version_is_read_by_the_id_of_a_statement(cur):
    cur.execute("create or replace table travels (id int)")
    cur.execute("insert into travels values (1), (2)")
    first = cur.sfqid
    cur.execute("delete from travels where id = 1")
    deleted = cur.sfqid
    for clause in (f"at(statement => '{first}')", f"before(statement => '{deleted}')"):
        cur.execute(f"select id from travels {clause} order by id")
        assert cur.fetchall() == [(1,), (2,)], clause
    cur.execute("insert into travels select id from travels before(statement => %s) where id = 1", (deleted,))
    cur.execute("select id from travels order by id")
    assert cur.fetchall() == [(1,), (2,)]
    for clause, errno, sqlstate in [
        ("before(statement => '01b1c1c1-0000-0000-0000-000000000000')", 709, "02000"),
        ("at(offset => -86400)", 707, "02000"),
    ]:
        with pytest.raises(DatabaseError) as err:
            cur.execute(f"select count(*) from travels {clause}")
        assert (err.value.errno, err.value.sqlstate) == (errno, sqlstate), clause
