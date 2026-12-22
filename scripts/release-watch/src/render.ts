import type { NewIssue } from './github.ts';
import type { Item, SourceId } from './types.ts';

const CLIENT = { prefix: 'Driver release', label: 'source:driver', line: 'Check that the client still works against snowmock.' };
const CHANGE = { label: 'source:behavior-change', line: 'Check it against what snowmock emulates.' };

const KIND: Record<SourceId, { prefix: string; label: string; line: string }> = {
  server: { prefix: 'Server release', label: 'source:server', line: 'Check for changes snowmock should follow.' },
  'behavior-bundle': { ...CHANGE, prefix: 'Behavior change bundle' },
  'behavior-unbundled': { ...CHANGE, prefix: 'Behavior change' },
  'driver-node': CLIENT,
  'driver-python': CLIENT,
  'driver-go': CLIENT,
  terraform: { ...CLIENT, prefix: 'Provider release', line: 'Check that the provider still works against snowmock.' },
};

export const marker = (source: SourceId, id: string): string => `<!-- release-watch source=${source} id=${id} -->`;
export const brokenMarker = (source: SourceId): string => `<!-- release-watch:broken source=${source} -->`;

/** One line of fetched text, with nothing that could open a comment or code span. */
const oneLine = (text: string): string =>
  cut(text.replace(/[\p{Cc}\p{Cf}\s]+/gu, ' ').replace(/[`<>]/g, '').trim(), 200);

/** The first `max` characters, counted as code points so that none is split. */
const cut = (text: string, max: number): string => [...text].slice(0, max).join('');
const TITLE_LIMIT = 256; // GitHub's, for an issue title

/** A zero-width space keeps GitHub from reading a mention or an issue reference. */
const ZERO_WIDTH_SPACE = String.fromCharCode(0x200b);
const inert = (text: string): string => text.replace(/[@#]|GH-(?=\d)/gi, (found) => found + ZERO_WIDTH_SPACE);

export function renderIssue(item: Item): NewIssue {
  const { prefix, label, line } = KIND[item.source];
  const title = oneLine(item.title);
  const date = item.date ?? 'no date yet';
  const suffix = ` (${date})`;
  return {
    // Cut after escaping, which lengthens the text.
    title: cut(`${prefix}: ${inert(title)}`, TITLE_LIMIT - suffix.length) + suffix,
    body: [
      // In a code span GitHub links and notifies nothing.
      `\`${title}\``,
      '',
      `- Date: ${date}${item.pending ? ' (announced, not yet in effect)' : ''}`,
      `- Link: ${item.url}`,
      '',
      line,
      '',
      marker(item.source, item.id),
    ].join('\n'),
    labels: ['release-watch', label, 'needs-triage'],
  };
}

export function renderBroken(source: SourceId, url: string, reason: string): NewIssue {
  return {
    title: `Release watcher cannot read a source: ${source}`,
    body: [
      `The release watcher got nothing usable from ${url}`,
      '',
      `Reason: \`${oneLine(reason)}\``,
      '',
      'See `scripts/release-watch/README.md`. Close this once a run reads the source again.',
      '',
      brokenMarker(source),
    ].join('\n'),
    labels: ['release-watch', 'watcher-broken', 'needs-triage'],
  };
}
