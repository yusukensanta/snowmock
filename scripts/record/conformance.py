#!/usr/bin/env python3
"""Puts the answers of RECORD_CASES (conformance.sql) under the statements of a case file.

    python3 scripts/record/conformance.py <file> <answers.json>

The case file is changed in place. Cases without an answer in the JSON stay as
they are, so a file can be recorded in parts. See README.md in this directory.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path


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
            out.extend(answer_lines(case, *pending, left.pop(0)))
            pending = None

    for text_line in text.splitlines():
        if pending is not None and text_line.startswith("  "):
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
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    path = Path(sys.argv[1])
    answers = dict(json.loads(Path(sys.argv[2]).read_text(encoding="utf-8")))
    path.write_text(fill(path.read_text(encoding="utf-8"), answers), encoding="utf-8")


if __name__ == "__main__":
    main()
