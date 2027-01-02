import { GITHUB_API } from './addresses.ts';

export const USER_AGENT = 'snowmock-release-watch';
const ATTEMPTS = 3;
const TIMEOUT_MS = 20_000;
const BACKOFF_MS = 2_000; // times the attempt that just failed
/** Longest one URL can take. All sources together must fit the job's timeout. */
export const WORST_CASE_MS = ATTEMPTS * TIMEOUT_MS + (BACKOFF_MS * ATTEMPTS * (ATTEMPTS - 1)) / 2;
/** Far above the largest source today (about 2 MB). */
const MAX_BYTES = 10 * 1024 * 1024;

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
  if (token !== undefined && url.startsWith(`${GITHUB_API}/`)) headers.authorization = `Bearer ${token}`;
  for (let attempt = 1; ; attempt++) {
    let failure: unknown;
    let retry = true;
    try {
      const response = await fetch(url, { headers, signal: AbortSignal.timeout(TIMEOUT_MS) });
      if (response.ok) {
        const text = await readText(response);
        if (text !== undefined) return text;
        failure = new Error(`response is larger than ${MAX_BYTES} bytes`);
        retry = false;
      } else {
        failure = new Error(`HTTP ${response.status}`);
        retry = response.status >= 500 || response.status === 429;
      }
    } catch (error) {
      failure = error;
    }
    if (!retry || attempt === ATTEMPTS) throw failure;
    await sleep(BACKOFF_MS * attempt);
  }
}

/** The body as text, or undefined once it passes the limit; the rest is not read. */
async function readText(response: Response): Promise<string | undefined> {
  const decoder = new TextDecoder();
  let text = '';
  let size = 0;
  // Leaving the loop early cancels the stream.
  for await (const chunk of response.body ?? []) {
    size += chunk.byteLength;
    if (size > MAX_BYTES) return undefined;
    text += decoder.decode(chunk, { stream: true });
  }
  return text + decoder.decode();
}
