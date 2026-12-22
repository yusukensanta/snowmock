import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import * as fetching from '../src/fetch.ts';
import { fetchText } from '../src/fetch.ts';
import { GitHubTracker } from '../src/github.ts';
import { main } from '../src/main.ts';
import { SOURCES } from '../src/sources.ts';
import { bundlesPage, serverIndex, unbundledPage } from './samples.ts';

type Call = { url: string; init: RequestInit };
const fakeFetch = (handler: (url: string, init: RequestInit) => Response) => {
  const calls: Call[] = [];
  const fetch = async (input: string | URL | Request, init: RequestInit = {}) => {
    calls.push({ url: String(input), init });
    return handler(String(input), init);
  };
  return { calls, fetch: fetch as typeof globalThis.fetch };
};
const json = (value: unknown, headers: Record<string, string> = {}) => new Response(JSON.stringify(value), { headers });
const noSleep = async () => {};

test('fetchText sends a plain User-Agent and retries server errors only', async () => {
  let n = 0;
  const ok = fakeFetch(() => (++n < 3 ? new Response('', { status: 503 }) : new Response('body')));
  assert.equal(await fetchText('https://docs.snowflake.com/a', { fetch: ok.fetch, sleep: noSleep }), 'body');
  assert.equal(new Headers(ok.calls[0]?.init.headers).get('user-agent'), 'snowmock-release-watch');
  assert.equal(new Headers(ok.calls[0]?.init.headers).get('authorization'), null);
  const gone = fakeFetch(() => new Response('', { status: 404 }));
  await assert.rejects(fetchText('https://docs.snowflake.com/a', { fetch: gone.fetch, sleep: noSleep }), /404/);
  assert.equal(gone.calls.length, 1);
  const down = fakeFetch(() => { throw new TypeError('fetch failed'); });
  await assert.rejects(fetchText('https://docs.snowflake.com/a', { fetch: down.fetch, sleep: noSleep }), /fetch failed/);
  assert.equal(down.calls.length, 3);
});

test('the token goes to the GitHub API only', async () => {
  const f = fakeFetch(() => new Response('x'));
  await fetchText('https://api.github.com/repos/o/r/releases', { fetch: f.fetch, token: 't' });
  await fetchText('https://docs.snowflake.com/a', { fetch: f.fetch, token: 't' });
  assert.deepEqual(f.calls.map((c) => new Headers(c.init.headers).get('authorization')), ['Bearer t', null]);
});

test('lists every page of issues, open and closed, without pull requests', async () => {
  const bot = { login: 'github-actions[bot]' };
  const f = fakeFetch((url) =>
    url.includes('&page=2')
      ? json([{ body: 'b', state: 'closed', user: bot, labels: [] }])
      : json(
          [
            { body: 'a', state: 'open', user: { login: 'someone' }, labels: [{ name: 'release-watch' }] },
            { body: 'pr', state: 'open', user: bot, labels: [], pull_request: {} },
            { body: 'outsider', state: 'open', user: { login: 'someone' }, labels: [] },
            { body: null, state: 'open', user: bot, labels: [] },
          ],
          { link: '<https://api.github.com/repositories/1/issues?per_page=100&page=2>; rel="next", <x>; rel="last"' },
        ));
  const issues = await new GitHubTracker('o/r', 't', f.fetch).list();
  assert.deepEqual(issues, [{ body: 'a', open: true }, { body: '', open: true }, { body: 'b', open: false }]);
  assert.match(f.calls[0]?.url ?? '', /\/repos\/o\/r\/issues\?state=all&per_page=100/);
});

test('listing and creating fail loudly', async () => {
  const bad = fakeFetch(() => new Response('', { status: 502 }));
  const tracker = new GitHubTracker('o/r', 't', bad.fetch);
  await assert.rejects(tracker.list(), /502/);
  await assert.rejects(tracker.create({ title: 't', body: 'b', labels: [] }), /502/);
  assert.equal(bad.calls.length, 2, 'no retry: a repeated POST could file twice');
  const off = fakeFetch(() => json([], { link: '<https://elsewhere.example/>; rel="next"' }));
  await assert.rejects(new GitHubTracker('o/r', 't', off.fetch).list(), /unexpected/);
});

