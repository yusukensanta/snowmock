"""`inspect()` and `MetaData.reflect()`: the dialect reads the catalog with
`SHOW`, `DESCRIBE` and `INFORMATION_SCHEMA` queries of its own."""

import pytest
import sqlalchemy as sa


@pytest.fixture
def made(engine):
    with engine.begin() as c:
        c.exec_driver_sql(
            "create table parent (id int identity, name varchar(50) not null comment 'the name',"
            " primary key (id), unique (name)) comment = 'parent table'"
        )
        c.exec_driver_sql(
            "create table child (id int primary key, parent_id int references parent (id),"
            " amount number(10,2) default 0, at timestamp_ntz, on_ boolean)"
        )
        c.exec_driver_sql("create view v comment = 'a view' as select id, name from parent")
        c.exec_driver_sql('create sequence "Kept Case"')
        c.exec_driver_sql("create sequence numbers")
        c.exec_driver_sql('create table "MixedCase" ("Col" int, "select" text)')
    return engine


def described(columns):
    return [(c["name"], str(c["type"]), c["nullable"], c["default"]) for c in columns]


def test_names(made):
    inspector = sa.inspect(made)
    assert sorted(inspector.get_table_names()) == ["MixedCase", "child", "parent"]
    assert inspector.get_view_names() == ["v"]
    assert sorted(inspector.get_sequence_names()) == ["Kept Case", "numbers"]
    assert inspector.has_table("parent") and not inspector.has_table("nothing")
    assert inspector.has_sequence("numbers") and not inspector.has_sequence("nothing")


def test_columns_of_tables_and_views(made):
    inspector = sa.inspect(made)
    columns = inspector.get_columns("parent")
    assert described(columns) == [
        ("id", "DECIMAL(38, 0)", False, None),
        ("name", "VARCHAR(50)", False, None),
    ]
    assert columns[0]["identity"]["start"] == 1
    assert columns[1]["comment"] == "the name"
    assert described(inspector.get_columns("child")) == [
        ("id", "DECIMAL(38, 0)", False, None),
        ("parent_id", "DECIMAL(38, 0)", True, None),
        ("amount", "DECIMAL(10, 2)", True, "0"),
        ("at", "TIMESTAMP_NTZ", True, None),
        ("on_", "BOOLEAN", True, None),
    ]
    assert [c["name"] for c in inspector.get_columns("v")] == ["id", "name"]
    assert [c["name"] for c in inspector.get_columns("MixedCase")] == ["Col", "select"]


def test_keys_and_comments(made):
    inspector = sa.inspect(made)
    assert inspector.get_pk_constraint("parent")["constrained_columns"] == ["id"]
    assert [u["column_names"] for u in inspector.get_unique_constraints("parent")] == [["name"]]
    [key] = inspector.get_foreign_keys("child")
    assert (key["constrained_columns"], key["referred_table"], key["referred_columns"]) == (
        ["parent_id"],
        "parent",
        ["id"],
    )
    assert inspector.get_table_comment("parent") == {"text": "parent table"}
    assert inspector.get_table_comment("v") == {"text": "a view"}
    assert "select id, name from parent" in inspector.get_view_definition("v")


def test_reflect_and_autoload(made):
    metadata = sa.MetaData()
    metadata.reflect(made, views=True)
    child = metadata.tables["child"]
    assert [c.name for c in child.primary_key] == ["id"]
    assert [f.target_fullname for f in child.foreign_keys] == ["parent.id"]
    parent = sa.Table("parent", sa.MetaData(), autoload_with=made)
    assert [c.name for c in parent.columns] == ["id", "name"]
