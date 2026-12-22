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

// Snowflake publishes these Markdown pages and indexes for automated readers.
const DOCS = 'https://docs.snowflake.com/en/release-notes';

const releases = (source: SourceId, repo: string, product: string): Source => {
  const feed: ReleaseFeed = { source, repo, product };
  return {
    id: source,
    url: `https://api.github.com/repos/${repo}/releases?per_page=50`,
    parse: (text) => parseReleases(text, feed),
  };
};

export const SOURCES: Source[] = [
  { id: 'server', url: `${DOCS}/llms.txt`, parse: parseServerIndex },
  { id: 'behavior-bundle', url: `${DOCS}/behavior-changes.md`, parse: parseBundles },
  { id: 'behavior-unbundled', url: `${DOCS}/bcr-bundles/un-bundled/unbundled-behavior-changes.md`, parse: parseUnbundled },
  releases('driver-node', 'snowflakedb/snowflake-connector-nodejs', 'Node.js driver'),
  releases('driver-python', 'snowflakedb/snowflake-connector-python', 'Python connector'),
  releases('driver-go', 'snowflakedb/gosnowflake', 'Go driver'),
  releases('terraform', 'snowflakedb/terraform-provider-snowflake', 'Terraform provider'),
];
