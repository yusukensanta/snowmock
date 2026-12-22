import { latestDate } from '../dates.ts';
import type { Item, Parsed } from '../types.ts';
import { tableRows } from './tables.ts';

// A link to one change's page; the title may itself contain [brackets].
// Changes live under un-bundled/; one older row still points into 2023_07/.
const CHANGE =
  /\[((?:[^[\]]|\[[^\]]*\])+)\]\((?:https:\/\/docs\.snowflake\.com)?(?:\/en)?(\/release-notes\/bcr-bundles\/(?:un-bundled|2023_07)\/(bcr-[\w-]+))(?:\.md)?\)/;

/** The unbundled behavior changes page: one item per table row that links its change. */
export function parseUnbundled(text: string): Parsed {
  const items: Item[] = [];
  const { rows, problems } = tableRows(text);
  for (const { pending, where, cells } of rows) {
    const match = CHANGE.exec(cells[2] ?? '');
    if (match === null) {
      problems.push(`${where} has no recognised change link`);
      continue;
    }
    const [, title = '', path = '', id = ''] = match;
    const date = latestDate(cells[0] ?? '');
    if (date === undefined && !pending) problems.push(`${id} is implemented but has no readable date`);
    items.push({
      source: 'behavior-unbundled',
      id,
      title: title.replace(/\\(.)/g, '$1').replace(/`/g, '').replace(/\s*\(Pending\)\s*$/i, ''),
      url: `https://docs.snowflake.com/en${path}`,
      date,
      pending,
    });
  }
  return { items, problems };
}
