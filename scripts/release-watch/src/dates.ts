const MONTHS = ['jan', 'feb', 'mar', 'apr', 'may', 'jun', 'jul', 'aug', 'sep', 'oct', 'nov', 'dec'];

// Month, optionally a day or a range of days, optionally a year.
const DATE =
  /\b(Jan(?:uary)?|Feb(?:ruary)?|Mar(?:ch)?|Apr(?:il)?|May|June?|July?|Aug(?:ust)?|Sep(?:t(?:ember)?)?|Oct(?:ober)?|Nov(?:ember)?|Dec(?:ember)?)\b\.?(?:\s+(\d{1,2})(?!\d)(?:\s*[-–]\s*(\d{1,2})(?!\d))?)?(?:,?\s*(\d{4}))?/gi;

/** The latest date with a year that `text` names; a month alone counts as its first day. */
export function latestDate(text: string): string | undefined {
  let latest: string | undefined;
  for (const [, month = '', first, last, year] of text.matchAll(DATE)) {
    if (year === undefined) continue;
    const m = String(MONTHS.indexOf(month.slice(0, 3).toLowerCase()) + 1).padStart(2, '0');
    const date = `${year}-${m}-${(last ?? first ?? '1').padStart(2, '0')}`;
    if (latest === undefined || date > latest) latest = date;
  }
  return latest;
}
