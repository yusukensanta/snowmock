import type { IssueTracker, NewIssue } from './github.ts';
import { brokenMarker, marker, renderBroken, renderIssue } from './render.ts';
import type { Source } from './sources.ts';
import type { Item } from './types.ts';

export interface Options {
  sources: Source[];
  /** Absent only in a dry run with no repository to compare with. */
  tracker: IssueTracker | undefined;
  /** Items dated before this day are never filed. */
  since: string;
  /** `source/id` of old items to leave out for as long as they carry no date. */
  skip?: ReadonlySet<string>;
  /** Most item issues one run files. */
  max: number;
  create: boolean;
  fetchText: (url: string) => Promise<string>;
  log: (line: string) => void;
}

export interface Result {
  planned: NewIssue[];
  /** A source, an entry or a create failed. */
  failed: boolean;
}

const message = (error: unknown): string => (error instanceof Error ? error.message : String(error));

export async function run({ sources, tracker, since, max, skip, create, fetchText, log }: Options): Promise<Result> {
  if (create && tracker === undefined) throw new Error('creating issues needs a tracker');

  // First, so a failed listing stops the run before anything is created.
  const existing = tracker === undefined ? [] : await tracker.list();
  const filed = (text: string, openOnly = false) => existing.some((i) => (!openOnly || i.open) && i.body.includes(text));
  if (tracker === undefined) log('No repository given: not checked against existing issues.');

  const items: Item[] = [];
  const broken: NewIssue[] = [];
  let failed = false;
  for (const source of sources) {
    let reason: string | undefined;
    try {
      const parsed = source.parse(await fetchText(source.url));
      for (const problem of parsed.problems) log(`${source.id}: ${problem}`);
      failed ||= parsed.problems.length > 0;
      log(`${source.id}: read ${parsed.items.length} entries`);
      if (parsed.items.length === 0) reason = 'no entries parsed';
      items.push(...parsed.items);
    } catch (error) {
      reason = message(error);
    }
    if (reason === undefined) continue;
    failed = true;
    log(`${source.id}: BROKEN: ${reason}`);
    if (!filed(brokenMarker(source.id), true)) broken.push(renderBroken(source.id, source.url, reason));
  }

  // An undated item is news only while it is still pending.
  const recent = items
    .filter((i) => (i.date === undefined ? i.pending : i.date >= since))
    .filter((i) => i.date !== undefined || !skip?.has(`${i.source}/${i.id}`));
  log(`Baseline: left out ${items.length - recent.length} entries (older than ${since}, or known old and undated).`);
  const unique = new Map(recent.map((i) => [marker(i.source, i.id), i]));
  const fresh = [...unique].filter(([key]) => !filed(key)).map(([, item]) => item);
  log(`Already filed: ${unique.size - fresh.length}`);
  // Oldest first, undated last: what the cap leaves out goes in a later run.
  fresh.sort((a, b) => (a.date ?? '9999').localeCompare(b.date ?? '9999'));
  const left = fresh.slice(max);
  if (left.length > 0) {
    log(`Left out by the cap of ${max}: ${left.length}\n${left.map((i) => `  ${renderIssue(i).title}`).join('\n')}`);
  }

  const planned = [...broken, ...fresh.slice(0, max).map(renderIssue)];
  let done = 0;
  for (const [n, issue] of planned.entries()) {
    const link = /^- Link: (.*)$/m.exec(issue.body)?.[1] ?? '';
    log(`${create ? 'creating' : 'would create'} [${issue.labels.join(', ')}] ${issue.title} ${link}`.trimEnd());
    if (!create) continue;
    try {
      await tracker?.create(issue);
      done++;
    } catch (error) {
      failed = true;
      // 422 is about this one issue; anything else would hit the next as well.
      if ((error as { status?: unknown }).status !== 422) {
        log(`Stopped after ${n} of ${planned.length}: ${message(error)}`);
        return { planned, failed };
      }
      log(`Skipped ${issue.title}: ${message(error)}`);
    }
  }
  log(create ? `Created: ${done}` : `Dry run, would create: ${planned.length}`);
  return { planned, failed };
}
