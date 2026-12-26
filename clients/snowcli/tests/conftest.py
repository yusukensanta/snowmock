"""Starts the snowmock binary once per test session and gives each test a `snow`
command that is configured to connect to it.

The binary is taken from SNOWMOCK_BIN, or target/debug/snowmock at the repo
root (build it first with `cargo build -p snowmock-server`).
"""

import json
import os
import secrets
import socket
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
# The `snow` of this environment, not one that is on PATH.
SNOW = Path(sys.executable).with_name("snow")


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
def port():
    binary = Path(os.environ.get("SNOWMOCK_BIN", REPO / "target" / "debug" / "snowmock"))
    if not binary.exists():
        pytest.exit(f"snowmock binary not found at {binary}; run `cargo build -p snowmock-server` or set SNOWMOCK_BIN")
    port = _free_port()
    proc = subprocess.Popen([binary, "--host", "127.0.0.1", "--port", str(port)], env=os.environ)
    try:
        _wait_for_health(f"http://127.0.0.1:{port}/healthz", proc)
        yield port
    finally:
        proc.terminate()
        proc.wait(timeout=10)


class Snow:
    def __init__(self, home: Path, work: Path):
        self.work = work
        self.env = {
            **os.environ,
            "SNOWFLAKE_HOME": str(home),
            # snowmock accepts any password; none is written anywhere.
            "SNOWFLAKE_CONNECTIONS_SNOWMOCK_PASSWORD": secrets.token_hex(8),
            "NO_PROXY": "127.0.0.1",
            "no_proxy": "127.0.0.1",
        }

    def run(self, *args: str, stdin: str | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            [SNOW, *args], cwd=self.work, env=self.env, input=stdin, capture_output=True, text=True, timeout=120
        )

    def __call__(self, *args: str, stdin: str | None = None) -> str:
        done = self.run(*args, stdin=stdin)
        assert done.returncode == 0, f"snow {' '.join(args)}\n{done.stdout}{done.stderr}"
        return done.stdout

    def json(self, *args: str):
        return json.loads(self(*args, "--format", "json"))

    def sql(self, query: str):
        return self.json("sql", "-q", query)


@pytest.fixture
def snow(port, tmp_path, request) -> Snow:
    """`snow` with a database of this test's own as `db` and a schema `s` in it."""
    home, work = tmp_path / "home", tmp_path / "work"
    home.mkdir()
    work.mkdir()
    config = home / "config.toml"
    config.write_text(
        'default_connection_name = "snowmock"\n'
        # No look for a newer version on the internet.
        "[cli]\nignore_new_version_warning = true\n"
        "[cli.logs]\nsave_logs = false\n"
        "[connections.snowmock]\n"
        'account = "snowmock"\nuser = "tester"\n'
        f'host = "127.0.0.1"\nport = {port}\nprotocol = "http"\n'
    )
    config.chmod(0o600)  # snow refuses a config that others can read
    snow = Snow(home, work)
    snow.db = f"snowcli_{secrets.token_hex(4)}"
    snow("sql", "-q", f"create database {snow.db}; create schema {snow.db}.s")
    yield snow
    snow("sql", "-q", f"drop database {snow.db}")
