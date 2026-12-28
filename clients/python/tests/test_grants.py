"""GRANT, REVOKE and SHOW GRANTS through the Python connector.

The first test sends what dbt-snowflake sends after it builds a model whose
config has `grants`: a `show grants on <relation>`, then one `grant` or
`revoke` per privilege and grantee, without the words TABLE and ROLE.
"""

import json

import pytest
from snowflake.connector import DictCursor, ProgrammingError


@pytest.fixture(scope="module")
def conn(connect):
    # The server is shared by every test module, so this one uses its own
    # database and its own roles.
    with connect(role="SYSADMIN") as conn:
        cur = conn.cursor()
        cur.execute("create or replace database py_grants")
        for role in ("py_reporter", "py_analyst", "py_parent"):
            cur.execute(f"create or replace role {role}")
        yield conn
        for role in ("py_reporter", "py_analyst", "py_parent"):
            cur.execute(f"drop role if exists {role}")
        cur.execute("drop database if exists py_grants")


@pytest.fixture()
def cur(conn):
    return conn.cursor(DictCursor)


def grants_as_dbt_reads_them(cur, relation):
    """dbt's standardize_grants_dict: privilege -> grantees, without ownership."""
    found = {}
    for row in cur.execute(f"show grants on {relation}").fetchall():
        if row["privilege"] != "OWNERSHIP" and row["granted_to"] not in ("SHARE", "DATABASE_ROLE"):
            found.setdefault(row["privilege"], []).append(row["grantee_name"])
    return found


def test_grants_of_a_dbt_model(cur):
    cur.execute("create table py_grants.public.model (id int)")
    relation = "py_grants.public.model"
    assert grants_as_dbt_reads_them(cur, relation) == {}

    row = cur.execute(f"grant select on {relation} to py_reporter").fetchone()
    assert row == {"status": "Statement executed successfully."}
    cur.execute(f"grant select on {relation} to py_analyst")
    cur.execute(f"grant insert on {relation} to py_analyst")
    assert grants_as_dbt_reads_them(cur, relation) == {
        "SELECT": ["PY_ANALYST", "PY_REPORTER"],
        "INSERT": ["PY_ANALYST"],
    }

    cur.execute(f'revoke select on {relation} from "PY_REPORTER"')
    assert grants_as_dbt_reads_them(cur, relation) == {"SELECT": ["PY_ANALYST"], "INSERT": ["PY_ANALYST"]}

    # The model is built again: `create or replace` without `copy grants`.
    cur.execute("create or replace table py_grants.public.model (id int)")
    assert grants_as_dbt_reads_them(cur, relation) == {}


def test_show_grants_on_has_snowflakes_columns_and_the_owner(cur):
    cur.execute("create or replace table py_grants.public.t (id int)")
    cur.execute("grant select on table py_grants.public.t to role py_reporter with grant option")
    rows = cur.execute("show grants on table py_grants.public.t").fetchall()
    assert [d.name for d in cur.description] == [
        "created_on",
        "privilege",
        "granted_on",
        "name",
        "granted_to",
        "grantee_name",
        "grant_option",
        "granted_by",
        "granted_by_role_type",
    ]
    for row in rows:
        row.pop("created_on")
    assert rows == [
        {
            "privilege": "SELECT",
            "granted_on": "TABLE",
            "name": "PY_GRANTS.PUBLIC.T",
            "granted_to": "ROLE",
            "grantee_name": "PY_REPORTER",
            "grant_option": "true",
            "granted_by": "SYSADMIN",
            "granted_by_role_type": "ROLE",
        },
        {
            "privilege": "OWNERSHIP",
            "granted_on": "TABLE",
            "name": "PY_GRANTS.PUBLIC.T",
            "granted_to": "ROLE",
            "grantee_name": "SYSADMIN",
            "grant_option": "true",
            "granted_by": "SYSADMIN",
            "granted_by_role_type": "ROLE",
        },
    ]


