import assert from 'node:assert/strict';
import { test } from 'node:test';
import { latestDate } from '../src/dates.ts';
import { parseBundles } from '../src/parse/bundles.ts';
import { parseReleases } from '../src/parse/releases.ts';
import { parseServerIndex } from '../src/parse/server.ts';
import { parseUnbundled } from '../src/parse/unbundled.ts';
import { bundlesPage, serverIndex, unbundledPage } from './samples.ts';

test('latestDate takes the latest day a cell names', () => {
  const cases: [string, string | undefined][] = [
    ['Dec 04, 2026 - Dec 09, 2026', '2026-12-09'],
    ['January 15-17, 2031', '2031-01-17'],
    ['September 30 - October 03, 2024', '2024-10-03'],
    ['**Week of October 19, 2026**', '2026-10-19'],
    ['August 2026 - January 2027', '2027-01-01'],
    ['Planned for February 2026.', '2026-02-01'],
    ['TBD', undefined],
    ['April 30 - May 7', undefined],
    ['Marketing 2026', undefined],
  ];
  for (const [text, want] of cases) assert.equal(latestDate(text), want, text);
});

test('server index: versions, dates and page links', () => {
  const { items, problems } = parseServerIndex(serverIndex);
  assert.deepEqual(problems, []);
  assert.deepEqual(items.map((i) => [i.id, i.date]), [['10.44', '2026-12-09'], ['10.2', '2026-01-30'], ['8.2', '2024-01-17']]);
  assert.equal(items[0]?.url, 'https://docs.snowflake.com/en/release-notes/2026/10_44');
  assert.equal(items[0]?.source, 'server');
});

test('server index: an entry with no date is a problem, not an item', () => {
  const { items, problems } = parseServerIndex('- [99.1 Release Notes](https://docs.snowflake.com/en/release-notes/2027/99_1.md)\n');
  assert.deepEqual(items, []);
  assert.equal(problems.length, 1);
});

test('bundles: id, introduction date, pending state and link', () => {
  const { items } = parseBundles(bundlesPage);
  assert.deepEqual(items.map((i) => [i.id, i.date, i.pending]), [
    ['2027_01', undefined, true],
    ['2026_08', '2026-10-16', true],
    ['2026_07', '2026-09-09', false],
  ]);
  assert.equal(items[1]?.url, 'https://docs.snowflake.com/en/release-notes/bcr-bundles/2026_08_bundle');
  assert.equal(items[0]?.url, 'https://docs.snowflake.com/en/release-notes/behavior-changes');
});

test('unbundled: one item per linked row, both sections', () => {
  const { items } = parseUnbundled(unbundledPage);
  assert.deepEqual(items.map((i) => [i.id, i.date, i.pending]), [
    ['bcr-9001', '2026-12-09', false],
    ['bcr-made-up-slug', undefined, true],
    ['bcr-9002', '2027-01-18', true],
  ]);
  assert.equal(items[0]?.title, 'Widgets: the frob column [beta] is renamed');
  assert.equal(items[0]?.url, 'https://docs.snowflake.com/en/release-notes/bcr-bundles/un-bundled/bcr-9001');
});

const rows = (page: string, from: string, to: string) => page.replace(from, () => to);

test('unbundled: the one older link form is read like the others', () => {
  const page = rows(unbundledPage, 'un-bundled/bcr-9002', '2023_07/bcr-908');
  const { items, problems } = parseUnbundled(page);
  assert.deepEqual(problems, []);
  assert.equal(items.at(-1)?.id, 'bcr-908');
  assert.equal(items.at(-1)?.url, 'https://docs.snowflake.com/en/release-notes/bcr-bundles/2023_07/bcr-908');
});

test('unbundled: a row it cannot read is a problem, the others are still items', () => {
  const cases: [string, string, string][] = [
    ['unknown link form', 'un-bundled/bcr-9002', 'elsewhere/bcr-9002'],
    ['no link', '[Gizmos default to on](/release-notes/bcr-bundles/un-bundled/bcr-9002)', 'Unannounced'],
    ['implemented without a date', '**December 9, 2026**', '**Soon**'],
    ['a column too few', '<td>Gadgets</td>', ''],
  ];
  for (const [what, from, to] of cases) {
    const { items, problems } = parseUnbundled(rows(unbundledPage, from, to));
    assert.equal(problems.length, 1, what);
    assert.ok(items.length >= 2, what);
  }
});

