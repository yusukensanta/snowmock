import { latestDate } from '../dates.ts';
import type { Item, Parsed } from '../types.ts';
import { tableRows } from './tables.ts';

// A link to one change's page; the title may itself contain [brackets].
const CHANGE =
  /\[((?:[^[\]]|\[[^\]]*\])+)\]\((?:https:\/\/docs\.snowflake\.com)?(?:\/en)?(\/release-notes\/bcr-bundles\/un-bundled\/(bcr-[\w-]+))(?:\.md)?\)/;

/** The unbundled behavior changes page: one item per table row that links its change. */
export function parseUnbundled(text: string): Parsed {
  const items: Item[] = [];
  for (const { pending, cells } of tableRows(text)) {
    const match = CHANGE.exec(cells[2] ?? '');
    if (match === null) continue;
    const [, title = '', path = '', id = ''] = match;
    items.push({
      source: 'behavior-unbundled',
      id,
      title: title.replace(/\\(.)/g, '$1').replace(/`/g, '').replace(/\s*\(Pending\)\s*$/i, ''),
      url: `https://docs.snowflake.com/en${path}`,
      date: latestDate(cells[0] ?? ''),
      pending,
    });
  }
  return { items, problems: [] };
}
