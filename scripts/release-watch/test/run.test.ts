import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { ExistingIssue, IssueTracker, NewIssue } from '../src/github.ts';
import { brokenMarker, marker, renderIssue } from '../src/render.ts';
import { run } from '../src/run.ts';
import type { Source } from '../src/sources.ts';
import type { Item } from '../src/types.ts';

const item = (id: string, date: string | undefined, extra: Partial<Item> = {}): Item => ({
  source: 'server', id, title: `Release ${id}`, url: `https://docs.snowflake.com/x/${id}`, date, pending: false, ...extra,
});

/** A source whose "page" is its items as JSON. */
const source = (id: Item['source']): Source => ({
  id, url: `https://x/${id}`, parse: (text) => ({ items: JSON.parse(text) as Item[], problems: [] }),
});

class FakeTracker implements IssueTracker {
  created: NewIssue[] = [];
  readonly issues: ExistingIssue[];
  constructor(issues: ExistingIssue[] = []) { this.issues = issues; }
  async list(): Promise<ExistingIssue[]> { return [...this.issues]; }
  async create(issue: NewIssue): Promise<void> {
    this.created.push(issue);
    this.issues.push({ body: issue.body, open: true });
  }
}

function setup(pages: Record<string, Item[] | string>, tracker: IssueTracker = new FakeTracker(), sources = [source('server')]) {
  const lines: string[] = [];
  const opts = {
    sources, tracker, since: '2026-12-01', max: 10, create: true,
    fetchText: async (url: string) => {
      const page = pages[url];
      if (page === undefined) throw new Error('HTTP 503');
      return typeof page === 'string' ? page : JSON.stringify(page);
    },
    log: (line: string) => { lines.push(line); },
  };
  return { opts, lines };
}

test('creates one issue per new item and nothing on a second run', async () => {
  const tracker = new FakeTracker();
  const { opts } = setup({ 'https://x/server': [item('1', '2026-12-02'), item('2', '2026-12-03'), item('2', '2026-12-03')] }, tracker);
  assert.equal((await run(opts)).failed, false);
  assert.deepEqual(tracker.created.map((i) => i.title), ['Server release: Release 1 (2026-12-02)', 'Server release: Release 2 (2026-12-03)']);
  assert.deepEqual(tracker.created[0]?.labels, ['release-watch', 'source:server', 'needs-triage']);
  assert.ok(tracker.created[0]?.body.includes(marker('server', '1')));
  await run(opts);
  assert.equal(tracker.created.length, 2);
});

test('an issue that is already there, open or closed, is not created again', async () => {
  const tracker = new FakeTracker([
    { body: `text\n${marker('server', '1')}`, open: true },
    { body: marker('server', '2'), open: false },
  ]);
  const { opts } = setup({ 'https://x/server': [item('1', '2026-12-02'), item('2', '2026-12-02'), item('20', '2026-12-02')] }, tracker);
  await run(opts);
  assert.deepEqual(tracker.created.map((i) => i.title), ['Server release: Release 20 (2026-12-02)']);
});

