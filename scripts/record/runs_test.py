"""Holds record.py, driver.py and milestones.py to what they do on an account:

    python3 scripts/record/runs_test.py            compares with expected_runs/
    python3 scripts/record/runs_test.py --write    writes expected_runs/ again
    python3 scripts/record/runs_test.py --against <another scripts/record>
                                                   compares two versions, also over all cases

Each run is one with the stand-in of stand_in.py: no account, no connector. What is compared
is every login and statement in its order, what the script prints, its exit status, the file
it writes, and what it leaves on the account, also after a signal, a lost connection or a
refused statement. After a change that is meant, read the difference of the written files:
each line more or less is a statement that an account gets or doesn't get.
"""

from __future__ import annotations

import difflib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, NamedTuple

HERE = Path(__file__).resolve().parent
EXPECTED = HERE / "expected_runs"

ROUND = """-- case: small.values
CREATE TABLE t (id INT);
SELECT 'TYPED';
--@ volatile
SELECT 'NAMES', 2;
SELECT * FROM no_such_table WHERE db = '{{DB}}';
-- case: small.session
ALTER SESSION SET WEEK_START = 1, TIMEZONE = 'Asia/Tokyo';
BEGIN;
SELECT 'boom' FROM t;
"""
LOST = "-- case: small.lost\n" + "SELECT 'boom' FROM t;\n" * 25
MILESTONE = """-- case: small.values
CREATE TABLE t (id INT);
SELECT 'TYPED';
SELECT 'NAMES' FROM t;
SELECT * FROM no_such_table;
-- case: small.sessions
BEGIN;
--@ session=b background=yes
SELECT 'boom' FROM t;
--@ session=b wait=5
ALTER SESSION SET LOCK_TIMEOUT = 5;
--@ until=9
SELECT 'NO_ROWS' FROM t;
CREATE WAREHOUSE REC_WH_TWO;
USE ROLE REC_ROLE_A;
GRANT SELECT ON TABLE t TO ROLE OWNER_ROLE;
"""
LEFT_IN = """-- case: small.left
SHOW ROLES;
DESCRIBE USER THE_USER;
SELECT 'AN_IP' FROM t;
"""
WRONG = "-- case: small.wrong\nDROP DATABASE rec_db;\n"


class Run(NamedTuple):
    name: str
    arguments: str
    cases: str = ""
    # For stand_in.py.
    goes_wrong: dict[str, Any] = {}
    environment: dict[str, str] = {}
    # The output file is there already.
    exists: bool = False


def signals(*names_and_texts: str) -> dict[str, Any]:
    return {"signals": [one.split(" ", 1) for one in names_and_texts]}


