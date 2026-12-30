"""`snow object create`: the REST API (`/api/v2`) behind it, not SQL."""

import json


def names(rows):
    return [row["name"] for row in rows]


def test_create_objects(snow):
    at = ["--database", snow.db, "--schema", "s"]
    made = f"{snow.db}_made"
    snow("object", "create", "database", f"name={made}", "comment=it's made")
    assert made.upper() in names(snow.json("object", "list", "database"))
    snow.sql(f"drop database {made}")

    snow("object", "create", "schema", "name=other", "--database", snow.db)
    assert "OTHER" in names(snow.json("object", "list", "schema", "--database", snow.db))

    table = {
        "name": "t",
        "columns": [
            {"name": "i", "datatype": "number(10,0)", "nullable": False},
            {"name": '"Mixed case"', "datatype": "varchar", "default": "'x'", "comment": "a \\ b"},
        ],
        "constraints": [{"name": "pk", "constraint_type": "PRIMARY KEY", "column_names": ["i"]}],
    }
    snow("object", "create", "table", "--json", json.dumps(table), *at)
    columns = snow.json("object", "describe", "table", f"{snow.db}.s.t")
    assert [(c["name"], c["type"], c["null?"], c["primary key"]) for c in columns] == [
        ("I", "NUMBER(10,0)", "N", "Y"),
        ("Mixed case", "VARCHAR(16777216)", "Y", "N"),
    ]
    assert columns[1]["comment"] == "a \\ b"

    view = {"name": "v", "columns": [{"name": "n"}], "query": f"select i from {snow.db}.s.t"}
    snow("object", "create", "view", "--json", json.dumps(view), *at)
    assert names(snow.sql(f"show views in schema {snow.db}.s")) == ["V"]

    snow("object", "create", "task", "name=k", "definition=select 1", *at)
    assert names(snow.sql(f"show tasks in schema {snow.db}.s")) == ["K"]


def test_create_again(snow):
    at = ["--database", snow.db, "--schema", "s"]
    table = json.dumps({"name": "t", "columns": [{"name": "i", "datatype": "int"}]})
    snow("object", "create", "table", "--json", table, *at)
    again = snow.run("object", "create", "table", "--json", table, *at)
    assert again.returncode != 0 and "409 conflict" in again.stdout + again.stderr
    snow("object", "create", "table", "--json", table, "--if-not-exists", *at)
    snow("object", "create", "table", "--json", table, "--replace", *at)


def test_create_refused(snow):
    at = ["--database", snow.db, "--schema", "s"]
    unknown = json.dumps({"name": "t", "columns": [{"name": "i", "datatype": "int"}], "no_such_field": 1})
    refused = snow.run("object", "create", "table", "--json", unknown, *at)
    assert refused.returncode != 0 and "400 bad request" in refused.stdout + refused.stderr
    other = snow.run("object", "create", "stream", "name=a", *at)
    assert other.returncode != 0 and "is not supported" in other.stdout + other.stderr
    assert snow.json("object", "list", "table", *at) == []


def test_create_account_objects_and_a_stage(snow):
    warehouse, role = f"{snow.db}_wh", f"{snow.db}_role"
    at = ["--database", snow.db, "--schema", "s"]
    snow("object", "create", "warehouse", f"name={warehouse}", "warehouse_size=XSMALL", "auto_suspend=60")
    assert warehouse.upper() in names(snow.json("object", "list", "warehouse"))
    snow("object", "create", "role", f"name={role}")
    assert role.upper() in names(snow.json("object", "list", "role"))
    snow("object", "create", "stage", "name=files", *at)
    assert "FILES" in names(snow.sql(f"show stages in schema {snow.db}.s"))
    snow.sql(f"drop warehouse {warehouse}; drop role {role}")
