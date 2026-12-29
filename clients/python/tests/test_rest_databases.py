"""The REST API of databases through `snowflake.core`, the official Python client."""

import pytest
from snowflake.core import CreateMode, Root
from snowflake.core.database import Database
from snowflake.core.exceptions import ConflictError, NotFoundError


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