RECORD, DRIVER, MILESTONES = "record.py --connection trial", "driver.py --connection trial --part session", "milestones.py m4 --connection trial"
SIGNALS = ("SIGINT", "SIGTERM", "SIGHUP", "CLOSED+SIGHUP")
RUNS = {
    "record": [
        Run("plain", RECORD, ROUND),
        Run("dry run", "record.py --dry-run", ROUND),
        Run("one case", RECORD + " --only small.session --statement-timeout 7", ROUND),
        Run("the connection of the environment", "record.py", ROUND, {}, {"SNOWFLAKE_ACCOUNT": "env", "SNOWFLAKE_USER": "me", "SNOWFLAKE_PRIVATE_KEY_FILE_PWD": "pass"}),
        Run("the default connection, with a passphrase", "record.py", ROUND, {}, {"SNOWFLAKE_DEFAULT_CONNECTION_NAME": "other", "PRIVATE_KEY_PASSPHRASE": "pass"}),
        Run("a local snowmock", "record.py --host 127.0.0.1 --port 1 --out out.jsonl", ROUND),
        Run("a local snowmock without --out", "record.py --host 127.0.0.1", ROUND),
        Run("a file that exists", RECORD + " --out out.jsonl", ROUND, exists=True),
        Run("a file that exists, with --force", RECORD + " --out out.jsonl --force", ROUND, exists=True),
        Run("a larger warehouse", RECORD, ROUND, {"size": "Small"}),
        Run("a larger warehouse that is allowed", RECORD + " --any-warehouse-size", ROUND, {"size": "Small"}),
        Run("a larger warehouse beside one with almost its name", RECORD, ROUND, {"size": "Large", "other_size": "X-Small"}),
        Run("no warehouse", RECORD, ROUND, {"warehouse": None}),
        Run("a warehouse whose size can't be read", RECORD, ROUND, {"refused": ["SHOW WAREHOUSES"]}),
        Run("a warehouse that can't run", RECORD, ROUND, {"refused": ["SELECT COUNT(*) FROM TABLE(GENERATOR"]}),
        Run("the database is refused", RECORD, ROUND, {"refused": ["CREATE DATABASE"]}),
        Run("the drop is refused", RECORD, ROUND, {"refused": ["DROP DATABASE"]}),
        Run("the connection is lost", RECORD, LOST, {"lost": "boom"}),
        Run("the connection is gone", RECORD, LOST, {"gone": "boom"}),
        Run("the connection is gone, and no other to have", RECORD, LOST, {"gone": "boom", "logins": 1}),
        *(Run(f"{s} in a statement", RECORD, ROUND, signals(f"{s} 'boom'")) for s in SIGNALS),
        Run("two signals at once", RECORD, ROUND, signals("SIGINT+SIGTERM 'boom'")),
        *(Run(f"{s} when the database is made", RECORD, ROUND, signals(f"{s} CREATE DATABASE")) for s in SIGNALS),
        *(Run(f"{s} again in the clean-up", RECORD, ROUND, signals("SIGINT 'boom'", f"{s} ROLLBACK")) for s in SIGNALS),
    ],
    "driver": [
        Run("plain", DRIVER),
        Run("grants", "driver.py --connection trial --part grants"),
        Run("stages", "driver.py --connection trial --part stages"),
        Run("a system role", DRIVER, "", {"role": "ACCOUNTADMIN"}),
        Run("a role that needs quotes", "driver.py --connection trial --part grants", "", {"role": "Big Role"}),
        Run("a local snowmock", "driver.py --host 127.0.0.1 --part session --out out.jsonl"),
        Run("a file that exists", "driver.py --connection trial --part session --out out.jsonl", exists=True),
        Run("a larger warehouse", DRIVER, "", {"size": "Small"}),
        Run("a larger warehouse that is allowed", DRIVER + " --any-warehouse-size", "", {"size": "Small"}),
        Run("a name that can't be read", DRIVER, "", {"refused": ["SELECT CURRENT_ORGANIZATION_NAME"]}),
        Run("the drop is refused", DRIVER, "", {"refused": ["DROP DATABASE"]}),
        Run("the second login fails", DRIVER, "", {"logins": 1}),
        Run("the connection is gone in the clean-up", DRIVER, "", {"gone": "USE ROLE"}),
        Run("the connection is gone in the clean-up, and no other to have", DRIVER, "", {"gone": "DROP DATABASE", "logins": 2}),
        *(Run(f"{s} in a statement", DRIVER, "", signals(f"{s} CREATE TABLE c")) for s in SIGNALS),
        # `uv run` in a shell: each of them passes one on.
        Run("a closed terminal that sends two", DRIVER, "", signals("CLOSED+SIGHUP CREATE TABLE c", "SIGHUP USE ROLE")),
        Run("two signals at once", DRIVER, "", signals("SIGINT+SIGTERM CREATE TABLE c")),
        *(Run(f"{s} when the database is made", DRIVER, "", signals(f"{s} CREATE DATABASE")) for s in SIGNALS),
        *(Run(f"{s} again in the clean-up", "driver.py --connection trial --part grants", "", signals("SIGINT CREATE TABLE", f"{s} DROP DATABASE")) for s in SIGNALS),
    ],
    "milestones": [
        Run("plain", MILESTONES, MILESTONE),
        Run("dry run", "milestones.py m4 --dry-run", MILESTONE),
        Run("one case", MILESTONES + " --only small.values --statement-timeout 7", MILESTONE),
        Run("a local snowmock", "milestones.py m4 --host 127.0.0.1 --out out.jsonl", MILESTONE),
        Run("a local snowmock, quick", "milestones.py m4 --host 127.0.0.1 --quick --out out.jsonl", MILESTONE),
        Run("quick on an account", MILESTONES + " --quick", MILESTONE),
        Run("a file that exists", MILESTONES + " --out out.jsonl", MILESTONE, exists=True),
        Run("a name that isn't of the run", MILESTONES, WRONG),
        Run("names left in the output", MILESTONES, LEFT_IN),
        Run("a role that needs quotes", MILESTONES, MILESTONE, {"role": "Big Role"}),
        Run("no role", MILESTONES, MILESTONE, {"role": None}),
        Run("the monitor is refused", MILESTONES, MILESTONE, {"refused": ["CREATE RESOURCE MONITOR"]}),
        Run("the warehouse is refused", MILESTONES, MILESTONE, {"refused": ["CREATE WAREHOUSE"]}),
        Run("the time limit is refused", MILESTONES, MILESTONE, {"refused": ["ALTER SESSION SET STATEMENT_TIMEOUT"]}),
        Run("a kind that can't be listed", MILESTONES, MILESTONE, {"refused": ["SHOW USERS"]}),
        Run("no kind can be listed", MILESTONES, MILESTONE, {"refused": [f"SHOW {k}S LIKE" for k in ("WAREHOUSE", "DATABASE", "ROLE", "USER", "RESOURCE MONITOR", "INTEGRATION")]}),
        Run("the drop is refused", MILESTONES, MILESTONE, {"refused": ["DROP WAREHOUSE"]}),
        Run("the second session can't log in", MILESTONES, MILESTONE, {"logins": 1}),
        Run("the clean-up can't log in", MILESTONES, MILESTONE, {"logins": 2}),
        Run("the connection is lost", MILESTONES, LOST, {"lost": "boom"}),
        Run("the connection is gone", MILESTONES, LOST, {"gone": "boom"}),
        Run("the connection is gone, and no other to have", MILESTONES, LOST, {"gone": "boom", "logins": 1}),
        *(Run(f"{s} in a statement", MILESTONES, MILESTONE, signals(f"{s} 'boom'")) for s in SIGNALS),
        Run("a closed terminal that sends two", MILESTONES, MILESTONE, signals("CLOSED+SIGHUP 'boom'", "SIGHUP ROLLBACK")),
        Run("two signals at once", MILESTONES, MILESTONE, signals("SIGINT+SIGTERM 'boom'")),
        *(Run(f"{s} when the warehouse is made", MILESTONES, MILESTONE, signals(f"{s} CREATE WAREHOUSE")) for s in SIGNALS),
        *(Run(f"{s} again in the clean-up", MILESTONES, MILESTONE, signals("SIGINT 'boom'", f"{s} ROLLBACK", f"{s} DROP WAREHOUSE")) for s in SIGNALS),
    ],
}

