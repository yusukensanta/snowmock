#!/bin/bash
# Cuts the branch `final` into stacked branches on feat/1701-conformance-runner.
set -euo pipefail
cd /home/user/snowmock; S=/tmp/claude-0/s/903295799087/scratchpad
C=clients/conformance/cases/core
T=$'\n\nCo-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>\nClaude-Session: https://claude.ai/code/session_013WUFMFH7ZSjdFLVTywhjZV'
cases() { for a in "$@"; do git checkout -q final -- $C/$a.txt; done; python3 $S/stage.py; }
save() { git add -A; git commit -qm "$1$T"; echo "$(git branch --show-current) $(git rev-parse --short HEAD)"; }
git switch -q -C test/1701-cases-joins feat/1701-conformance-runner
cases select joins subqueries ctes
cargo xtask registry check; save "test(service): conformance cases for SELECT, joins, subqueries and CTEs (#1701)"
git switch -q -C feat/1701-pass-rate
git checkout -q final -- .github/workflows/ci.yml CLAUDE.md CONTRIBUTING.md crates/xtask docs/design.md clients/conformance/failing.txt
sed -i 's/ This and the recording procedure come in pull requests after the one of the runner (#1701)\./ The recording procedure comes in a later pull request (#1701)./' docs/adr/0021-conformance-cases.md
git show feat/1701-conformance-runner:docs/design.md > $S/d.md; python3 - <<'P'
import re
S='/tmp/claude-0/s/903295799087/scratchpad/'; p='docs/design.md'; t=open(p).read()
t=re.sub(r"- ✅ Conformance: .*\n","- 🟡 Conformance: the runner and the first core cases ([ADR 0021](adr/0021-conformance-cases.md)); the pass rate of each area is in [coverage.md](coverage.md#conformance-cases), and more areas are to come (#1701)\n",t).replace(" That is met: 92% did on 2027-01-02.","")
open(p,'w').write(t)
P
python3 $S/stage.py; cargo xtask registry coverage; cargo xtask registry check; save "feat(xtask): write the pass rate of the conformance cases into coverage.md (#1701)"
next() { git switch -q -C "$1"; shift; local m="$1"; shift; cases "$@"; cargo xtask registry coverage; cargo xtask registry check; save "$m"; }
next test/1701-cases-numbers "test(service): conformance cases for aggregates, windows, casts and numbers (#1701)" aggregates windows casts numbers
next test/1701-cases-strings "test(service): conformance cases for strings, conditionals, dates and semi-structured values (#1701)" strings conditionals dates semi_structured
git switch -q -C test/1701-cases-dml; git checkout -q final -- docs/design.md
cases dml ddl session information_schema scripting constraints sampling functions; cargo xtask registry coverage; cargo xtask registry check
save "test(service): conformance cases for DML, DDL, sessions and scripting (#1701)"
git diff --stat final HEAD
