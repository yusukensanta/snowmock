"""The REST API of databases, schemas, tables, views, stages, warehouses, tasks, functions and procedures through `snowflake.core`, the official Python client."""

from datetime import timedelta

import pytest
from snowflake.core import CreateMode, Root
from snowflake.core.database import Database
from snowflake.core.exceptions import APIError, ConflictError, NotFoundError
from snowflake.core.schema import Schema
from snowflake.core.stage import Stage
from snowflake.core.table import PrimaryKey, Table, TableColumn
from snowflake.core.task import Cron, Task
from snowflake.core.view import View, ViewColumn
from snowflake.core.warehouse import Warehouse


@pytest.fixture
def databases(conn, monkeypatch):
    # `snowflake.core` uses a proxy from the environment even for this machine.
    for name in ("HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"):
        monkeypatch.delenv(name, raising=False)
    databases = Root(conn).databases
    yield databases
    for database in databases.iter(like="rest%"):
        databases[database.name].drop()


def names(listed):
    return [database.name for database in listed]


def test_create_read_and_drop(databases):
    databases.create(Database(name="rest_a", comment="it's"))
    databases.create(Database(name="rest_b", kind="TRANSIENT"))

    fetched = databases["rest_a"].fetch()
    assert (fetched.name, fetched.kind, fetched.comment) == ("REST_A", "PERMANENT", "it's")
    assert fetched.data_retention_time_in_days == 1 and fetched.created_on is not None
    assert names(databases.iter(like="rest_%")) == ["REST_A", "REST_B"]
    assert databases["rest_b"].fetch().kind == "TRANSIENT"

    databases["rest_a"].drop()
    assert names(databases.iter(like="rest_%")) == ["REST_B"]


def test_the_listing_takes_the_parameters_of_show(databases):
    for name in ("rest_a", "rest_b", "rest_c"):
        databases.create(Database(name=name))
    assert names(databases.iter(starts_with="REST_", limit=2)) == ["REST_A", "REST_B"]
    assert names(databases.iter(like="rest_%", limit=2, from_name="REST_A")) == ["REST_B", "REST_C"]


def test_a_quoted_name(databases):
    databases.create(Database(name='"rest mixed"'))
    # The answer has the quotes, as Snowflake's has.
    assert databases['"rest mixed"'].fetch().name == '"rest mixed"'
    databases['"rest mixed"'].drop()


def test_what_is_there_or_missing(databases):
    databases.create(Database(name="rest_a"))
    with pytest.raises(ConflictError):
        databases.create(Database(name="rest_a"))
    databases.create(Database(name="rest_a"), mode=CreateMode.if_not_exists)
    with pytest.raises(NotFoundError):
        databases["rest_none"].fetch()
    with pytest.raises(NotFoundError):
        databases["rest_none"].drop()
    databases["rest_none"].drop(if_exists=True)


def test_schemas(databases):
    databases.create(Database(name="rest_s"))
    schemas = databases["rest_s"].schemas
    schemas.create(Schema(name="a", comment="it's"))
    schemas.create(Schema(name="b", kind="TRANSIENT"))

    fetched = schemas["a"].fetch()
    assert (fetched.name, fetched.database_name, fetched.comment) == ("A", "REST_S", "it's")
    assert (fetched.kind, fetched.managed_access) == ("PERMANENT", False)
    assert names(schemas.iter()) == ["A", "B", "INFORMATION_SCHEMA", "PUBLIC"]
    assert names(schemas.iter(like="b")) == ["B"]

    with pytest.raises(ConflictError):
        schemas.create(Schema(name="a"))
    schemas["a"].drop()
    with pytest.raises(NotFoundError):
        schemas["a"].fetch()
    with pytest.raises(NotFoundError):
        schemas["a"].drop()
    schemas["a"].drop(if_exists=True)
    with pytest.raises(NotFoundError):
        databases["rest_none"].schemas["a"].fetch()


def test_tables(databases, conn):
    databases.create(Database(name="rest_t"))
    schema = databases["rest_t"].schemas["public"]
    columns = [
        TableColumn(name="id", datatype="int", nullable=False),
        TableColumn(name="name", datatype="varchar(20)", default="'x'", comment="it's"),
    ]
    tables = schema.tables
    tables.create(Table(name="a", columns=columns, constraints=[PrimaryKey(column_names=["id"])], comment="c"))
    tables.create(Table(name="b", columns=columns, cluster_by=["id"], kind="TRANSIENT"))
    conn.cursor().execute("insert into rest_t.public.a (id) values (1), (2)")

    fetched = tables["a"].fetch()
    assert (fetched.name, fetched.database_name, fetched.schema_name) == ("A", "REST_T", "PUBLIC")
    assert (fetched.rows, fetched.comment, fetched.kind) == (2, "c", "PERMANENT")
    assert [(c.name, c.datatype, c.nullable, c.default) for c in fetched.columns] == [
        ("ID", "NUMBER(38,0)", False, None),
        ("NAME", "VARCHAR(20)", True, "'x'"),
    ]
    assert fetched.constraints[0].column_names == ["ID"]
    assert names(tables.iter()) == ["A", "B"]
    assert names(tables.iter(like="b")) == ["B"]
    assert tables["b"].fetch().cluster_by == ["ID"]

    with pytest.raises(ConflictError):
        tables.create(Table(name="a", columns=columns))
    tables.create(Table(name="a", columns=columns), mode=CreateMode.or_replace)
    assert tables["a"].fetch().rows == 0
    tables["a"].drop()
    with pytest.raises(NotFoundError):
        tables["a"].fetch()
    with pytest.raises(NotFoundError):
        tables["a"].drop()
    tables["a"].drop(if_exists=True)


