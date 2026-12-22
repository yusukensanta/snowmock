import type { Item, Parsed, SourceId } from '../types.ts';

export interface ReleaseFeed {
  source: SourceId;
  repo: string;
  product: string;
}

/** GitHub's "list releases" response. Only the tag and date are taken from it. */
export function parseReleases(text: string, { source, repo, product }: ReleaseFeed): Parsed {
  const releases: unknown = JSON.parse(text);
  if (!Array.isArray(releases)) throw new Error('the releases response is not a list');
  const items: Item[] = [];
  const problems: string[] = [];
  for (const release of releases as Record<string, unknown>[]) {
    if (release.draft === true || release.prerelease === true) continue;
    const { tag_name: tag, published_at: published } = release;
    if (typeof tag !== 'string' || !/^[\w.+-]{1,60}$/.test(tag) || typeof published !== 'string' || !/^\d{4}-\d{2}-\d{2}T/.test(published)) {
      problems.push(`a ${product} release has an unreadable tag or date`);
      continue;
    }
    items.push({
      source,
      id: tag,
      title: `${product} ${tag}`,
      url: `https://github.com/${repo}/releases/tag/${encodeURIComponent(tag)}`,
      date: published.slice(0, 10),
      pending: false,
    });
  }
  return { items, problems };
}
