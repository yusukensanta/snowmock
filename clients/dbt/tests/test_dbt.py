"""One dbt project through the commands a team runs: build, build again (the
incremental paths), full refresh, a changed source row, docs generate, clone,
`--sample` and `--empty`.
The tests run in order and share the server."""

import datetime
import hashlib
import json
import shutil

from conftest import day


def rows(cursor, sql):
    return cursor.execute(sql).fetchall()


def check_models(cursor):
    assert rows(cursor, "select customer, orders, total from DBT.DEV.TOTALS order by 1") == [
        ("ann", 2, 13.75),
        ("bob", 1, 7),
    ]
    day = datetime.date
    md5 = {name: hashlib.md5(name.encode()).hexdigest() for name in ["ann", "bob"]}
    assert rows(
        cursor,
        "select customer, orders, last_order, next_day::date, age > 700, key, label, one from DBT.DEV.CUSTOMERS order by 1",
    ) == [
        ("ann", 2, day(2024, 1, 3), day(2024, 1, 4), True, md5["ann"], "ann-2", "1"),
        ("bob", 1, day(2024, 1, 2), day(2024, 1, 3), True, md5["bob"], "bob-1", "1"),
    ]


def micro(cursor):
    return rows(cursor, "select id, happened_on from DBT.DEV.MICRO order by id")


FIRST_BATCHES = [(1, day(3)), (2, day(3)), (3, day(1)), (4, day(0))]


def test_build(dbt, cursor):
    output = dbt("build")
    assert "WARN 1 more_than_one_order" in output, output
    # The first run takes each day from `begin` on.
    assert "Batch 4 of 4" in output, output
    assert micro(cursor) == FIRST_BATCHES
    check_models(cursor)
    for model in ["EVENTS", "EVENTS_DELETE", "INSOV", "EVENTS_APPEND"]:
        assert rows(cursor, f"select count(*) from DBT.DEV.{model}") == [(3,)], model
    assert rows(cursor, "select count(*) from DBT.SNAP.ORDERS_SNAPSHOT") == [(3,)]


def test_build_again_takes_the_incremental_paths(dbt, cursor):
    output = dbt("build")
    # Yesterday's and today's batches again, each in the place of its rows.
    assert "Batch 2 of 2" in output, output
    assert micro(cursor) == FIRST_BATCHES
    for model in ["EVENTS", "EVENTS_DELETE", "INSOV"]:
        assert rows(cursor, f"select count(*) from DBT.DEV.{model}") == [(3,)], model
    # `append` appends every row again, and `append_new_columns` adds AMOUNT.
    assert rows(cursor, "select count(*), count(amount) from DBT.DEV.EVENTS_APPEND") == [(6, 3)]


def test_a_late_row_inside_the_lookback_is_taken(dbt, cursor):
    cursor.execute(f"insert into DBT.RAW.EVENTS values (5, '{day(1)}'), (6, '{day(3)}')")
    cursor.execute("delete from DBT.RAW.EVENTS where id = 4")
    dbt("run", "--select", "micro")
    # 5 is yesterday's. 6 is older than the lookback. 4 left today's batch.
    assert micro(cursor) == [(1, day(3)), (2, day(3)), (3, day(1)), (5, day(1))]


def test_full_refresh(dbt, cursor):
    dbt("build", "--full-refresh")
    assert rows(cursor, "select count(*) from DBT.DEV.EVENTS_APPEND") == [(3,)]
    assert [r[0] for r in micro(cursor)] == [1, 2, 3, 5, 6]


def test_what_the_models_asked_for_is_there(cursor, dbt):
    # The pre-hook made the table, and the post-hook wrote a row in each build.
    assert rows(cursor, "select n from DBT.DEV.HOOKLOG") == [("refresh_view",)] * 3
    described = {r[0]: r[9] for r in rows(cursor, "describe view DBT.DEV.STG_ORDERS")}
    assert described["ID"] == "the order's number"
    comments = rows(
        cursor,
        "select table_name, comment from DBT.INFORMATION_SCHEMA.TABLES where table_name in ('STG_ORDERS', 'TOTALS') order by 1",
    )
    assert comments == [("STG_ORDERS", "One row for each order"), ("TOTALS", "It's a total")]
    assert {r[0]: r[9] for r in rows(cursor, "describe table DBT.DEV.TOTALS")}["CUSTOMER"] == "who"
    grants = cursor.execute("show grants on table DBT.DEV.TOTALS")
    names = [column.name for column in grants.description]
    held = {(r[names.index("privilege")], r[names.index("grantee_name")]) for r in grants.fetchall()}
    assert ("SELECT", "READER") in held
    shown = cursor.execute("show tables like 'CUSTOMERS' in schema DBT.DEV")
    names = [column.name for column in shown.description]
    assert shown.fetchone()[names.index("cluster_by")].upper() == "LINEAR(CUSTOMER)"