def test_a_table_with_a_name_in_quotes(databases):
    databases.create(Database(name="rest_q"))
    tables = databases["rest_q"].schemas["public"].tables
    tables.create(Table(name='"mixed Case"', columns=[TableColumn(name="i", datatype="int")]))
    # Unlike a database's or a schema's, it is listed without quotes.
    assert names(tables.iter()) == ["mixed Case"]
    assert tables['"mixed Case"'].fetch().name == "mixed Case"
    tables['"mixed Case"'].drop()


def test_views(databases):
    databases.create(Database(name="rest_v"))
    views = databases["rest_v"].schemas["public"].views
    columns = [ViewColumn(name="n", comment="it's")]
    views.create(View(name="a", columns=columns, query="select 1", comment="c", secure=True))
    views.create(View(name="b", columns=[ViewColumn(name="m")], query="select 2"))

    fetched = views["a"].fetch()
    assert (fetched.name, fetched.database_name, fetched.schema_name) == ("A", "REST_V", "PUBLIC")
    assert (fetched.secure, fetched.comment, fetched.kind) == (True, "c", "PERMANENT")
    assert [(c.name, c.comment) for c in fetched.columns] == [("N", "it's")]
    assert fetched.query.startswith("CREATE SECURE VIEW") and fetched.query.endswith("AS select 1")
    assert names(views.iter()) == ["A", "B"]
    assert names(views.iter(like="b")) == ["B"]

    with pytest.raises(ConflictError):
        views.create(View(name="a", columns=columns, query="select 3"))
    views.create(View(name="a", columns=columns, query="select 3"), mode=CreateMode.or_replace)
    views["a"].drop()
    with pytest.raises(NotFoundError):
        views["a"].fetch()
    with pytest.raises(NotFoundError):
        views["a"].drop()
    views["a"].drop(if_exists=True)


def test_warehouses(databases):
    warehouses = databases.root.warehouses
    warehouses.create(Warehouse(name="rest_wa", warehouse_size="SMALL", auto_suspend=60, comment="it's"))
    warehouses.create(Warehouse(name="rest_wb", initially_suspended="true"))
    try:
        fetched = warehouses["rest_wa"].fetch()
        assert (fetched.name, fetched.warehouse_size, fetched.auto_suspend) == ("REST_WA", "Small", 60)
        assert (fetched.auto_resume, fetched.state, fetched.comment) == ("true", "STARTED", "it's")
        assert fetched.statement_timeout_in_seconds == 172800 and fetched.created_on is not None
        assert names(warehouses.iter(like="rest_w%")) == ["REST_WA", "REST_WB"]
        assert warehouses["rest_wb"].fetch().state == "SUSPENDED"

        warehouses["rest_wa"].drop()
        with pytest.raises(NotFoundError):
            warehouses["rest_wa"].fetch()
        with pytest.raises(NotFoundError):
            warehouses["rest_wa"].drop()
        warehouses["rest_wa"].drop(if_exists=True)
    finally:
        for name in ("rest_wa", "rest_wb"):
            warehouses[name].drop(if_exists=True)


def test_warehouse_actions(databases, conn):
    warehouses = databases.root.warehouses
    warehouses.create(Warehouse(name="rest_wc", initially_suspended="true"))
    try:
        warehouse = warehouses["rest_wc"]
        warehouse.resume()
        assert warehouse.fetch().state == "STARTED"
        warehouse.suspend()
        assert warehouse.fetch().state == "SUSPENDED"

        # `WarehouseResource` has no method for it.
        warehouses._api.use_warehouse("rest_wc")
        with conn.cursor() as cur:
            assert cur.execute("SELECT CURRENT_WAREHOUSE()").fetchone() == ("REST_WC",)

        with pytest.raises(NotFoundError):
            warehouses["rest_missing"].resume()
        warehouses["rest_missing"].resume(if_exists=True)
        warehouses["rest_missing"].suspend(if_exists=True)
    finally:
        warehouses["rest_wc"].drop(if_exists=True)


