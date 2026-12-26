"""Starts the snowmock binary once per test session, on a free port.

The binary is taken from SNOWMOCK_BIN, or target/debug/snowmock at the repo
root (build it first with `cargo build -p snowmock-server`).
"""

import os
import secrets
import socket
import subprocess
import time
import urllib.request
from pathlib import Path

import pytest
from snowflake.snowpark import Session

REPO = Path(__file__).resolve().parents[3]


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _wait_for_health(url: str, proc: subprocess.Popen, timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"snowmock exited early with code {proc.returncode}")
        try:
            with urllib.request.urlopen(url, timeout=1) as res:
                if res.status == 200:
                    return
        except OSError:
            pass  # not listening yet
        time.sleep(0.1)
    raise RuntimeError(f"snowmock did not become healthy at {url}")


@pytest.fixture(scope="session")
def snowmock_port():
    binary = Path(os.environ.get("SNOWMOCK_BIN", REPO / "target" / "debug" / "snowmock"))
    if not binary.exists():
        pytest.exit(f"snowmock binary not found at {binary}; run `cargo build -p snowmock-server` or set SNOWMOCK_BIN")
    port = _free_port()
    env = {**os.environ, "SNOWMOCK_LOG": os.environ.get("SNOWMOCK_LOG", "warn")}
    proc = subprocess.Popen(
        [binary, "--host", "127.0.0.1", "--port", str(port), "--log-format", "pretty"],
        env=env,
    )
    try:
        _wait_for_health(f"http://127.0.0.1:{port}/healthz", proc)
        yield port
    finally:
        proc.terminate()
        proc.wait(timeout=10)


@pytest.fixture(scope="session")
def options(snowmock_port):
    """Connection parameters, as an application gives them to Snowpark."""
    return {
        "account": "snowmock",
        "user": "tester",
        # snowmock accepts any password; one is made up for each run.
        "password": secrets.token_hex(8),
        "host": "127.0.0.1",
        "port": snowmock_port,
        "protocol": "http",
        "login_timeout": 10,
    }


@pytest.fixture
def session(options, request):
    """A session in a database of the test's own, with a warehouse."""
    with Session.builder.configs(options).create() as s:
        database = f"DB_{abs(hash(request.node.nodeid))}"
        for statement in (
            f"create or replace database {database}",
            f"use database {database}",
            "create schema s",
            "use schema s",
            "create warehouse if not exists wh",
            "use warehouse wh",
        ):
            s.sql(statement).collect()
        yield s


@pytest.fixture
def emp(session):
    session.sql("create table emp (id int, name string, dept string, sal number(10, 2))").collect()
    session.sql(
        "insert into emp values (1, 'a', 'x', 100), (2, 'b', 'x', 200), (3, 'c', 'y', 300), (4, null, 'y', null)"
    ).collect()
    return session.table("emp")
