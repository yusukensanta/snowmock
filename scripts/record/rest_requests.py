"""The `rest` part of driver.py: what the REST API (`/api/v2`) answers, which
SQL can't show (#1214): HTTP status codes, the bodies of errors, the headers that
page a list, and what `createMode` and `ifExists` answer.

The requests carry the session token of the connection; it is not written, and
neither is the host. Of an answer only its status, the headers in `HEADERS` and
the fields in `KEPT` are written, with ids replaced. A field that isn't in the
list is named, and its value is not written. An owner that is not a role every
account has, or one the driver hides, is written as `<ROLE>`, and a list keeps
only the databases made here.
"""

from __future__ import annotations

import json
import re
import sys
from typing import Any

from arrow_results import Lost

# The fields of a database, of a schema, of a table or a view with its columns and
# constraints, of a stage, of a status and of an error.
KEPT = frozenset((
    "created_on", "name", "kind", "is_default", "is_current", "origin", "owner", "comment", "options",
    "retention_time", "dropped_on", "budget", "owner_role_type", "data_retention_time_in_days",
    "default_ddl_collation", "log_level", "max_data_extension_time_in_days", "suspend_task_after_num_failures",
    "trace_level", "database_name", "managed_access", "pipe_execution_paused", "status",
    "schema_name", "rows", "bytes", "cluster_by", "cluster_by_raw", "enable_schema_evolution", "change_tracking",
    "data_metric_schedule", "schedule_type", "minutes", "columns", "constraints", "row_timestamp", "error_logging",
    "automatic_clustering", "search_optimization", "search_optimization_progress", "search_optimization_bytes",
    "search_optimization_configuration", "table_type", "datatype", "nullable", "collate", "default",
    "autoincrement", "autoincrement_start", "autoincrement_increment", "autoincrement_order", "constraint_type",
    "column_names", "deferrability", "enforced", "enable", "validate", "rely", "referenced_table_name",
    "referenced_column_names", "match", "on_delete", "on_update", "secure", "recursive", "query", "select_query", "url", "endpoint", "storage_integration", "directory_table",
    "file_format", "copy_options", "has_credentials", "has_encryption_key", "region", "cloud", "message", "code", "error_code", "sqlstate", "request_id",
))  # fmt: skip

HEADERS = ("Content-Type", "Link", "Location")

ID = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", re.IGNORECASE)
ORIGIN = re.compile(r"https?://[^/>\s\"]+")


def without_ids(text: str) -> str:
    """`text` without query and request ids, and without the scheme and host of a URL."""
    return ID.sub("<id>", ORIGIN.sub("", text))


def kept(value: Any, roles: frozenset[str]) -> Any:
    """`value` as it is written; `roles` are the owners that may be named."""
    if isinstance(value, list):
        return [kept(v, roles) for v in value]
    if isinstance(value, dict):
        out = {k: kept(v, roles) if k in KEPT else "<not kept>" for k, v in value.items()}
        owner = value.get("owner")
        if owner and str(owner).upper() not in roles:
            out["owner"] = "<ROLE>"
        return out
    return without_ids(value) if isinstance(value, str) else value


def call(conn: Any, method: str, path: str, body: dict[str, Any] | None, roles: frozenset[str], mine: str) -> dict[str, Any]:
    """Sends one request and returns what of the answer is written. Of a list,
    only what has a name that begins with `mine`."""
    url = f"{conn._protocol}://{conn.host}:{conn.port}/api/v2/{path}"
    headers = {
        "Authorization": f'Snowflake Token="{conn.rest.token}"',
        "Accept": "application/json",
        "Content-Type": "application/json",
    }
    # As the connector sends its own, so that its proxy and certificate
    # settings apply. A redirect would take the token along.
    with conn.rest.use_requests_session(url) as session:
        answer = session.request(
            method, url=url, headers=headers, timeout=120, allow_redirects=False,
            data=None if body is None else json.dumps(body),
        )  # fmt: skip
    line: dict[str, Any] = {
        "status": answer.status_code,
        "headers": {name: without_ids(answer.headers[name]) for name in HEADERS if answer.headers.get(name)},
    }
    try:
        read = json.loads(answer.content)
    except ValueError:
        # Not JSON: a page of a proxy, say, which can name anything.
        line["body_length"] = len(answer.content)
        return line
    if isinstance(read, list):
        read = [v for v in read if str(v.get("name", "")).strip('"').upper().startswith(mine)]
    line["body"] = kept(read, roles)
    return line


