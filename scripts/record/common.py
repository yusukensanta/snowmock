"""What the scripts of this directory share. Needs the standard library only: conformance.py
runs without the connector, and the others pin two versions of it.

What protects the account stays in each script, where it can be read from top to bottom:
which warehouse a run may use, what it makes and drops, and what a signal does to it.
"""

from __future__ import annotations

import datetime as dt
import re
import secrets
import signal
from collections.abc import Mapping
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]

# Roles that every account has.
SYSTEM_ROLES = frozenset({"ACCOUNTADMIN", "ORGADMIN", "PUBLIC", "SECURITYADMIN", "SYSADMIN", "USERADMIN"})

ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", re.IGNORECASE)


class Interrupted(BaseException):
    """A signal to end. Not an Exception, so that no `except Exception` takes it for a statement's error."""


def interrupt(signum: int, _frame: Any) -> None:
    """A handler for the signals a script wants to clean up after."""
    raise Interrupted(signal.Signals(signum).name)


def run_name() -> str:
    """A name for what one run makes in the account."""
    return f"SNOWMOCK_RECORD_{secrets.token_hex(4).upper()}"


def quoted(name: str) -> str:
    """`name` as SQL writes it."""
    return name if re.fullmatch(r"[A-Z_][A-Z0-9_$]*", name) else '"' + name.replace('"', '""') + '"'


def replaced(text: str, names: Mapping[str, str]) -> str:
    """`text` with each name, as a word of its own and in any case, replaced by what is shown for it."""
    for name in sorted(names, key=len, reverse=True):
        text = re.sub(rf"(?<!\w){re.escape(name)}(?!\w)", lambda _, n=name: names[n], text, flags=re.IGNORECASE)
    return text


def recording(what: str) -> Path:
    """Where the answers of a real account go when --out names no file."""
    return REPO / "recordings" / f"{dt.datetime.now(dt.UTC):%Y-%m-%d}-{what}.jsonl"
