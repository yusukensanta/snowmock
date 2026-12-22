import { parseArgs } from 'node:util';
import { fetchText } from './fetch.ts';
import { GitHubTracker } from './github.ts';
import { run } from './run.ts';
import { SOURCES } from './sources.ts';

/** Older items are never filed, so the first run does not copy in years of releases. */
export const SINCE = '2026-12-01';
export const MAX_PER_RUN = 10;
/**
 * Pending unbundled changes that carry no date although they are old, as the
 * page listed them on 2026-12-23. A date cannot keep these out.
 */
const UNDATED_AT_BASELINE = ['792', '908', '1321', '1944', '1960', '2117', '2118', '2241', '209969'].map(
  (n) => `behavior-unbundled/bcr-${n}`,
);

export async function main(
  argv: string[],
  env: Record<string, string | undefined>,
  fetch: typeof globalThis.fetch = globalThis.fetch,
  log: (line: string) => void = console.log,
): Promise<number> {
  const { values } = parseArgs({
    args: argv,
    options: {
      create: { type: 'boolean', default: false },
      repo: { type: 'string' },
      since: { type: 'string', default: SINCE },
      max: { type: 'string', default: String(MAX_PER_RUN) },
    },
  });
  if (!/^\d{4}-\d{2}-\d{2}$/.test(values.since)) throw new Error('--since takes YYYY-MM-DD');
  const max = Number(values.max);
  if (!Number.isInteger(max) || max < 0) throw new Error('--max takes a number');
  const repo = values.repo ?? env.GITHUB_REPOSITORY;
  const token = env.GITHUB_TOKEN || undefined;
  if (values.create && (repo === undefined || token === undefined)) {
    throw new Error('--create needs GITHUB_TOKEN and a repository (--repo or GITHUB_REPOSITORY)');
  }
  if (!values.create) log('Dry run: nothing is created (--create files the issues).');

  const { failed } = await run({
    sources: SOURCES,
    tracker: repo === undefined ? undefined : new GitHubTracker(repo, token, fetch),
    since: values.since,
    skip: new Set(UNDATED_AT_BASELINE),
    max,
    create: values.create,
    fetchText: (url) => fetchText(url, { fetch, token }),
    log,
  });
  return failed ? 1 : 0;
}

if (import.meta.main) {
  process.exitCode = await main(process.argv.slice(2), process.env);
}
