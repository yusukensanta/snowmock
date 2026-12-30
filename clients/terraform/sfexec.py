#!/usr/bin/env python3
"""Runs SQL statements against snowmock the way drivers do (gzip JSON over HTTP).

Used by run.sh to change objects *outside* Terraform. Standard library only.
Usage: sfexec.py <port> <sql> [<sql> ...]
"""

import gzip
import json
import os
import sys
import urllib.request


def send(port, path, token=None, body=None):
    """Sends `body`, or asks `path` when there is none."""
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", headers={"Accept": "application/json"})
    if body is not None:
        req.data = gzip.compress(json.dumps(body).encode())
        req.add_header("Content-Type", "application/json")
        req.add_header("Content-Encoding", "gzip")
    if token:
        req.add_header("Authorization", f'Snowflake Token="{token}"')
    # Longer than the server holds a request.
    with urllib.request.urlopen(req, timeout=60) as res:
        return json.load(res)


def post(port, path, body, token=None):
    out = send(port, path, token, body)
    # A statement that still runs: its result is asked for.
    while out.get("code") == "333334":
        out = send(port, out["data"]["getResultUrl"], token)
    if not out.get("success"):
        sys.exit(f"{path}: {out.get('code')} {out.get('message')}")
    return out["data"]


def main():
    port, statements = sys.argv[1], sys.argv[2:]
    login = {"data": {"LOGIN_NAME": "sfexec", "PASSWORD": os.environ.get("SNOWFLAKE_PASSWORD", ""), "ACCOUNT_NAME": "E2E"}}
    token = post(port, "/session/v1/login-request?requestId=1", login)["token"]
    for i, sql in enumerate(statements, start=2):
        data = post(port, f"/queries/v1/query-request?requestId={i}", {"sqlText": sql}, token)
        print(f"ok: {sql} -> {data.get('rowset')}")


if __name__ == "__main__":
    main()