def test_a_changed_source_row_reaches_the_incremental_models_and_snapshots(dbt, cursor):
    cursor.execute("update DBT.DEV.RAW_ORDERS set amount = 8, ordered_at = '2024-01-05' where id = 2")
    dbt("build", "--exclude", "raw_orders")
    for model in ["EVENTS", "EVENTS_DELETE", "INSOV"]:
        assert rows(cursor, f"select id, amount from DBT.DEV.{model} order by id") == [
            (1, 12.5),
            (2, 8),
            (3, 1.25),
        ], model
    # The `check` strategy sees the amount, the `timestamp` one the date.
    for snapshot in ["ORDERS_SNAPSHOT", "ORDERS_SNAPSHOT_TS"]:
        assert rows(
            cursor,
            f"select amount, dbt_valid_to is null from DBT.SNAP.{snapshot} where id = 2 order by dbt_valid_from, 2",
        ) == [(7, False), (8, True)], snapshot
        assert rows(cursor, f"select count(*) from DBT.SNAP.{snapshot}") == [(4,)], snapshot


def test_docs_generate_lists_tables_and_views(dbt):
    dbt("docs", "generate")
    catalog = json.loads((dbt.project / "target" / "catalog.json").read_text())
    columns = {
        node["metadata"]["name"]: sorted(node["columns"], key=str.upper) for node in catalog["nodes"].values()
    }
    assert columns["STG_ORDERS"] == ["AMOUNT", "CUSTOMER", "ID", "ORDERED_ON"]  # a view
    assert columns["TOTALS"] == ["CUSTOMER", "ORDERS", "TOTAL"]


def test_clone_makes_the_models_of_another_target(dbt, cursor):
    state = dbt.project / "state"
    state.mkdir(exist_ok=True)
    dbt("compile")
    shutil.copy(dbt.project / "target" / "manifest.json", state / "manifest.json")
    # Snapshots have one schema for every target, so there is nothing to clone.
    arguments = ["clone", "--state", "state", "--target", "ci", "--exclude", "resource_type:snapshot"]
    dbt(*arguments)

    def counts(schema):
        return {
            model: rows(cursor, f"select count(*) from DBT.{schema}.{model}")
            for model in ["RAW_ORDERS", "TOTALS", "CUSTOMERS", "STG_ORDERS", "EVENTS_APPEND"]
        }

    assert counts("CI") == counts("DEV")
    # A table is cloned, so it changes alone.
    cursor.execute("delete from DBT.CI.TOTALS")
    assert rows(cursor, "select count(*) from DBT.DEV.TOTALS") == [(2,)]
    # What exists is left alone, until a full refresh replaces it.
    dbt(*arguments)
    assert rows(cursor, "select count(*) from DBT.CI.TOTALS") == [(0,)]
    dbt(*arguments, "--full-refresh")
    assert rows(cursor, "select count(*) from DBT.CI.TOTALS") == [(2,)]


def test_sample_reads_only_the_rows_of_its_time_window(dbt, cursor):
    # The source has rows of three days ago and of yesterday, by `happened_on`.
    dbt("run", "--select", "micro", "--full-refresh", "--sample", "2 days")
    assert micro(cursor) == [(3, day(1)), (5, day(1))]
    # A model that isn't microbatch is filtered by another path of dbt. It is
    # written here, so that the commands above don't have it.
    (dbt.project / "models" / "sampled.sql").write_text(
        "{{ config(materialized='table') }}\nselect id from {{ source('raw', 'events') }}\n"
    )
    dbt("run", "--select", "sampled", "--sample", "2 days")
    assert rows(cursor, "select id from DBT.DEV.SAMPLED order by id") == [(3,), (5,)]


def test_empty_leaves_no_rows_in_models_that_read_a_ref_or_source(dbt, cursor):
    dbt("build", "--full-refresh", "--empty")
    models = ["STG_ORDERS", "TOTALS", "CUSTOMERS", "EVENTS", "EVENTS_DELETE", "EVENTS_APPEND", "INSOV", "MICRO"]
    for model in models + ["SAMPLED"]:
        assert rows(cursor, f"select count(*) from DBT.DEV.{model}") == [(0,)], model
    # A table with no rows still has its columns.
    assert [c[0] for c in rows(cursor, "describe table DBT.DEV.TOTALS")] == ["CUSTOMER", "ORDERS", "TOTAL"]
