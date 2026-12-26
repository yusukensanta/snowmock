"""`snow object list|describe|drop`: SHOW, DESCRIBE and DROP behind the commands."""


def names(rows):
    return [row["name"] for row in rows]


def test_list_and_describe(snow):
    at = ["--database", snow.db, "--schema", "s"]
    snow.sql(f"create table {snow.db}.s.t (i int, s string)")
    assert names(snow.json("object", "list", "table", *at)) == ["T"]
    assert snow.db.upper() in names(snow.json("object", "list", "database"))
    assert "S" in names(snow.json("object", "list", "schema", "--database", snow.db))

    columns = snow.json("object", "describe", "table", f"{snow.db}.s.t")
    assert [(c["name"], c["type"]) for c in columns] == [("I", "NUMBER(38,0)"), ("S", "VARCHAR(16777216)")]
    assert names(snow.json("object", "describe", "schema", f"{snow.db}.s")) == ["T"]
    assert names(snow.json("object", "describe", "database", snow.db)) == ["INFORMATION_SCHEMA", "PUBLIC", "S"]


def test_drop(snow):
    at = ["--database", snow.db, "--schema", "s"]
    snow.sql(f"create table {snow.db}.s.t (i int)")
    snow("object", "drop", "table", "t", *at)
    assert snow.json("object", "list", "table", *at) == []
