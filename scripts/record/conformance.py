#!/usr/bin/env python3
"""Makes the statement that records conformance cases, and puts its answers into their file.

    python3 scripts/record/conformance.py ask <file> <database> [<case> ...]
    python3 scripts/record/conformance.py fill <file> <answers.json>

`ask` prints one statement, for all cases of the file or for those named. It makes a
schema with a random name in the database, runs each case in it and drops it.
`fill` puts the answers under the statements, in place; cases without an answer
stay as they are. See README.md in this directory.
"""

from __future__ import annotations

import json
import re
import secrets
import sys
from pathlib import Path


BODY = Path(__file__).with_name("conformance.js")


def ask(text: str, database: str, only: list[str]) -> str:
    """The statement for the cases, without the answers they have already."""
    out: list[str] = []
    wanted, in_sql = False, False
    found = set()
    for text_line in text.removesuffix("\n").split("\n"):
        if text_line.startswith("== "):
            case = text_line[3:]
            wanted = not only or case in only
            found.add(case)
        in_sql = text_line[:2] in ("> ", "+ ") or (in_sql and text_line.startswith("  "))
        if wanted and (in_sql or text_line.startswith(("== ", "@"))):
            out.append(text_line)
    if missing := set(only) - found:
        sys.exit(f"no such case: {', '.join(sorted(missing))}")
    cases, body = "\n".join(out), BODY.read_text(encoding="utf-8")
    if "$$" in cases or "$$" in body:
        sys.exit("$$ can't stand in a case")
    if not re.fullmatch(r"SNOWMOCK_[A-Z0-9_]{3,}", database):
        sys.exit("the name of the database has to start with SNOWMOCK_, in upper case")
    schema = f"SNOWMOCK_RECORD_{secrets.token_hex(4).upper()}"
    return (
        "WITH RECORD_CASES AS PROCEDURE (IN_DATABASE VARCHAR, NAME VARCHAR, CASES VARCHAR)\n"
        f"RETURNS VARCHAR LANGUAGE JAVASCRIPT AS $$\n{body}$$\n"
        f"CALL RECORD_CASES('{database}', '{schema}', $$\n{cases}\n$$);"
    )


def line(word: str, value: object) -> str:
    return f"{word} {json.dumps(value, ensure_ascii=False, separators=(',', ':'))}"


def answer_lines(case: str, kind: str, sql: str, answer: dict | None) -> list[str]:
    if kind == "+":
        if answer is not None:
            sys.exit(f"{case}: the setup failed: {sql}\n{answer}")
        return []
    if answer is None:
        sys.exit(f"{case}: no answer to {sql}")
    if "error" in answer:
        return [line("error", answer["error"])]
    return [line("columns", answer["columns"])] + [line("row", r) for r in answer["rows"]]


def fill(text: str, answers: dict[str, list]) -> str:
    out: list[str] = []
    case, left, pending = "", None, None

    def flush() -> None:
        nonlocal pending
        if pending is not None:
            if not left:
                sys.exit(f"{case}: more statements than answers")
            sql, answer = left.pop(0)
            if sql != pending[1]:
                sys.exit(f"{case}: the answer is one to another statement:\n{sql}\n{pending[1]}")
            out.extend(answer_lines(case, *pending, answer))
            pending = None

    # Not splitlines(): that also splits at characters a string may hold.
    for text_line in text.removesuffix("\n").split("\n"):
        if pending is not None and text_line.startswith("  "):
            pending = (pending[0], f"{pending[1]}\n{text_line[2:]}")
            out.append(text_line)
            continue
        flush()
        if text_line.startswith("== "):
            if left:
                sys.exit(f"{case}: more answers than statements")
            case = text_line[3:]
            left = list(answers[case]) if case in answers else None
        elif left is not None and text_line[:2] in ("> ", "+ "):
            pending = (text_line[0], text_line[2:])
        elif left is not None and text_line.split(" ")[0] in ("columns", "row", "error"):
            continue
        out.append(text_line)
    flush()
    if left:
        sys.exit(f"{case}: more answers than statements")
    return "\n".join(out) + "\n"


def main() -> None:
    match sys.argv[1:]:
        case ["ask", file, database, *only]:
            print(ask(Path(file).read_text(encoding="utf-8"), database, only))
        case ["fill", file, answers_file]:
            recorded = json.loads(Path(answers_file).read_text(encoding="utf-8"))
            answers = dict(recorded)
            if len(answers) != len(recorded):
                sys.exit("two cases have the same id")
            path = Path(file)
            path.write_text(fill(path.read_text(encoding="utf-8"), answers), encoding="utf-8")
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main()
