import { latestDate } from '../dates.ts';
import type { Item, Parsed } from '../types.ts';

// A link in the release-notes llms.txt index to one server release, e.g. 2026/10_44.md.
const ENTRY = /^- \[(.+)\]\((https:\/\/docs\.snowflake\.com\/en\/release-notes\/\d{4}\/(\d+)_(\d+))\.md\)\s*$/gm;

// Any link to a server release, so that one in another form is not passed over.
const RELEASE_LINK = /\]\([^)]*release-notes\/\d{4}\/\d+_\d+/g;

export function parseServerIndex(text: string): Parsed {
  const items: Item[] = [];
  const problems: string[] = [];
  for (const [, title = '', url = '', major, minor] of text.matchAll(ENTRY)) {
    const id = `${Number(major)}.${Number(minor)}`;
    const date = latestDate(title);
    if (date === undefined) problems.push(`server release ${id} has no readable date`);
    else items.push({ source: 'server', id, title, url, date, pending: false });
  }
  const unread = [...text.matchAll(RELEASE_LINK)].length - [...text.matchAll(ENTRY)].length;
  if (unread > 0) problems.push(`${unread} server release links are in a form that cannot be read`);
  return { items, problems };
}
