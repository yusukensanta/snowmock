"""Starts the snowmock binary once per test session, on a free port.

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
import snowflake.connector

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
def connect(snowmock_port):
    """Returns a function that opens a connection; keyword arguments override the defaults."""

    def _connect(**overrides):
        options = {
            "account": "snowmock",
            "user": "tester",
            # snowmock accepts any credentials; this is not a secret.
            "password": os.environ.get("SNOWMOCK_PASSWORD", "tester"),
            "host": "127.0.0.1",
            "port": snowmock_port,
            "protocol": "http",
            "login_timeout": 10,
            # Always log out on close (the connector warns that its default will change).
            "enable_server_session_keep_alive_auto_detection": False,
        }
        options.update(overrides)
        return snowflake.connector.connect(**options)

    return _connect


@pytest.fixture
def conn(connect):
    with connect() as c:
        yield c
