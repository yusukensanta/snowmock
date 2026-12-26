"""Starts the snowmock binary once per test session, and makes engines for it.

The binary is taken from SNOWMOCK_BIN, or target/debug/snowmock at the repo
root (build it first with `cargo build -p snowmock-server`).
"""

import os
import socket
import subprocess
import time
import urllib.request
from pathlib import Path

import pytest
import sqlalchemy as sa
from alembic.ddl.impl import DefaultImpl
from snowflake.sqlalchemy import URL

REPO = Path(__file__).resolve().parents[3]


# Alembic has no Snowflake implementation of its own: a project that uses both
# declares one, as here.
class SnowflakeImpl(DefaultImpl):
    __dialect__ = "snowflake"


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
def make_engine(snowmock_port):
    """Returns a function that makes an engine for a database."""

    def _make(database: str | None = None, schema: str | None = None) -> sa.Engine:
        names = {k: v for k, v in (("database", database), ("schema", schema)) if v}
        url = URL(
            account="snowmock",
            user="tester",
            # snowmock accepts any credentials; this is not a secret.
            password=os.environ.get("SNOWMOCK_PASSWORD", "tester"),
            host="127.0.0.1",
            port=snowmock_port,
            **names,
        )
        # The dialect takes the protocol here and not in the URL.
        return sa.create_engine(
            url,
            connect_args={
                "protocol": "http",
                "login_timeout": 10,
                "enable_server_session_keep_alive_auto_detection": False,
            },
        )

    return _make


@pytest.fixture
def engine(request, make_engine):
    """An engine on an empty database of the test's own."""
    database = request.node.name.upper().replace("[", "_").replace("]", "")
    setup = make_engine()
    with setup.begin() as c:
        c.exec_driver_sql(f"create or replace database {database}")
    setup.dispose()
    made = make_engine(database, "PUBLIC")
    yield made
    made.dispose()
