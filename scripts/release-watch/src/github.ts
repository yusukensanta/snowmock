import { GITHUB_API } from './addresses.ts';
import { USER_AGENT } from './fetch.ts';

export interface NewIssue {
  title: string;
  body: string;
  labels: string[];
}

export interface ExistingIssue {
  body: string;
  open: boolean;
}

export class HttpError extends Error {
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

export interface IssueTracker {
  /** Every issue that can carry one of our markers, open and closed. */
  list(): Promise<ExistingIssue[]>;
  create(issue: NewIssue): Promise<void>;
}

interface ApiIssue {
  body: string | null;
  state: string;
  user: { login: string } | null;
  labels: { name: string }[];
  pull_request?: unknown;
}

export class GitHubTracker implements IssueTracker {
  readonly #repo: string;
  readonly #token: string | undefined;
  readonly #fetch: typeof globalThis.fetch;

  constructor(repo: string, token: string | undefined, fetch: typeof globalThis.fetch = globalThis.fetch) {
    this.#repo = repo;
    this.#token = token;
    this.#fetch = fetch;
  }

  /**
   * Lists instead of searching: the search index lags behind new issues.
   * Only the workflow's own issues and labelled ones count: anyone can open an
   * issue on a public repository, and a copied marker must not hide a release.
   */
  async list(): Promise<ExistingIssue[]> {
    const found: ExistingIssue[] = [];
    let url: string | undefined = `${GITHUB_API}/repos/${this.#repo}/issues?state=all&per_page=100`;
    while (url !== undefined) {
      const response: Response = await this.#request(url);
      for (const issue of (await response.json()) as ApiIssue[]) {
        const ours = issue.user?.login === 'github-actions[bot]' || issue.labels.some((l) => l.name === 'release-watch');
        if (issue.pull_request === undefined && ours) found.push({ body: issue.body ?? '', open: issue.state === 'open' });
      }
      url = /<([^>]+)>;\s*rel="next"/.exec(response.headers.get('link') ?? '')?.[1];
      if (url !== undefined && !url.startsWith(`${GITHUB_API}/`)) throw new Error('unexpected next-page link');
    }
    return found;
  }

  /** Not retried: a POST that failed halfway could file the issue twice. */
  async create(issue: NewIssue): Promise<void> {
    await this.#request(`${GITHUB_API}/repos/${this.#repo}/issues`, { method: 'POST', body: JSON.stringify(issue) });
  }

  async #request(url: string, init: RequestInit = {}): Promise<Response> {
    const headers: Record<string, string> = {
      accept: 'application/vnd.github+json',
      'user-agent': USER_AGENT,
      'x-github-api-version': '2022-11-28',
    };
    if (this.#token !== undefined) headers.authorization = `Bearer ${this.#token}`;
    const response = await this.#fetch(url, { ...init, headers, signal: AbortSignal.timeout(30_000) });
    if (!response.ok) throw new HttpError(`GitHub ${init.method ?? 'GET'} issues: HTTP ${response.status}`, response.status);
    return response;
  }
}
