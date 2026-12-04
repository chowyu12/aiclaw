import { readFile, rename, writeFile } from "node:fs/promises";

/** Public release metadata only. Asset lists are intentionally omitted from the cache. */
export interface ReleaseNote {
  tag: string;
  publishedAt: string;
  body: string;
  url: string;
}
export interface ReleaseHistory {
  notes: ReleaseNote[];
  status: "ok" | "limited" | "unavailable";
  retryAt?: number;
}

function publishedNotes(data: unknown): ReleaseNote[] {
  if (!Array.isArray(data)) throw new Error("Invalid release response");
  return data.flatMap((value): ReleaseNote[] => {
    if (!value || value.draft !== false || value.prerelease !== false ||
        typeof value.tag_name !== "string" || !/^v\d+\.\d+\.\d+$/.test(value.tag_name) ||
        typeof value.published_at !== "string") return [];
    return [{
      tag: value.tag_name,
      publishedAt: value.published_at,
      body: typeof value.body === "string" ? value.body.slice(0, 100_000) : "",
      url: `https://github.com/chowyu12/aiclaw/releases/tag/${value.tag_name}`,
    }];
  }).slice(0, 10);
}

const freshFor = 15 * 60_000;

export function createReleaseHistory(cacheFile: string, fetcher: typeof fetch = fetch) {
  let notes: ReleaseNote[] = [];
  let savedAt = 0;
  let retryAt = 0;
  let pending: Promise<ReleaseHistory> | undefined;
  let initialized = false;

  async function load(): Promise<ReleaseHistory> {
    if (!initialized) {
      initialized = true;
      try {
        const cache = JSON.parse(await readFile(cacheFile, "utf8"));
        notes = publishedNotes(cache.releases);
        if (Number.isFinite(cache.savedAt) && cache.savedAt <= Date.now()) savedAt = cache.savedAt;
      } catch { /* First run or an unreadable cache. */ }
    }
    if (Date.now() < retryAt) return { notes, status: "limited", retryAt };
    if (Date.now() - savedAt < freshFor) return { notes, status: "ok" };
    try {
      const response = await fetcher("https://api.github.com/repos/chowyu12/aiclaw/releases?per_page=10", {
        signal: AbortSignal.timeout(10_000), headers: { Accept: "application/vnd.github+json" },
      });
      const headers = response.headers;
      if (response.status === 429 || (response.status === 403 &&
          (headers.get("x-ratelimit-remaining") === "0" || headers.has("retry-after") || /rate limit/i.test(await response.text())))) {
        const now = Date.now();
        const retrySeconds = Number(headers.get("retry-after"));
        const reset = headers.get("x-ratelimit-remaining") === "0" ? Number(headers.get("x-ratelimit-reset")) * 1000 : 0;
        retryAt = Math.max(now + 1000, retrySeconds > 0 ? now + retrySeconds * 1000 : reset > now ? reset : now + 60_000);
        return { notes, status: "limited", retryAt };
      }
      if (!response.ok) return { notes, status: "unavailable" };
      notes = publishedNotes(await response.json());
      savedAt = Date.now();
      const releases = notes.map(n => ({ tag_name: n.tag, published_at: n.publishedAt, body: n.body, draft: false, prerelease: false }));
      try {
        const temp = cacheFile + "." + process.pid + ".tmp";
        await writeFile(temp, JSON.stringify({ savedAt, releases }));
        await rename(temp, cacheFile);
      } catch { /* Fresh notes remain available in memory if the cache cannot be written. */ }
      return { notes, status: "ok" };
    } catch {
      return { notes, status: "unavailable" };
    }
  }
  return () => (pending ??= load().finally(() => { pending = undefined; }));
}
