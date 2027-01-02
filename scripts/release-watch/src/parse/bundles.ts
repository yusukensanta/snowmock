import { RELEASE_NOTES } from '../addresses.ts';
import { latestDate } from '../dates.ts';
import type { Item, Parsed } from '../types.ts';
import { tableRows } from './tables.ts';

/** The behavior change announcements page: one item per monthly bundle. */
export function parseBundles(text: string): Parsed {
  const items: Item[] = [];
  const { rows, problems } = tableRows(text);
  for (const { pending, where, cells } of rows) {
    const [, id, year] = /^\**((\d{4})_\d{2})\**$/.exec(cells[0] ?? '') ?? [];
    if (id === undefined) {
      problems.push(`${where} names no bundle`);
      continue;
    }
    // Only the paragraph about the introduction: later ones date other changes.
    const paragraph = (cells[1] ?? '').split(/\n\s*\n/).find((p) => p.startsWith('Introduced')) ?? '';
    const introduced = /release[^(]*\(([^)]*)\)/.exec(paragraph)?.[1] ?? '';
    // Older rows leave the year out; the bundle's name has it.
    const date = latestDate(introduced) ?? latestDate(`${introduced}, ${year}`);
    // A pending bundle may not have been introduced yet.
    if (date === undefined && !pending) problems.push(`bundle ${id} is implemented but has no readable date`);
    // A bundle that has not started has no page of its own yet.
    const linked = cells.some((c) => c.includes(`bcr-bundles/${id}_bundle`));
    items.push({
      source: 'behavior-bundle',
      id,
      title: `${id} behavior change bundle`,
      url: linked ? `${RELEASE_NOTES}/bcr-bundles/${id}_bundle` : `${RELEASE_NOTES}/behavior-changes`,
      date,
      pending,
    });
  }
  return { items, problems };
}
