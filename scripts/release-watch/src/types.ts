export type SourceId =
  | 'server'
  | 'behavior-bundle'
  | 'behavior-unbundled'
  | 'driver-node'
  | 'driver-python'
  | 'driver-go'
  | 'terraform';

export interface Item {
  source: SourceId;
  /** Stable within its source: the deduplication key. */
  id: string;
  /** Untrusted text from the source. */
  title: string;
  url: string;
  /** YYYY-MM-DD. */
  date: string | undefined;
  /** Announced but not yet in effect. */
  pending: boolean;
}

export interface Parsed {
  items: Item[];
  /** Entries the parser saw and could not read. */
  problems: string[];
}
