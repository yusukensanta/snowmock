/** The rows of the HTML tables inside a Markdown page, under their `##` heading. */
export function tableRows(text: string): { pending: boolean; cells: string[] }[] {
  return text.split(/^## /m).flatMap((section) => {
    const pending = /^Upcoming pending/i.test(section);
    return [...section.matchAll(/<tr>([\s\S]*?)<\/tr>/g)].map(([, row = '']) => ({
      pending,
      cells: [...row.matchAll(/<td>([\s\S]*?)<\/td>/g)].map(([, cell = '']) => cell.trim()),
    }));
  });
}