def test_privileges_on_a_database_a_schema_and_future_tables(cur):
    cur.execute("grant usage on database py_grants to role py_analyst")
    cur.execute("grant usage, create table on schema py_grants.public to role py_analyst")
    cur.execute("grant select on all tables in schema py_grants.public to role py_analyst")
    cur.execute("grant select on future tables in schema py_grants.public to role py_analyst")
    cur.execute("create table py_grants.public.later (id int)")

    held = {
        (r["privilege"], r["granted_on"], r["name"])
        for r in cur.execute("show grants to role py_analyst").fetchall()
        if r["name"].startswith("PY_GRANTS")
    }
    assert ("USAGE", "DATABASE", "PY_GRANTS") in held
    assert ("CREATE TABLE", "SCHEMA", "PY_GRANTS.PUBLIC") in held
    assert ("SELECT", "TABLE", "PY_GRANTS.PUBLIC.LATER") in held

    future = cur.execute("show future grants in schema py_grants.public").fetchall()
    assert [d.name for d in cur.description] == [
        "created_on",
        "privilege",
        "grant_on",
        "name",
        "grant_to",
        "grantee_name",
        "grant_option",
    ]
    assert [(r["privilege"], r["grant_on"], r["name"], r["grantee_name"]) for r in future] == [
        ("SELECT", "TABLE", "PY_GRANTS.PUBLIC.<TABLE>", "PY_ANALYST")
    ]

    cur.execute("revoke all privileges on schema py_grants.public from role py_analyst")
    left = {r["privilege"] for r in cur.execute("show grants on schema py_grants.public").fetchall()}
    assert left == {"OWNERSHIP"}


def test_roles_granted_to_roles_and_users(cur):
    cur.execute("grant role py_reporter to role py_parent")
    cur.execute("grant role py_reporter to user tester")
    rows = cur.execute("show grants of role py_reporter").fetchall()
    assert [d.name for d in cur.description] == [
        "created_on",
        "role",
        "granted_to",
        "grantee_name",
        "granted_by",
        "expires_on",
    ]
    assert [(r["role"], r["granted_to"], r["grantee_name"]) for r in rows] == [
        ("PY_REPORTER", "ROLE", "PY_PARENT"),
        ("PY_REPORTER", "USER", "TESTER"),
    ]
    mine = cur.execute("show grants to user tester").fetchall()
    assert [(r["privilege"], r["granted_on"], r["role"], r["grantee_name"], r["expires_on"]) for r in mine] == [
        ("USAGE", "ROLE", "PY_REPORTER", "TESTER", None)
    ]
    assert cur.execute("show grants").fetchall() == mine

    inherited = cur.execute("show grants to role py_parent").fetchall()
    assert [(r["privilege"], r["granted_on"], r["name"]) for r in inherited] == [("USAGE", "ROLE", "PY_REPORTER")]

    cur.execute("revoke role py_reporter from user tester")
    cur.execute("revoke role py_reporter from role py_parent")
    assert cur.execute("show grants of role py_reporter").fetchall() == []


def test_secondary_roles(cur):
    def current():
        row = cur.execute("select current_secondary_roles() as r").fetchone()
        return json.loads(row["R"])

    cur.execute("grant role py_analyst to user tester")
    try:
        cur.execute("use secondary roles all")
        assert current()["value"] == "ALL"
        assert "PY_ANALYST" in current()["roles"].split(",")
        cur.execute("use secondary roles none")
        assert current() == {"roles": "", "value": ""}
        with pytest.raises(ProgrammingError) as err:
            cur.execute("use secondary roles py_nobody")
        assert (err.value.errno, err.value.sqlstate) == (2043, "02000")
    finally:
        cur.execute("use secondary roles all")
        cur.execute("revoke role py_analyst from user tester")


def test_errors_are_snowflakes(cur):
    cur.execute("create or replace table py_grants.public.e (id int)")
    for sql, errno, sqlstate, message in [
        (
            "grant select on py_grants.public.e to role py_nobody",
            2003,
            "02000",
            "Role 'PY_NOBODY' does not exist or not authorized.",
        ),
        (
            "grant select on py_grants.public.missing to role py_analyst",
            2003,
            "42S02",
            "Table 'PY_GRANTS.PUBLIC.MISSING' does not exist or not authorized.",
        ),
        (
            "grant role py_analyst to user py_nobody",
            2003,
            "02000",
            "User 'PY_NOBODY' does not exist or not authorized.",
        ),
        (
            "grant usage on table py_grants.public.e to role py_analyst",
            3008,
            "42601",
            "Invalid object type 'TABLE' for privilege 'USAGE'.",
        ),
        (
            "grant role py_analyst to role py_analyst",
            3010,
            "42601",
            "Granting role PY_ANALYST to PY_ANALYST would create a cycle.",
        ),
    ]:
        with pytest.raises(ProgrammingError) as err:
            cur.execute(sql)
        assert err.value.errno == errno, sql
        assert err.value.sqlstate == sqlstate, sql
        assert message in err.value.msg, sql


