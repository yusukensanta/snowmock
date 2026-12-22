# release-watch

Files one GitHub issue for each new item from these sources, so that upstream
changes reach the backlog. `.github/workflows/release-watch.yml` runs it daily.

| Source | Read from | An item is |
| --- | --- | --- |
| `server` | [release notes index](https://docs.snowflake.com/en/release-notes/llms.txt) | one server release |
| `behavior-bundle` | [behavior change announcements](https://docs.snowflake.com/en/release-notes/behavior-changes.md) | one monthly bundle |
| `behavior-unbundled` | [unbundled behavior changes](https://docs.snowflake.com/en/release-notes/bcr-bundles/un-bundled/unbundled-behavior-changes.md) | one change |
| `driver-node`, `driver-python`, `driver-go`, `terraform` | GitHub releases API | one release (no drafts or pre-releases) |

The Snowflake URLs are the Markdown pages and index that the documentation site
publishes for automated readers. An issue holds the title, date and link, never
the page text or release notes.

## Running it

Needs Node 24.12 or newer and nothing else.

```sh
node src/main.ts                                   # dry run, no comparison with existing issues
GITHUB_TOKEN=... node src/main.ts --repo OWNER/REPO  # dry run, leaves out what is already filed
```

A run is a dry run unless `--create` is passed; only the workflow passes it. A
manual run of the workflow is a dry run unless its `dry-run` box is cleared. The
schedule always creates.

Tests and type check: `pnpm install && pnpm typecheck && pnpm test`.

## What gets filed

- **Baseline:** items dated before `2026-12-01` are never filed (`SINCE` in
  `src/main.ts`). A server release is dated by its last day, a bundle by the
  release that introduced it, an unbundled change by the date in its table row.
  An undated item is filed only while it is pending. Nine old undated changes
  are listed in `UNDATED_AT_BASELINE`; one of them is filed after all if the
  page gives it a date on or after the baseline.
- **Cap:** at most 10 item issues per run, oldest first. The run prints what it
  left out, and later runs file it.
- **No duplicates:** each issue body ends with a hidden marker such as
  `<!-- release-watch source=server id=10.44 -->`. Before creating anything a run
  lists all issues, open and closed; if that fails, it creates nothing. Only
  issues opened by the workflow or labelled `release-watch` count. So close an
  issue rather than delete it, and keep the marker.
- **Broken source:** a source that cannot be fetched or parses to nothing gets
  one `watcher-broken` issue while one is open. The other sources still run and
  the run fails. A response over 10 MB counts as not fetched.
- **Partly read source:** an entry that cannot be read (an unrecognised link, a
  missing date, a table with other columns, a renamed section) is printed as a
  problem. The run files the other items and then fails. No issue is opened.
- **Create errors:** an issue GitHub rejects as invalid (HTTP 422) is skipped
  and the rest are filed; any other error stops the run. Either way it fails.