def rest(rec: Any, db: str, system_roles: set[str]) -> None:
    """The requests about databases, schemas, tables, views, stages, tasks and warehouses. Functions and procedures aren't made over
    the API, so none is asked for here. `db` is the run's
    database, in which two schemas, a table, a view and a stage are made; its name begins that
    of two more databases."""
    a, b, missing = f"{db}_REST1", f"{db}_REST2", f"{db}_REST3"
    for number, name in enumerate((a, b, missing), 1):
        rec.hide(name, f"REC_REST{number}")
    schemas = f"databases/{db}/schemas"
    for number, name in enumerate((a, b, missing), 1):
        rec.hide(f"{name}_S", f"REC_S{number}")
    tables = f"databases/{db}/schemas/PUBLIC/tables"
    for number, name in enumerate((a, missing), 1):
        rec.hide(f"{name}_T", f"REC_T{number}")
    columns = [
        {"name": "I", "datatype": "int", "nullable": False},
        {"name": "S", "datatype": "varchar(20)", "default": "'x'", "comment": "recorded"},
    ]
    table = {"name": f"{a}_T", "columns": columns, "constraints": [{"constraint_type": "PRIMARY KEY", "column_names": ["I"]}]}
    views = f"databases/{db}/schemas/PUBLIC/views"
    for number, name in enumerate((a, missing), 1):
        rec.hide(f"{name}_V", f"REC_V{number}")
    view = {"name": f"{a}_V", "columns": [{"name": "I", "comment": "recorded"}], "query": "SELECT 1"}
    stages = f"databases/{db}/schemas/PUBLIC/stages"
    for number, name in enumerate((a, missing), 1):
        rec.hide(f"{name}_G", f"REC_G{number}")
    rec.hide(f"{missing}_W", "REC_W3")
    tasks = f"databases/{db}/schemas/PUBLIC/tasks"
    for number, name in enumerate((a, missing), 1):
        rec.hide(f"{name}_K", f"REC_K{number}")
    # A task is made suspended and none is resumed, so it never runs.
    task = {"name": f"{a}_K", "definition": "SELECT 1"}
    if rec.conn.warehouse:
        rec.hide(rec.conn.warehouse, "REC_WH")
        task["warehouse"] = rec.conn.warehouse
    stage = {"name": f"{a}_G", "comment": "recorded"}
    rec.hide(f"{db}_REST", "REC_REST")
    mine = f"like={db}_REST%25"
    # The roles that may be named: those of every account, and the connection's,
    # which the driver replaces.
    roles = frozenset((*system_roles, *(name.upper() for name, shown in rec.names.items() if shown.startswith("ROLE_"))))
    failed = 0
    requests: list[tuple[str, str, dict[str, Any] | None]] = [
        ("POST", "databases", {"name": a, "comment": "recorded"}),
        ("POST", "databases?kind=transient", {"name": b}),
        ("POST", "databases", {"name": a}),
        ("POST", "databases?createMode=ifNotExists", {"name": a}),
        ("POST", "databases?createMode=orReplace", {"name": a}),
        ("GET", f"databases/{a}", None),
        ("GET", f"databases/{missing}", None),
        ("GET", f"databases?{mine}", None),
        ("GET", f"databases?{mine}&showLimit=1", None),
        ("GET", f"databases?{mine}&showLimit=1&fromName={a}", None),
        ("GET", f"databases?{mine}&showLimit=0", None),
        ("GET", "databases?like=" + missing, None),
        ("POST", "databases", {}),
        ("DELETE", f"databases/{missing}", None),
        ("DELETE", f"databases/{missing}?ifExists=true", None),
        ("DELETE", f"databases/{a}", None),
        ("DELETE", f"databases/{b}?restrict=true", None),
        ("POST", schemas, {"name": f"{a}_S", "comment": "recorded"}),
        ("POST", f"{schemas}?kind=transient", {"name": f"{b}_S"}),
        ("POST", schemas, {"name": f"{a}_S"}),
        ("GET", f"{schemas}/{a}_S", None),
        ("GET", f"{schemas}/{missing}_S", None),
        ("GET", f"{schemas}?{mine}&showLimit=1", None),
        ("GET", f"databases/{missing}/schemas", None),
        ("DELETE", f"{schemas}/{missing}_S", None),
        ("DELETE", f"{schemas}/{missing}_S?ifExists=true", None),
        ("DELETE", f"{schemas}/{a}_S", None),
        ("DELETE", f"{schemas}/{b}_S?restrict=true", None),
        ("POST", f"{tables}?copyGrants=false", table),
        ("POST", tables, table),
        ("GET", f"{tables}/{a}_T", None),
        ("GET", f"{tables}/{missing}_T", None),
        ("GET", f"{tables}?{mine}&showLimit=1", None),
        ("GET", f"{tables}?{mine}&deep=true", None),
        ("DELETE", f"{tables}/{missing}_T", None),
        ("DELETE", f"{tables}/{missing}_T?ifExists=true", None),
        ("DELETE", f"{tables}/{a}_T", None),
        ("POST", views, view),
        ("POST", views, view),
        ("GET", f"{views}/{a}_V", None),
        ("GET", f"{views}/{missing}_V", None),
        ("GET", f"{views}?{mine}&showLimit=1", None),
        ("DELETE", f"{views}/{missing}_V", None),
        ("DELETE", f"{views}/{missing}_V?ifExists=true", None),
        ("DELETE", f"{views}/{a}_V", None),
        ("POST", stages, stage),
        ("POST", stages, stage),
        ("GET", f"{stages}/{a}_G", None),
        ("GET", f"{stages}/{missing}_G", None),
        ("GET", f"{stages}?{mine}&showLimit=1", None),
        ("DELETE", f"{stages}/{missing}_G", None),
        ("DELETE", f"{stages}/{missing}_G?ifExists=true", None),
        ("DELETE", f"{stages}/{a}_G", None),
        ("POST", tasks, task),
        ("POST", tasks, task),
        ("GET", f"{tasks}/{a}_K", None),
        ("GET", f"{tasks}/{missing}_K", None),
        ("GET", f"{tasks}?{mine}&showLimit=1", None),
        ("DELETE", f"{tasks}/{missing}_K", None),
        ("DELETE", f"{tasks}/{missing}_K?ifExists=true", None),
        ("DELETE", f"{tasks}/{a}_K", None),
        # Read only: a warehouse belongs to the account.
        ("GET", f"warehouses/{missing}_W", None),
        ("GET", f"warehouses?like={missing}_W", None),
        ("DELETE", f"warehouses/{missing}_W", None),
        ("DELETE", f"warehouses/{missing}_W?ifExists=true", None),
    ]
    for method, path, body in requests:
        line: dict[str, Any] = {"method": method, "path": path, "sent": body}
        try:
            line.update(call(rec.conn, method, path, body, roles, f"{db}_REST"))
        except OSError as e:
            # Its text can hold the host, so only its kind is kept.
            line["failed"] = type(e).__name__
            failed += 1
        rec.write("rest", line)
    if failed:
        # The recording is not complete, and the driver has to say so.
        print(f"{failed} of {len(requests)} requests got no answer", file=sys.stderr)
        raise Lost("the REST API did not answer")
