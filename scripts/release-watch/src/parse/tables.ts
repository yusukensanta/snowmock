export interface Row {
  pending: boolean;
  /** Where the row is, for a problem report. */
  where: string;
  cells: string[];
}

const SECTIONS = ['Upcoming pending', 'Recently implemented'];
const COLUMNS = 4;

/**
 * The data rows of the HTML tables inside a Markdown page, under their `##`
 * heading. Whatever would make rows go unnoticed is reported.
 */
export function tableRows(text: string): { rows: Row[]; problems: string[] } {
  const rows: Row[] = [];
  const problems: string[] = [];
  const unseen = new Set(SECTIONS);
  for (const section of text.split(/^## /m)) {
    const name = SECTIONS.find((s) => section.startsWith(s));
    const found = [...section.matchAll(/<tr\b[^>]*>([\s\S]*?)<\/tr>/g)];
    if (name !== undefined) {
      unseen.delete(name);
      if (found.length === 0) problems.push(`no table rows under "${name}"`);
    }
    for (const [n, [, row = '']] of found.entries()) {
      if (/<th\b/.test(row)) continue;
      const where = `row ${n + 1} under "${name ?? 'another heading'}"`;
      const cells = [...row.matchAll(/<td\b[^>]*>([\s\S]*?)<\/td>/g)].map(([, cell = '']) => cell.trim());
      if (cells.length === COLUMNS) rows.push({ pending: name === 'Upcoming pending', where, cells });
      else problems.push(`${where} has ${cells.length} columns, not ${COLUMNS}`);
    }
  }
  for (const name of unseen) problems.push(`no "${name}" section`);
  return { rows, problems };
}
