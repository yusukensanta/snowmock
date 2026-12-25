"""INFORMATION_SCHEMA views, read the way tools read them before anything else."""

import json
from datetime import datetime

import pytest
from snowflake.connector import DictCursor, ProgrammingError
from snowflake.connector.constants import FIELD_ID_TO_NAME


@pytest.fixture(scope="module")
def cur(connect):
    # The server is shared by every test module, so this one uses its own databases.
    with connect() as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_info_other")
        cur.execute("create table elsewhere (x boolean)")
        cur.execute("create or replace database py_info")
        cur.execute("create schema shop")
        cur.execute(
            "create table orders (id int not null, customer varchar(100) default 'nobody' comment 'who bought',"
            " amount number(12,2), placed timestamp_ntz)"
        )
        cur.execute("insert into orders (id, amount) values (1, 10.5), (2, 20), (3, null)")
        cur.execute("create transient table staging (payload varchar)")
        cur.execute('create table "Mixed Case" ("a b" float)')
        cur.execute("create view big_orders as select id from orders where amount > 15")
        yield cur
        cur.execute("drop database if exists py_info")
        cur.execute("drop database if exists py_info_other")


def test_tables_lists_tables_and_views_of_every_schema(cur):
    rows = cur.execute(
        "select table_catalog, table_schema, table_name, table_type, is_transient, row_count"
        " from information_schema.tables where table_schema != 'INFORMATION_SCHEMA' order by table_name"
    ).fetchall()
    assert rows == [
        ("PY_INFO", "SHOP", "BIG_ORDERS", "VIEW", None, None),
        ("PY_INFO", "SHOP", "Mixed Case", "BASE TABLE", "NO", 0),
        ("PY_INFO", "SHOP", "ORDERS", "BASE TABLE", "NO", 3),
        ("PY_INFO", "SHOP", "STAGING", "BASE TABLE", "YES", 0),
    ]
    assert [d.name for d in cur.description] == [
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "TABLE_TYPE",
        "IS_TRANSIENT",
        "ROW_COUNT",
    ]
    assert [FIELD_ID_TO_NAME[d.type_code] for d in cur.description] == ["TEXT"] * 5 + ["FIXED"]


def test_what_dbt_and_jdbc_ask_first(cur):
    cur.execute("create or replace transient table noted (id int not null) comment = 'about it'")
    objects = "show objects like 'NOTED' in schema py_info.shop"
    row = cur.execute(objects).fetchone()
    shown = dict(zip([d.name for d in cur.description], row))
    assert (shown["kind"], shown["comment"], shown["schema_name"]) == ("TABLE", "about it", "SHOP")
    terse = cur.execute("show terse objects in schema py_info.shop").fetchall()
    assert [d.name for d in cur.description] == ["created_on", "name", "kind", "database_name", "schema_name"]
    assert ("BIG_ORDERS", "VIEW") in [(row[1], row[2]) for row in terse]
    row = cur.execute("show columns in table noted").fetchone()
    shown = dict(zip([d.name for d in cur.description], row))
    assert json.loads(shown["data_type"]) == {"type": "FIXED", "precision": 38, "scale": 0, "nullable": False}
    assert shown["null?"] == "NOT_NULL"
    cur.execute("drop table noted")


def test_keys_as_bi_tools_find_joins(cur):
    cur.execute("create or replace table keyed (a int, b int, constraint keyed_pk primary key (b, a))")
    cur.execute(
        "create or replace table keyed_child (x int, y int, "
        "constraint child_fk foreign key (x, y) references keyed (b, a))"
    )
    cur.execute("show primary keys in table keyed")
    names = [d.name for d in cur.description]
    shown = [dict(zip(names, row)) for row in cur.fetchall()]
    assert [(k["column_name"], k["key_sequence"], k["constraint_name"]) for k in shown] == [
        ("B", 1, "KEYED_PK"),
        ("A", 2, "KEYED_PK"),
    ]
    cur.execute("show imported keys in table keyed_child")
    names = [d.name for d in cur.description]
    shown = [dict(zip(names, row)) for row in cur.fetchall()]
    assert [(k["pk_table_name"], k["pk_column_name"], k["fk_column_name"], k["pk_name"]) for k in shown] == [
        ("KEYED", "B", "X", "KEYED_PK"),
        ("KEYED", "A", "Y", "KEYED_PK"),
    ]
    rows = cur.execute(
        "select constraint_name, constraint_type from information_schema.table_constraints "
        "where table_name like 'KEYED%' order by 1"
    ).fetchall()
    assert rows == [("CHILD_FK", "FOREIGN KEY"), ("KEYED_PK", "PRIMARY KEY")]
    cur.execute("drop table keyed_child")
    cur.execute("drop table keyed")


def test_another_database_is_read_by_its_name(cur):
    rows = cur.execute(
        "select table_name from py_info_other.information_schema.tables where table_schema = 'PUBLIC'"
    ).fetchall()
    assert rows == [("ELSEWHERE",)]
    # Names are compared as they are stored: an unquoted name is upper case.
    assert cur.execute("select count(*) from information_schema.tables where table_name = 'orders'").fetchone() == (0,)