test('tables: tags with attributes are read, a section without its table is a problem', () => {
  const styled = unbundledPage.replaceAll('<td>', '<td align="left">').replaceAll('<tr>', '<tr class="x">');
  assert.deepEqual(parseUnbundled(styled), parseUnbundled(unbundledPage));
  for (const parse of [parseBundles, parseUnbundled]) {
    const page = parse === parseBundles ? bundlesPage : unbundledPage;
    const renamed = parse(rows(page, '## Recently implemented changes', '## Done'));
    assert.ok(renamed.problems.length > 0);
    const emptied = parse(page.slice(0, page.indexOf('## Recently implemented')) + '## Recently implemented changes\n\n| a | b |\n\n' + (page.indexOf('## Upcoming') > page.indexOf('## Recently') ? page.slice(page.indexOf('## Upcoming')) : ''));
    assert.ok(emptied.problems.length > 0);
  }
});

test('bundles: every wording of the introduction is dated, the year from the id if need be', () => {
  const sentence = 'Introduced in the 10.32 release (September 5-9, 2026).';
  const cases: [string, string | undefined][] = [
    ['Introduced, **Disabled by Default**, in the 9.22 release (August 4-8, 2025), and so on.', '2025-08-08'],
    ['Introduced in the 8.17 release (April 30 - May 7) as **Off**.', '2026-05-07'],
    ['Introduced in the 8.27 release as **Off**, (July 22-25);', '2026-07-25'],
  ];
  for (const [text, date] of cases) {
    const { items, problems } = parseBundles(rows(bundlesPage, sentence, text));
    assert.equal(items.at(-1)?.date, date, text);
    assert.deepEqual(problems, []);
  }
});

test('bundles: an unreadable row or an undated implemented bundle is a problem', () => {
  const cases: [string, string][] = [
    ['**2026_07**', 'Bundle seven'],
    ['Introduced in the 10.32 release (September 5-9, 2026).', 'Introduced some time ago.'],
  ];
  for (const [from, to] of cases) {
    const { items, problems } = parseBundles(rows(bundlesPage, from, to));
    assert.equal(problems.length, 1, to);
    assert.ok(items.length >= 2, to);
  }
});

test('server index: a release link in an unexpected form is a problem', () => {
  const { items, problems } = parseServerIndex(serverIndex + '- [10.45 Release Notes: Dec 14, 2026](https://docs.snowflake.com/en/release-notes/2026/10_45.md): with a note\n');
  assert.equal(items.length, 3);
  assert.equal(problems.length, 1);
});

test('releases: an unreadable publication date is a problem', () => {
  const json = JSON.stringify([{ tag_name: 'v1', published_at: 'yesterday' }]);
  const out = parseReleases(json, { source: 'driver-go', repo: 'o/r', product: 'Go driver' });
  assert.deepEqual(out.items, []);
  assert.equal(out.problems.length, 1);
});

test('releases: drafts and prereleases are left out, the link is ours', () => {
  const json = JSON.stringify([
    { tag_name: 'v9.1.0', name: 'Release', published_at: '2026-12-10T10:00:00Z', draft: false, prerelease: false, html_url: 'https://evil.example/', body: '@someone' },
    { tag_name: 'v9.2.0-rc1', name: 'rc', published_at: '2026-12-11T10:00:00Z', draft: false, prerelease: true },
    { tag_name: 'v9.3.0', name: 'd', published_at: null, draft: true, prerelease: false },
  ]);
  const { items } = parseReleases(json, { source: 'driver-go', repo: 'o/r', product: 'Go driver' });
  assert.deepEqual(items, [{ source: 'driver-go', id: 'v9.1.0', title: 'Go driver v9.1.0', url: 'https://github.com/o/r/releases/tag/v9.1.0', date: '2026-12-10', pending: false }]);
});

test('releases: a tag with odd characters is a problem', () => {
  const json = JSON.stringify([{ tag_name: 'v1 -->', published_at: '2026-12-10T10:00:00Z' }]);
  const out = parseReleases(json, { source: 'driver-go', repo: 'o/r', product: 'Go driver' });
  assert.deepEqual(out.items, []);
  assert.equal(out.problems.length, 1);
});

test('every parser returns nothing for a page it does not understand', () => {
  const html = '<html><body>Moved</body></html>';
  for (const parse of [parseServerIndex, parseBundles, parseUnbundled]) assert.deepEqual(parse(html).items, []);
  const release = { source: 'driver-go', repo: 'o/r', product: 'Go driver' } as const;
  assert.throws(() => parseReleases(html, release));
  assert.throws(() => parseReleases('{"message":"x"}', release));
});