const releases = [{ tag_name: 'v1.0.0', published_at: '2026-12-05T00:00:00Z' }];
const world = fakeFetch((url, init) => {
  if (init.method === 'POST') return new Response('{}', { status: 201 });
  if (url.includes('/issues')) return json([]);
  if (url.includes('/releases')) return json(releases);
  if (url.endsWith('llms.txt')) return new Response(serverIndex);
  if (url.includes('unbundled')) return new Response(unbundledPage);
  return new Response(bundlesPage);
});
const posts = () => world.calls.filter((c) => c.init.method === 'POST').length;

test('main is a dry run unless --create is passed', async () => {
  const lines: string[] = [];
  const env = { GITHUB_TOKEN: 't', GITHUB_REPOSITORY: 'o/r' };
  assert.equal(await main([], env, world.fetch, (l) => { lines.push(l); }), 0);
  assert.equal(posts(), 0);
  assert.match(lines.join('\n'), /Dry run/);
  assert.equal(await main(['--create', '--max', '3'], env, world.fetch, () => {}), 0);
  assert.equal(posts(), 3);
});

test('main rejects a bad command line, and --create without a token', async () => {
  const quiet = () => {};
  for (const argv of [['--max', 'x'], ['--since', 'yesterday'], ['--nope']]) {
    await assert.rejects(main(argv, {}, world.fetch, quiet), Error, argv.join(' '));
  }
  await assert.rejects(main(['--create'], {}, world.fetch, quiet), /GITHUB_TOKEN/);
  await assert.rejects(main(['--create', '--repo', 'o/r'], {}, world.fetch, quiet), /GITHUB_TOKEN/);
});

test('the baseline ids reach the run from main', async () => {
  const page = unbundledPage.replace('bcr-made-up-slug', 'bcr-2118');
  const f = fakeFetch((url) => {
    if (url.includes('/releases')) return json(releases);
    if (url.endsWith('llms.txt')) return new Response(serverIndex);
    return new Response(url.includes('unbundled') ? page : bundlesPage);
  });
  const lines: string[] = [];
  assert.equal(await main(['--max', '100'], {}, f.fetch, (l) => { lines.push(l); }), 0);
  assert.match(lines.join('\n'), /bcr-9001/);
  assert.doesNotMatch(lines.join('\n'), /bcr-2118/);
});

test('a response over the size limit is refused, and not retried', async () => {
  const big = fakeFetch(() => new Response('x'.repeat(11 * 1024 * 1024)));
  await assert.rejects(fetchText('https://docs.snowflake.com/a', { fetch: big.fetch, sleep: noSleep }), /larger than/);
  assert.equal(big.calls.length, 1);
  const fine = fakeFetch(() => new Response('é'.repeat(1024 * 1024)));
  assert.equal((await fetchText('https://docs.snowflake.com/a', { fetch: fine.fetch })).length, 1024 * 1024);
});

test('every source hanging still ends two minutes before the job is killed', () => {
  const workflow = readFileSync(new URL('../../../.github/workflows/release-watch.yml', import.meta.url), 'utf8');
  const jobMs = Number(/timeout-minutes: (\d+)/.exec(workflow)?.[1]) * 60_000;
  assert.ok(SOURCES.length * fetching.WORST_CASE_MS <= jobMs - 120_000, String(fetching.WORST_CASE_MS));
});

test('every source is https on the two hosts we expect', () => {
  assert.equal(SOURCES.length, 7);
  for (const s of SOURCES) assert.match(s.url, /^https:\/\/(docs\.snowflake\.com|api\.github\.com)\//);
});
