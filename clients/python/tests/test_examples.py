"""The examples that the README points to run as written."""

import os
import subprocess
import sys
from pathlib import Path

import pytest

EXAMPLES = Path(__file__).resolve().parents[1] / "examples"


@pytest.mark.parametrize(
    ("script", "printed"),
    [
        ("load_csv.py", "[('Ada', Decimal('24.99')), ('Lin', Decimal('42.50'))]"),
        ("load_json.py", "[('Ada', 'a'), ('Ada', 'b'), ('Lin', 'c')]"),
        ("load_parquet.py", "[('Oslo', 710000), ('Rome', 2750000)]"),
    ],
)
def test_an_example_prints_what_it_says(snowmock_port, script, printed):
    env = {**os.environ, "SNOWMOCK_HOST": "127.0.0.1", "SNOWMOCK_PORT": str(snowmock_port)}
    ran = subprocess.run(
        [sys.executable, EXAMPLES / script], env=env, capture_output=True, text=True, timeout=60
    )
    assert ran.returncode == 0, ran.stderr
    assert ran.stdout.strip() == printed