def test_the_status_counts_what_changed(cur):
    cur.execute("create or replace schema py_grants.counted")
    cur.execute("create table py_grants.counted.a (id int)")
    cur.execute("create table py_grants.counted.b (id int)")
    in_schema = "on all tables in schema py_grants.counted"
    for sql, status in [
        (f"grant select, insert {in_schema} to role py_analyst", " 2 objects affected."),
        ("revoke all on table py_grants.counted.a from role py_analyst", " 2 objects affected."),
        ("revoke all on table py_grants.counted.a from role py_analyst", " 0 objects affected."),
        (f"revoke all {in_schema} from role py_analyst", " 1 objects affected."),
        ("grant role py_analyst to role py_parent", ""),
        ("revoke role py_analyst from role py_parent", ""),
    ]:
        row = cur.execute(sql).fetchone()
        assert row == {"status": f"Statement executed successfully.{status}"}, sql


def test_ownership_moves(cur):
    # Its own schema: PUBLIC has a future grant from another test.
    cur.execute("create or replace schema py_grants.owning")
    cur.execute("create table py_grants.owning.owned (id int)")
    cur.execute("grant select on table py_grants.owning.owned to role py_reporter")
    transfer = "grant ownership on table py_grants.owning.owned to role py_analyst"
    with pytest.raises(ProgrammingError) as err:
        cur.execute(transfer)
    assert (err.value.errno, err.value.sqlstate) == (3036, "23001")
    cur.execute(f"{transfer} copy current grants")
    rows = cur.execute("show grants on table py_grants.owning.owned").fetchall()
    assert [(r["privilege"], r["grantee_name"], r["granted_by"]) for r in rows] == [
        ("OWNERSHIP", "PY_ANALYST", "PY_ANALYST"),
        ("SELECT", "PY_REPORTER", "PY_ANALYST"),
    ]
    cur.execute("show tables like 'OWNED' in schema py_grants.owning")
    assert [r["owner"] for r in cur.fetchall()] == ["PY_ANALYST"]


def test_what_snowmock_cannot_do_is_refused(cur):
    for sql in [
        "grant ownership on future tables in schema py_grants.public to role py_analyst",
        "grant select on py_grants.public.e to user tester with grant option",
        "show grants to role py_analyst include hierarchy",
    ]:
        with pytest.raises(ProgrammingError) as err:
            cur.execute(sql)
        assert "SNOWMOCK-0001" in str(err.value) or "not supported" in err.value.msg, sql


def test_a_database_role_takes_privileges(connect):
    cur = connect().cursor()
    cur.execute("create database py_dbrole")
    cur.execute("create table py_dbrole.public.t (a int)")
    cur.execute("create database role py_dbrole.reader")
    cur.execute("grant select on table py_dbrole.public.t to database role py_dbrole.reader")
    cur.execute("show grants to database role py_dbrole.reader")
    at = {d[0]: i for i, d in enumerate(cur.description)}
    rows = [(r[at["privilege"]], r[at["granted_on"]], r[at["granted_to"]]) for r in cur]
    assert rows == [
        ("USAGE", "DATABASE", "DATABASE_ROLE"),
        ("SELECT", "TABLE", "DATABASE_ROLE"),
    ]
    cur.execute("drop database py_dbrole")


def test_a_database_role_is_granted_to_a_role(connect):
    cur = connect().cursor()
    cur.execute("create database py_dbrole_of")
    cur.execute("create role py_dbrole_holder")
    cur.execute("create database role py_dbrole_of.reader")
    cur.execute("grant database role py_dbrole_of.reader to role py_dbrole_holder")
    cur.execute("show grants of database role py_dbrole_of.reader")
    at = {d[0]: i for i, d in enumerate(cur.description)}
    rows = [(r[at["role"]], r[at["granted_to"]], r[at["grantee_name"]]) for r in cur]
    assert rows == [("PY_DBROLE_OF.READER", "ROLE", "PY_DBROLE_HOLDER")]
    cur.execute("show database roles in database py_dbrole_of")
    at = {d[0]: i for i, d in enumerate(cur.description)}
    assert [(r[at["name"]], r[at["granted_to_roles"]]) for r in cur] == [("READER", 1)]
    cur.execute("drop database py_dbrole_of")
    cur.execute("drop role py_dbrole_holder")
