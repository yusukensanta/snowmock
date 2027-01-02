import { GITHUB_API, RELEASE_NOTES } from './addresses.ts';
import { parseBundles } from './parse/bundles.ts';
import { parseReleases, type ReleaseFeed } from './parse/releases.ts';
import { parseServerIndex } from './parse/server.ts';
import { parseUnbundled } from './parse/unbundled.ts';
import type { Parsed, SourceId } from './types.ts';

export interface Source {
  id: SourceId;
  url: string;
  parse: (text: string) => Parsed;
}

const releases = (source: SourceId, repo: string, product: string): Source => {
  const feed: ReleaseFeed = { source, repo, product };
  return {
    id: source,
    url: `${GITHUB_API}/repos/${repo}/releases?per_page=50`,
    parse: (text) => parseReleases(text, feed),
  };
};

export const SOURCES: Source[] = [
  { id: 'server', url: `${RELEASE_NOTES}/llms.txt`, parse: parseServerIndex },
  { id: 'behavior-bundle', url: `${RELEASE_NOTES}/behavior-changes.md`, parse: parseBundles },
  { id: 'behavior-unbundled', url: `${RELEASE_NOTES}/bcr-bundles/un-bundled/unbundled-behavior-changes.md`, parse: parseUnbundled },
  releases('driver-node', 'snowflakedb/snowflake-connector-nodejs', 'Node.js driver'),
  releases('driver-python', 'snowflakedb/snowflake-connector-python', 'Python connector'),
  releases('driver-go', 'snowflakedb/gosnowflake', 'Go driver'),
  releases('terraform', 'snowflakedb/terraform-provider-snowflake', 'Terraform provider'),
];
