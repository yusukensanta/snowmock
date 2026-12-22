export const USER_AGENT = 'snowmock-release-watch';
const ATTEMPTS = 3;
const TIMEOUT_MS = 30_000;

export interface FetchOptions {
  fetch?: typeof globalThis.fetch;
  sleep?: (ms: number) => Promise<unknown>;
  /** Sent to the GitHub API only. */
  token?: string | undefined;
}

/** GET a page, retrying network errors, 429 and 5xx a couple of times. */
export async function fetchText(url: string, options: FetchOptions = {}): Promise<string> {
  const { fetch = globalThis.fetch, sleep = (ms) => new Promise((done) => setTimeout(done, ms)), token } = options;
  const headers: Record<string, string> = { 'user-agent': USER_AGENT };
  if (token !== undefined && url.startsWith('https://api.github.com/')) headers.authorization = `Bearer ${token}`;
  for (let attempt = 1; ; attempt++) {
    let failure: unknown;
    let retry = true;
    try {
      const response = await fetch(url, { headers, signal: AbortSignal.timeout(TIMEOUT_MS) });
      if (response.ok) return await response.text();
      failure = new Error(`HTTP ${response.status}`);
      retry = response.status >= 500 || response.status === 429;
    } catch (error) {
      failure = error;
    }
    if (!retry || attempt === ATTEMPTS) throw failure;
    await sleep(2_000 * attempt);
  }
}