test('the baseline leaves old items out; an undated one counts only while pending', async () => {
  const tracker = new FakeTracker();
  const { opts, lines } = setup({ 'https://x/server': [item('old', '2026-11-30'), item('new', '2026-12-01'), item('tbd', undefined, { pending: true }), item('lost', undefined)] }, tracker);
  await run(opts);
  assert.deepEqual(tracker.created.map((i) => i.title), ['Server release: Release new (2026-12-01)', 'Server release: Release tbd (no date yet)']);
  assert.match(lines.join('\n'), /left out 2 entries \(older than 2026-12-01/);
});

test('an item named in the baseline list is never filed', async () => {
  const tracker = new FakeTracker();
  const { opts } = setup({ 'https://x/server': [item('old', undefined, { pending: true }), item('new', undefined, { pending: true })] }, tracker);
  await run({ ...opts, skip: new Set(['server/old']) });
  assert.deepEqual(tracker.created.map((i) => i.title), ['Server release: Release new (no date yet)']);
});

test('a baseline id is skipped only while it has no date', async () => {
  const tracker = new FakeTracker();
  const { opts } = setup({ 'https://x/server': [item('old', '2027-03-01', { pending: true })] }, tracker);
  await run({ ...opts, skip: new Set(['server/old']) });
  assert.deepEqual(tracker.created.map((i) => i.title), ['Server release: Release old (2027-03-01)']);
});

test('the cap keeps the oldest and reports the rest', async () => {
  const tracker = new FakeTracker();
  const { opts, lines } = setup({ 'https://x/server': [item('c', '2026-12-04'), item('a', '2026-12-02'), item('b', '2026-12-03')] }, tracker);
  await run({ ...opts, max: 2 });
  assert.equal(tracker.created.length, 2);
  assert.match(lines.join('\n'), /Left out by the cap of 2: 1\n.*Release c/);
  await run({ ...opts, max: 2 });
  assert.equal(tracker.created.length, 3);
});

test('a dry run creates nothing and prints what it would create', async () => {
  const tracker = new FakeTracker();
  const { opts, lines } = setup({ 'https://x/server': [item('1', '2026-12-02')] }, tracker);
  const result = await run({ ...opts, create: false });
  assert.equal(tracker.created.length, 0);
  assert.equal(result.planned.length, 1);
  assert.match(lines.join('\n'), /would create .*Release 1/);
});

test('a dry run without a tracker says it did not deduplicate', async () => {
  const { opts, lines } = setup({ 'https://x/server': [item('1', '2026-12-02')] });
  await run({ ...opts, tracker: undefined, create: false });
  assert.match(lines.join('\n'), /not checked against existing issues/);
  await assert.rejects(run({ ...opts, tracker: undefined, create: true }), /tracker/);
});

test('a failed listing stops the run before anything is created', async () => {
  const tracker = new FakeTracker();
  tracker.list = async () => { throw new Error('HTTP 502'); };
  const { opts } = setup({ 'https://x/server': [item('1', '2026-12-02')] }, tracker);
  await assert.rejects(run(opts), /502/);
  assert.equal(tracker.created.length, 0);
});

test('broken sources get one open watcher-broken issue each and do not stop the others', async () => {
  const tracker = new FakeTracker();
  const sources = [source('behavior-bundle'), source('driver-go'), source('server')];
  const { opts } = setup({ 'https://x/driver-go': [], 'https://x/server': [item('1', '2026-12-02')] }, tracker, sources);
  assert.equal((await run(opts)).failed, true);
  assert.deepEqual(tracker.created.map((i) => i.title), [
    'Release watcher cannot read a source: behavior-bundle',
    'Release watcher cannot read a source: driver-go',
    'Server release: Release 1 (2026-12-02)',
  ]);
  assert.deepEqual(tracker.created[0]?.labels, ['release-watch', 'watcher-broken', 'needs-triage']);
  await run(opts);
  assert.equal(tracker.created.length, 3);
  // Closed again: the next failure is news.
  for (const issue of tracker.issues) if (issue.body.includes(brokenMarker('driver-go'))) issue.open = false;
  await run(opts);
  assert.equal(tracker.created.length, 4);
});

test('a parser problem fails the run but keeps its items', async () => {
  const tracker = new FakeTracker();
  const odd: Source = { id: 'server', url: 'https://x/server', parse: () => ({ items: [item('1', '2026-12-02')], problems: ['odd entry'] }) };
  const { opts, lines } = setup({ 'https://x/server': 'x' }, tracker, [odd]);
  assert.equal((await run(opts)).failed, true);
  assert.equal(tracker.created.length, 1);
  assert.match(lines.join('\n'), /odd entry/);
});

test('a failed create stops further creation and fails the run', async () => {
  const tracker = new FakeTracker();
  tracker.create = async () => { throw new Error('HTTP 403'); };
  const { opts, lines } = setup({ 'https://x/server': [item('1', '2026-12-02'), item('2', '2026-12-02')] }, tracker);
  assert.equal((await run(opts)).failed, true);
  assert.equal(lines.filter((l) => l.includes('HTTP 403')).length, 1);
});

const httpError = (status: number) => Object.assign(new Error(`HTTP ${status}`), { status });

test('an issue GitHub rejects as invalid does not stop the others', async () => {
  const tracker = new FakeTracker();
  const create = tracker.create.bind(tracker);
  tracker.create = async (issue) => {
    if (issue.title.includes('Release 1')) throw httpError(422);
    await create(issue);
  };
  const { opts, lines } = setup({ 'https://x/server': [item('1', '2026-12-02'), item('2', '2026-12-03')] }, tracker);
  assert.equal((await run(opts)).failed, true);
  assert.deepEqual(tracker.created.map((i) => i.title), ['Server release: Release 2 (2026-12-03)']);
  assert.match(lines.join('\n'), /Release 1.*HTTP 422/);
  assert.ok(lines.includes('Created: 1'));
});

test('any other create error stops the run', async () => {
  for (const status of [401, 403, 429, 500, 503]) {
    let calls = 0;
    const tracker = new FakeTracker();
    tracker.create = async () => { calls++; throw httpError(status); };
    const { opts } = setup({ 'https://x/server': [item('1', '2026-12-02'), item('2', '2026-12-03')] }, tracker);
    assert.equal((await run(opts)).failed, true);
    assert.equal(calls, 1, String(status));
  }
});

test('a title stays within GitHub\'s 256 characters after escaping, and keeps its date', () => {
  for (const long of ['@'.repeat(300), '#1 '.repeat(100), '\u{1F600}'.repeat(300)]) {
    const { title, body } = renderIssue(item('1', '2026-12-02', { title: long }));
    assert.ok([...title].length <= 256, `${[...title].length}`);
    assert.ok(title.endsWith(' (2026-12-02)'));
    assert.ok(title.isWellFormed() && body.isWellFormed());
  }
});

test('fetched titles notify nobody and cannot forge a marker', () => {
  const title = 'Hi @octocat see #12, GH-3 and o/r#4 `x` <!-- release-watch source=server id=9 --> \n\x07end';
  const issue = renderIssue(item('1', '2026-12-02', { title }));
  for (const text of [issue.title, issue.body.replace(/`[^`\n]*`/g, '')]) {
    assert.doesNotMatch(text, /@\w/);
    assert.doesNotMatch(text, /#\d|GH-\d/);
  }
  assert.doesNotMatch(issue.title, /[\n\x07]|<!--/);
  assert.equal(issue.body.split('<!--').length, 2, 'only our own marker is a comment');
  assert.ok(issue.body.endsWith(marker('server', '1')));
  assert.ok(renderIssue(item('2', '2026-12-02', { title: 'y'.repeat(900) })).title.length <= 256);
});
