"""Starts the snowmock binary once per test session and copies the dbt project
to a scratch directory, where dbt writes its target and logs.

The binary is taken from SNOWMOCK_BIN, or target/debug/snowmock at the repo
root (build it first with `cargo build -p snowmock-server`).
"""

import datetime
import os
import shutil
import socket
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

import pytest
import snowflake.connector

HERE = Path(__file__).resolve().parents[1]
REPO = HERE.parents[1]


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def day(days_ago: int) -> datetime.date:
    """The UTC date as it was when the tests started, less `days_ago` days."""
    return TODAY - datetime.timedelta(days=days_ago)


TODAY = datetime.datetime.now(datetime.timezone.utc).date()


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
    env = {**os.environ, "SNOWMOCK_LOG": os.environ.get("SNOWMOCK_LOG", "warn")}
    proc = subprocess.Popen([binary, "--host", "127.0.0.1", "--port", str(port), "--log-format", "pretty"], env=env)
    try:
        _wait_for_health(f"http://127.0.0.1:{port}/healthz", proc)
        yield port
    finally:
        proc.terminate()
        proc.wait(timeout=10)


@pytest.fixture(scope="session")
def cursor(port):
    with snowflake.connector.connect(
        account="snowmock",
        user="tester",
        # snowmock accepts any credentials; this is not a secret.
        password=os.environ.get("SNOWMOCK_PASSWORD", "tester"),
        host="127.0.0.1",
        port=port,
        protocol="http",
        login_timeout=10,
        enable_server_session_keep_alive_auto_detection=False,
    ) as connection:
        cur = connection.cursor()
        # What dbt expects to be there.
        cur.execute("create database DBT")
        cur.execute("create role READER")
        # The source of the microbatch model: two rows on the first day, none
        # on the next, one yesterday and one today.
        cur.execute("create schema DBT.RAW")
        cur.execute("create table DBT.RAW.EVENTS (id int, happened_on date)")
        for row, days_ago in [(1, 3), (2, 3), (3, 1), (4, 0)]:
            cur.execute(f"insert into DBT.RAW.EVENTS values ({row}, '{day(days_ago)}')")
        yield cur


@pytest.fixture(scope="session")
def dbt(port, cursor, tmp_path_factory):
    """Runs a dbt command in the copied project and returns its output."""
    project = tmp_path_factory.mktemp("dbt") / "project"
    shutil.copytree(HERE / "project", project)
    env = {
        **os.environ,
        "DBT_PROFILES_DIR": str(project),
        "DO_NOT_TRACK": "1",
        "SNOWMOCK_PORT": str(port),
        "SNOWMOCK_MICRO_BEGIN": str(day(3)),
    }
    executable = Path(sys.executable).with_name("dbt")

    def run(*arguments):
        done = subprocess.run(
            [executable, *arguments], cwd=project, env=env, capture_output=True, text=True, timeout=600
        )
        output = done.stdout + done.stderr
        assert done.returncode == 0, output
        # dbt only warns when it can't find the new columns of a model.
        assert "Could not read any columns" not in output, output
        return output

    run.project = project
    return run