# What differs from run to run, and what Python writes in another way in another version.
DIFFERS = [
    (re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?\+00:00"), "<time>"),
    (re.compile(r"\d{4}-\d\d-\d\d(?=-(round|driver|m)\w*\.jsonl)"), "<date>"),
    (re.compile(r"(?<=<tmp>/)tmp\w{8}\b"), "<random>"),
    (re.compile(r'"python": "[^"]*"'), '"python": "<version>"'),
    (re.compile(r"^usage:.*?(?=^\S+: error)", re.MULTILINE | re.DOTALL), ""),
    (re.compile(r"^Traceback .*?^(?=\w)", re.MULTILINE | re.DOTALL), "Traceback ...\n"),
]


def left(trace: str) -> list[str]:
    """What the run made in the account and didn't drop."""
    there: list[str] = []
    for verb, kind, name in re.findall(r"^\d+ ok +(CREATE|DROP) (WAREHOUSE|DATABASE|ROLE|USER|RESOURCE MONITOR|INTEGRATION) (?:IF EXISTS )?(\w+)", trace, re.MULTILINE):
        there = [o for o in there if o != f"{kind} {name}"] + ([f"{kind} {name}"] if verb == "CREATE" else [])
    return there


def play(scripts: Path, run: Run, own_cases: bool = False) -> str:
    """A run of the scripts in `scripts`, as text."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        record = root / "scripts" / "record"
        shutil.copytree(scripts, record, ignore=shutil.ignore_patterns("__pycache__", "expected_runs", *([] if own_cases else ["cases"])))
        shutil.copy(HERE / "stand_in.py", record / "stand_in.py")
        if not own_cases:
            for directory in ("round1", "m4"):
                (record / "cases" / directory).mkdir(parents=True)
                (record / "cases" / directory / "10_small.sql").write_text(run.cases or ROUND, encoding="utf-8")
        script, *arguments = run.arguments.split()
        if run.exists:
            (root / "out.jsonl").write_text("old\n", encoding="utf-8")
        trace = root / "trace"
        trace.touch()
        environment = {
            "PATH": os.environ["PATH"], "HOME": tmp, "SNOWFLAKE_HOME": tmp, "TMPDIR": tmp, "PYTHONDONTWRITEBYTECODE": "1",
            "STAND_IN": json.dumps(run.goes_wrong), "STAND_IN_TRACE": str(trace), **run.environment,
        }  # fmt: skip
        done = subprocess.run(
            [sys.executable, str(record / "stand_in.py"), str(record / script), *arguments],
            cwd=root, env=environment, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=300,
        )  # fmt: skip
        statements = trace.read_text(encoding="utf-8")
        files = ""
        for file in sorted(root.glob("**/*.jsonl")):
            lines = file.read_text(encoding="utf-8").splitlines()
            # The lines are the same as without the fault, up to the last ones.
            if run.goes_wrong.keys() - {"role", "size", "other_size"}:
                lines = [f"{len(lines)} lines, the last:", *lines[-1:]]
            files += "\n".join([f"--- {file.relative_to(root)}", *lines, ""])
        text = (
            f"=== {run.name}: {run.arguments}\n--- the account gets\n{statements}"
            f"--- left on the account\n{''.join(f'{one}{chr(10)}' for one in left(statements))}"
            f"--- exit status\n{done.returncode}\n--- printed\n{done.stdout}--- printed as errors\n{done.stderr}{files}\n"
        )
        for pattern, shown in ((re.compile(re.escape(str(root))), "<tmp>"), *DIFFERS):
            text = pattern.sub(shown, text)
        return text


def all_of(scripts: Path, runs: list[Run], own_cases: bool = False) -> str:
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        return "".join(pool.map(lambda run: play(scripts, run, own_cases), runs))


# Over the cases of this directory, which change too often to hold what they send in a file.
EVERY_CASE = [
    *(Run(f"round {n}", f"record.py --connection trial --round {n}{dry}") for n in (1, 2) for dry in ("", " --dry-run")),
    *(Run(m, f"milestones.py {m} --connection trial{dry}") for m in ("m4", "m5", "m6", "m7") for dry in ("", " --dry-run")),
    *(Run(part, f"driver.py --connection trial --part {part}") for part in ("stages", "session", "binds", "typed-binds", "staged-binds", "grants")),
]


class Runs(unittest.TestCase):
    maxDiff = None

    def hold(self, script: str) -> None:
        expected = (EXPECTED / f"{script}.txt").read_text(encoding="utf-8").splitlines()
        got = all_of(HERE, RUNS[script]).splitlines()
        found = "\n".join(difflib.unified_diff(expected, got, "expected", "got", lineterm="", n=8))
        if found:
            self.fail(f"{script}.py does something else than expected_runs/{script}.txt says:\n{found}")

    def test_record(self) -> None:
        self.hold("record")

    def test_driver(self) -> None:
        self.hold("driver")

    def test_milestones(self) -> None:
        self.hold("milestones")


def against(other: Path) -> int:
    """Prints where the scripts in `other` and these differ. The cases are each one's own."""
    different = 0
    for run, own_cases in [*((run, False) for runs in RUNS.values() for run in runs), *((run, True) for run in EVERY_CASE)]:
        before, after = (play(scripts, run, own_cases) for scripts in (other, HERE))
        sent = len(re.findall(r"^\d+ (?:ok|failed|lost) ", after, re.MULTILINE))
        found = list(difflib.unified_diff(before.splitlines(), after.splitlines(), "before", "after", lineterm="", n=2))
        different += bool(found)
        print(f"{'DIFFERENT' if found else 'the same '}  {sent:>5} statements, {len(after):>8} bytes  {run.arguments.split('.')[0]}: {run.name}", *found, sep="\n")
    print(f"{different} runs differ")
    return 1 if different else 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--write"]:
        EXPECTED.mkdir(exist_ok=True)
        for script, runs in RUNS.items():
            (EXPECTED / f"{script}.txt").write_text(all_of(HERE, runs), encoding="utf-8")
    elif sys.argv[1:2] == ["--against"]:
        sys.exit(against(Path(sys.argv[2]).resolve()))
    else:
        unittest.main()
