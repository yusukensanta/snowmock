"""One dbt project through the commands a team runs: build, build again (the
incremental paths), full refresh, a changed source row, and docs generate.
The tests run in order and share the server."""

import json


def rows(cursor, sql):
    return cursor.execute(sql).fetchall()


def check_models(cursor):
    assert rows(cursor, "select customer, orders, total from DBT.DEV.TOTALS order by 1") == [
        ("ann", 2, 13.75),
        ("bob", 1, 7),
    ]
    assert rows(cursor, "select count(*) from DBT.DEV.CUSTOMERS") == [(2,)]


def test_build(dbt, cursor):
    dbt("build")
    check_models(cursor)
    for model in ["EVENTS", "EVENTS_DELETE", "INSOV", "EVENTS_APPEND"]:
        assert rows(cursor, f"select count(*) from DBT.DEV.{model}") == [(3,)], model
    assert rows(cursor, "select count(*) from DBT.SNAP.ORDERS_SNAPSHOT") == [(3,)]


def test_build_again_takes_the_incremental_paths(dbt, cursor):
    dbt("build")
    for model in ["EVENTS", "EVENTS_DELETE", "INSOV"]:
        assert rows(cursor, f"select count(*) from DBT.DEV.{model}") == [(3,)], model
    # `append` appends every row again, and `append_new_columns` adds AMOUNT.
    assert rows(cursor, "select count(*), count(amount) from DBT.DEV.EVENTS_APPEND") == [(6, 3)]


def test_full_refresh(dbt, cursor):
    dbt("build", "--full-refresh")
    assert rows(cursor, "select count(*) from DBT.DEV.EVENTS_APPEND") == [(3,)]


def test_what_the_models_asked_for_is_there(cursor, dbt):
    described = {r[0]: r[9] for r in rows(cursor, "describe view DBT.DEV.STG_ORDERS")}
    assert described["ID"] == "the order's number"
    grants = cursor.execute("show grants on table DBT.DEV.TOTALS")
    names = [column.name for column in grants.description]
    held = {(r[names.index("privilege")], r[names.index("grantee_name")]) for r in grants.fetchall()}
    assert ("SELECT", "READER") in held
    shown = cursor.execute("show tables like 'CUSTOMERS' in schema DBT.DEV")
    names = [column.name for column in shown.description]
    assert shown.fetchone()[names.index("cluster_by")].upper() == "LINEAR(CUSTOMER)"


def test_snapshots_close_a_changed_row(dbt, cursor):
    cursor.execute("update DBT.DEV.RAW_ORDERS set amount = 8 where id = 2")
    dbt("build", "--exclude", "raw_orders")
    assert rows(
        cursor,
        "select amount, dbt_valid_to is null from DBT.SNAP.ORDERS_SNAPSHOT where id = 2 order by dbt_valid_from",
    ) == [(7, False), (8, True)]


def test_docs_generate_lists_tables_and_views(dbt):
    dbt("docs", "generate")
    catalog = json.loads((dbt.project / "target" / "catalog.json").read_text())
    columns = {
        node["metadata"]["name"]: sorted(node["columns"], key=str.upper) for node in catalog["nodes"].values()
    }
    assert columns["STG_ORDERS"] == ["AMOUNT", "CUSTOMER", "ID", "ORDERED_ON"]  # a view
    assert columns["TOTALS"] == ["CUSTOMER", "ORDERS", "TOTAL"]