def test_columns_describes_each_column_like_dbt_reads_it(cur):
    rows = cur.execute(
        "select column_name, ordinal_position, data_type, is_nullable, column_default,"
        " character_maximum_length, numeric_precision, numeric_scale, comment, data_type_alias"
        " from information_schema.columns"
        " where table_schema ilike 'shop' and table_name ilike 'orders' order by ordinal_position"
    ).fetchall()
    assert rows == [
        ("ID", 1, "NUMBER", "NO", None, None, 38, 0, None, "INT"),
        ("CUSTOMER", 2, "TEXT", "YES", "'nobody'", 100, None, None, "who bought", "VARCHAR(100)"),
        ("AMOUNT", 3, "NUMBER", "YES", None, None, 12, 2, None, "NUMBER(12,2)"),
        ("PLACED", 4, "TIMESTAMP_NTZ", "YES", None, None, None, None, None, "TIMESTAMP_NTZ"),
    ]


def test_views_join_each_other_and_take_binds(cur):
    rows = cur.execute(
        "select t.table_name, count(c.column_name)"
        " from information_schema.tables t"
        " left join information_schema.columns c"
        "   on c.table_catalog = t.table_catalog and c.table_schema = t.table_schema and c.table_name = t.table_name"
        " where t.table_schema = %s group by t.table_name order by 2 desc, 1",
        ("SHOP",),
    ).fetchall()
    assert rows == [("ORDERS", 4), ("Mixed Case", 1), ("STAGING", 1), ("BIG_ORDERS", 0)]


def test_schemata_and_views(cur):
    rows = cur.execute("select catalog_name, schema_name, is_transient from information_schema.schemata order by 2").fetchall()
    assert rows == [
        ("PY_INFO", "INFORMATION_SCHEMA", "NO"),
        ("PY_INFO", "PUBLIC", "NO"),
        ("PY_INFO", "SHOP", "NO"),
    ]
    rows = cur.execute(
        "select table_schema, table_name, is_secure, view_definition from information_schema.views"
        " where table_schema != 'INFORMATION_SCHEMA'"
    ).fetchall()
    assert rows == [
        ("SHOP", "BIG_ORDERS", "NO", "create view big_orders as select id from orders where amount > 15")
    ]
    # The schema's own views are listed, as on Snowflake.
    own = "select count(*) from information_schema.{} where table_schema = 'INFORMATION_SCHEMA' and table_name = 'TABLES'"
    assert cur.execute(own.format("tables")).fetchone() == (1,)
    assert cur.execute(own.format("views")).fetchone() == (1,)
    assert cur.execute(own.format("columns")).fetchone() == (33,)


def test_select_star_has_snowflakes_columns_and_a_timestamp(cur):
    with cur.connection.cursor(DictCursor) as dict_cur:
        row = dict_cur.execute("select * from information_schema.tables where table_name = 'ORDERS'").fetchone()
        names = [d.name for d in dict_cur.description]
    assert names[:5] == ["TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "TABLE_OWNER", "TABLE_TYPE"]
    assert names[-1] == "IS_CLUSTER_BY_AUTO" and len(names) == 33
    assert isinstance(row["CREATED"], datetime) and row["CREATED"].tzinfo is not None
    assert row["LAST_ALTERED"] >= row["CREATED"] and row["IS_TEMPORARY"] == "NO" and row["BYTES"] > 0


def test_the_schema_can_be_in_use(cur):
    cur.execute("use schema py_info.information_schema")
    try:
        assert cur.execute("select current_schema()").fetchone() == ("INFORMATION_SCHEMA",)
        assert cur.execute("select count(*) from tables where table_schema = 'SHOP'").fetchone() == (4,)
    finally:
        cur.execute("use schema py_info.shop")


def test_databases_sequences_stages_file_formats_and_functions(cur):
    cur.execute("create sequence order_ids start 100 increment 10")
    cur.execute("select order_ids.nextval")
    cur.execute("create stage landing comment = 'raw files'")
    cur.execute("create file format pipes type = csv field_delimiter = '|' skip_header = 1")
    cur.execute("create function add_one(x number) returns number as 'x + 1'")
    assert cur.execute(
        'select sequence_name, start_value, next_value, "INCREMENT", ordered from information_schema.sequences'
    ).fetchall() == [("ORDER_IDS", "100", "1100", "10", "NO")]
    assert cur.execute("select stage_name, stage_type, comment from information_schema.stages").fetchall() == [
        ("LANDING", "Internal Named", "raw files")
    ]
    assert cur.execute(
        "select file_format_name, file_format_type, field_delimiter, skip_header from information_schema.file_formats"
    ).fetchall() == [("PIPES", "CSV", "|", 1)]
    assert cur.execute(
        "select function_name, argument_signature, is_secure from information_schema.functions"
    ).fetchall() == [("ADD_ONE", "(X NUMBER)", "NO")]
    names = [row[0] for row in cur.execute("select database_name from information_schema.databases").fetchall()]
    assert {"PY_INFO", "PY_INFO_OTHER"} <= set(names)


def test_what_snowmock_does_not_answer_fails(cur):
    with pytest.raises(ProgrammingError) as planned:
        cur.execute("select * from information_schema.pipes")
    assert "INFORMATION_SCHEMA.PIPES is not supported by snowmock yet" in planned.value.msg
    with pytest.raises(ProgrammingError) as missing:
        cur.execute("select * from information_schema.no_such_view")
    assert missing.value.errno == 2003 and missing.value.sqlstate == "42S02"
    with pytest.raises(ProgrammingError) as read_only:
        cur.execute("insert into information_schema.tables (table_name) values ('X')")
    assert read_only.value.errno == 3001 and read_only.value.sqlstate == "42501"