def test_tasks(databases):
    databases.create(Database(name="rest_k"))
    tasks = databases["rest_k"].schemas["public"].tasks
    tasks.create(
        Task(name="a", definition="SELECT 1", schedule=timedelta(hours=2), comment="it's",
             session_parameters={"TIMEZONE": "UTC"}, config={"k": 1})
    )  # fmt: skip
    # The session's current schema becomes another one: a name in a definition is
    # still of the schema that the request names.
    databases.create(Database(name="rest_k2"))
    tasks.create(Task(name="b", definition="SELECT 2", predecessors=["a"], condition="1 = 1"))
    tasks.create(Task(name="c", definition="SELECT 3", schedule=Cron("0 9 * * *", "UTC")))

    fetched = tasks["a"].fetch()
    assert (fetched.name, fetched.definition, fetched.comment) == ("A", "SELECT 1", "it's")
    assert fetched.schedule == timedelta(hours=2)
    assert (fetched.session_parameters, fetched.config) == ({"TIMEZONE": "UTC"}, {"k": 1})
    assert (fetched.state, fetched.overlap_policy) == ("suspended", "NO_OVERLAP")
    child = tasks["b"].fetch()
    assert (child.predecessors, child.condition) == (["A"], "1 = 1")
    assert tasks["c"].fetch().schedule.expr == "0 9 * * *"
    assert names(tasks.iter()) == ["A", "B", "C"]
    assert names(tasks.iter(like="b")) == ["B"]

    with pytest.raises(ConflictError):
        tasks.create(Task(name="a", definition="SELECT 1"))
    # No task runs, so no action may look as if it did something.
    for act in (tasks["a"].resume, tasks["a"].suspend, tasks["a"].execute):
        with pytest.raises(NotFoundError):
            act()
    tasks["c"].drop()
    with pytest.raises(NotFoundError):
        tasks["c"].fetch()
    with pytest.raises(NotFoundError):
        tasks["c"].drop()
    tasks["c"].drop(if_exists=True)


def test_functions_and_procedures(databases, conn):
    databases.create(Database(name="rest_r"))
    with conn.cursor() as cur:
        for sql in (
            "create function rest_r.public.f(x number) returns varchar comment = 'it''s' as 'x::varchar'",
            "create function rest_r.public.f(x varchar, y int default 1) returns table (a number) as 'select y'",
            "create procedure rest_r.public.p(n number) returns varchar language sql as 'begin return n; end'",
        ):
            cur.execute(sql)
    schema = databases["rest_r"].schemas["public"]
    functions, procedures = schema.user_defined_functions, schema.procedures

    assert names(functions.iter()) == ["F", "F"]
    fetched = functions["f(NUMBER)"].fetch()
    assert (fetched.name, fetched.comment, fetched.is_table_function) == ("F", "it's", False)
    assert [(a.name, a.datatype) for a in fetched.arguments] == [("X", "NUMBER")]
    assert functions["f(varchar, int)"].fetch().is_table_function
    assert names(procedures.iter()) == ["P"]
    assert procedures["p(NUMBER)"].fetch().execute_as == "OWNER"

    with pytest.raises(NotFoundError):
        functions["f(DATE)"].fetch()
    functions["f(NUMBER)"].drop()
    assert names(functions.iter()) == ["F"]
    procedures["p(NUMBER)"].drop()
    with pytest.raises(NotFoundError):
        procedures["p(NUMBER)"].drop()
    procedures["p(NUMBER)"].drop(if_exists=True)


def test_a_routine_that_cannot_be_shown_is_not_missing(databases, conn):
    databases.create(Database(name="rest_s"))
    with conn.cursor() as cur:
        cur.execute(
            "create function rest_s.public.no_handler(x int) returns int"
            " language python runtime_version = '3.11' as 'x'"
        )
    functions = databases["rest_s"].schemas["public"].user_defined_functions
    assert names(functions.iter()) == []
    # A client that hears "missing" would make it again.
    with pytest.raises(APIError) as shown:
        functions["no_handler(int)"].fetch()
    assert shown.value.status == 400 and "SNOWMOCK-0001" in shown.value.body
    with pytest.raises(NotFoundError):
        functions["no_handler(varchar)"].fetch()
    # It can still be dropped.
    functions["no_handler(int)"].drop()
    with pytest.raises(NotFoundError):
        functions["no_handler(int)"].fetch()


def test_stages(databases):
    databases.create(Database(name="rest_g"))
    stages = databases["rest_g"].schemas["public"].stages
    stages.create(Stage(name="a", comment="it's"))
    stages.create(Stage(name="b", url="s3://snowmock-example-bucket/path/"))

    fetched = stages["a"].fetch()
    assert (fetched.name, fetched.kind, fetched.url, fetched.comment) == ("A", "PERMANENT", "", "it's")
    assert fetched.created_on is not None and fetched.owner
    assert (fetched.directory_table.enable, fetched.has_credentials, fetched.cloud) == (False, False, None)
    assert stages["b"].fetch().cloud == "AWS"
    # One made like a fetched one.
    fetched.name = "c"
    stages.create(fetched)
    assert stages["c"].fetch().comment == "it's"
    stages["c"].drop()
    assert names(stages.iter()) == ["A", "B"]
    assert stages["b"].fetch().url == "s3://snowmock-example-bucket/path/"
    assert names(stages.iter(like="b")) == ["B"]

    with pytest.raises(ConflictError):
        stages.create(Stage(name="a"))
    stages["a"].drop()
    with pytest.raises(NotFoundError):
        stages["a"].fetch()
    with pytest.raises(NotFoundError):
        stages["a"].drop()
    stages["a"].drop(if_exists=True)
