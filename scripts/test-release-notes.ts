import test, { type TestContext } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createReleaseHistory } from "../apps/desktop/src/main/release-notes.ts";

const release = { tag_name: "v3.11.4", published_at: "2026-11-14T00:00:00Z", draft: false, prerelease: false, body: "Notes" };
async function cachePath(t: TestContext) {
  const dir = await mkdtemp(join(tmpdir(), "aiclaw-release-test-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  return join(dir, "notes.json");
}

test("published stable notes use trusted links and survive reopening without a second request", async t => {
  const file = await cachePath(t);
  let calls = 0;
  const read = createReleaseHistory(file, async () => {
    calls++;
    return Response.json([
      { ...release, html_url: "https://example.com/untrusted" },
      { ...release, draft: true }, { ...release, prerelease: true }, { ...release, tag_name: "../../bad" },
    ]);
  });
  const [a,b] = await Promise.all([read(),read()]);
  assert.deepEqual(a, { status: "ok", notes: [{ tag: release.tag_name, publishedAt: release.published_at, body: "Notes", url: "https://github.com/chowyu12/aiclaw/releases/tag/v3.11.4" }] });
  assert.deepEqual(b,a);
  assert.deepEqual(await createReleaseHistory(file, async () => { calls++; return Response.error(); })(),a);
  assert.equal(calls,1);
});

test("an exhausted GitHub quota preserves the stale snapshot and suppresses requests until reset", async t => {
  const file = await cachePath(t);
  await writeFile(file, JSON.stringify({ savedAt: 1, releases: [release] }));
  let now = Date.now();
  t.mock.method(Date, "now", () => now);
  const reset = Math.ceil(now / 1000) + 3600;
  let calls = 0;
  const load = createReleaseHistory(file, async () => {
    calls++;
    if (calls > 1) return Response.json([{ ...release, tag_name: "v3.11.5" }]);
    return new Response("", { status: 403, headers: { "x-ratelimit-remaining": "0", "x-ratelimit-reset": String(reset) } });
  });
  const history = await load();
  assert.equal(history.status,"limited");
  assert.equal(history.retryAt,reset*1000);
  assert.equal(history.notes[0]?.tag,release.tag_name);
  assert.deepEqual(await load(),history);
  assert.equal(calls,1);
  assert.equal(JSON.parse(await readFile(file, "utf8")).savedAt, 1);
  now = reset * 1000;
  const refreshed = await load();
  assert.equal(refreshed.status, "ok");
  assert.equal(refreshed.notes[0]?.tag, "v3.11.5");
  assert.equal(calls, 2);
});

test("first-run limits, access denials, and malformed responses remain distinguishable from empty history", async t => {
  const file = await cachePath(t);
  for (const [status, response] of [
    ["limited", new Response("", { status: 429, headers: { "retry-after": "120" } })],
    ["limited", new Response('{"message":"secondary rate limit"}', { status: 403 })],
    ["unavailable", new Response("Forbidden", { status: 403 })],
    ["unavailable", new Response("", { status: 503 })],
    ["unavailable", Response.json({ message: "invalid" })],
    ["ok", Response.json([])],
  ] as const) {
    const history = await createReleaseHistory(file, async () => response)();
    assert.equal(history.status,status);
    assert.deepEqual(history.notes,[]);
    if (response.status===429) assert.ok(history.retryAt! >= Date.now()+119_000);
  }
});
