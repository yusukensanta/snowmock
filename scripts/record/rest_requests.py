"""The `rest` part of driver.py: what the REST API (`/api/v2`) answers, which
SQL can't show (#1214): HTTP status codes, the bodies of errors, the headers that
page a list, and what `createMode` and `ifExists` answer.

The requests carry the session token of the connection; it is not written, and
neither is the host. Of an answer only its status, the headers in `HEADERS` and
the fields in `KEPT` are written, with ids replaced. A field that isn't in the
list is named, and its value is not written.
"""

from __future__ import annotations

import json
import re
import urllib.error
import urllib.request
from typing import Any

# The fields of a database, of a status and of an error.
KEPT = frozenset((
    "created_on", "name", "kind", "is_default", "is_current", "origin", "owner", "comment", "options",
    "retention_time", "dropped_on", "budget", "owner_role_type", "data_retention_time_in_days",
    "default_ddl_collation", "log_level", "max_data_extension_time_in_days", "suspend_task_after_num_failures",
    "trace_level", "status", "message", "code", "error_code", "sqlstate", "request_id",
))  # fmt: skip

HEADERS = ("Content-Type", "Link", "Location")

ID = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", re.IGNORECASE)
ORIGIN = re.compile(r"https?://[^/>\s\"]+")


def without_ids(text: str) -> str:
    """`text` without query and request ids, and without the scheme and host of a URL."""
    return ID.sub("<id>", ORIGIN.sub("", text))


def kept(value: Any) -> Any:
    if isinstance(value, list):
        return [kept(v) for v in value]
    if isinstance(value, dict):
        return {k: kept(v) if k in KEPT else "<not kept>" for k, v in value.items()}
    return without_ids(value) if isinstance(value, str) else value


def call(conn: Any, method: str, path: str, body: dict[str, Any] | None = None) -> dict[str, Any]:
    """Sends one request and returns what of the answer is written."""
    request = urllib.request.Request(
        f"{conn._protocol}://{conn.host}:{conn.port}/api/v2/{path}",
        data=None if body is None else json.dumps(body).encode(),
        method=method,
        headers={
            "Authorization": f'Snowflake Token="{conn.rest.token}"',
            "Accept": "application/json",
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=120) as answer:
            status, headers, raw = answer.status, answer.headers, answer.read()
    except urllib.error.HTTPError as e:
        status, headers, raw = e.code, e.headers, e.read()
    line: dict[str, Any] = {
        "status": status,
        "headers": {name: without_ids(headers[name]) for name in HEADERS if headers.get(name)},
    }
    try:
        line["body"] = kept(json.loads(raw))
    except ValueError:
        # Not JSON: a page of a proxy, say, which can name anything.
        line["body_length"] = len(raw)
    return line


def rest(rec: Any, db: str) -> None:
    """The requests about databases. `db` names the two that are made and dropped."""
    a, b, missing = f"{db}_REST1", f"{db}_REST2", f"{db}_REST3"
    for number, name in enumerate((a, b, missing), 1):
        rec.hide(name, f"REC_REST{number}")
    rec.hide(f"{db}_REST", "REC_REST")
    mine = f"like={db}_REST%25"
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
    ]
    for method, path, body in requests:
        line: dict[str, Any] = {"method": method, "path": path, "sent": body}
        try:
            line.update(call(rec.conn, method, path, body))
        except OSError as e:
            # Its text can hold the host, so only its kind is kept.
            line["failed"] = type(e).__name__
        rec.write("rest", line)
