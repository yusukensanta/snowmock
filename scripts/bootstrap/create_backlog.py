#!/usr/bin/env python3
"""Create labels, milestones and the initial issue backlog with the GitHub CLI.

Usage: python3 scripts/bootstrap/create_backlog.py [--repo owner/name] [--dry-run]

Safe to re-run: existing labels are updated, and milestones or issues whose
title already exists are skipped.
"""

from __future__ import annotations

import argparse
import json
import subprocess
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]


def gh(*args: str, input_text: str | None = None) -> str:
    result = subprocess.run(
        ["gh", *args], input=input_text, capture_output=True, text=True, check=True
    )
    return result.stdout


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default="yusukensanta/snowmock")
    parser.add_argument("--dry-run", action="store_true")
    opts = parser.parse_args()
    repo = opts.repo

    labels = yaml.safe_load((ROOT / ".github/labels.yml").read_text())
    backlog = yaml.safe_load((ROOT / "scripts/bootstrap/backlog.yaml").read_text())

    for label in labels:
        print(f"label  {label['name']}")
        if not opts.dry_run:
            gh("label", "create", label["name"], "--repo", repo, "--force",
               "--color", label["color"], "--description", label["description"])

    # REST endpoints only: they work with fine-grained, repository-scoped tokens.
    def milestones() -> dict[str, int]:
        data = json.loads(gh("api", f"repos/{repo}/milestones?state=all&per_page=100"))
        return {m["title"]: m["number"] for m in data}

    existing_ms = milestones()
    for ms in backlog["milestones"]:
        if ms["title"] in existing_ms:
            print(f"skip   milestone {ms['title']}")
            continue
        print(f"create milestone {ms['title']}")
        if not opts.dry_run:
            gh("api", f"repos/{repo}/milestones", "-f", f"title={ms['title']}",
               "-f", f"description={ms['description']}")
    ms_numbers = milestones()

    existing_issues = {
        i["title"]
        for i in json.loads(
            gh("api", "--paginate", f"repos/{repo}/issues?state=all&per_page=100")
        )
    }
    for issue in backlog["issues"]:
        if issue["title"] in existing_issues:
            print(f"skip   issue {issue['title']}")
            continue
        print(f"create issue {issue['title']}")
        if opts.dry_run:
            continue
        payload = {
            "title": issue["title"],
            "body": issue["body"],
            "labels": issue.get("labels", []),
            "milestone": ms_numbers[issue["milestone"]],
        }
        created = json.loads(
            gh("api", f"repos/{repo}/issues", "--input", "-", input_text=json.dumps(payload))
        )
        print(f"       #{created['number']} {created['html_url']}")


if __name__ == "__main__":
    main()
