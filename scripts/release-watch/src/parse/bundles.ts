import { latestDate } from '../dates.ts';
import type { Item, Parsed } from '../types.ts';
import { tableRows } from './tables.ts';

const PAGE = 'https://docs.snowflake.com/en/release-notes';

/** The behavior change announcements page: one item per monthly bundle. */
export function parseBundles(text: string): Parsed {
  const items: Item[] = [];
  for (const { pending, cells } of tableRows(text)) {
    const id = /^\**(\d{4}_\d{2})\**$/.exec(cells[0] ?? '')?.[1];
    if (id === undefined) continue;
    const introduced = /Introduced in the [^(\n]*\(([^)]*)\)/.exec(cells[1] ?? '')?.[1] ?? '';
    // A bundle that has not started has no page of its own yet.
    const linked = cells.some((c) => c.includes(`bcr-bundles/${id}_bundle`));
    items.push({
      source: 'behavior-bundle',
      id,
      title: `${id} behavior change bundle`,
      url: linked ? `${PAGE}/bcr-bundles/${id}_bundle` : `${PAGE}/behavior-changes`,
      date: latestDate(introduced),
      pending,
    });
  }
  return { items, problems: [] };
}
