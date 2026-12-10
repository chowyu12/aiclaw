import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";

const executable = process.argv[2];
const initial = { source: "return 'worker ready';", summary: [], budget_ms: 5000 };
const frames = [initial, { Ok: "" }].map(value => JSON.stringify(value)).join("\n") + "\n";
const child = spawnSync(executable, ["--aiclaw-code-worker"], {
  input: frames,
  encoding: "utf8",
  timeout: 30_000,
  windowsHide: true,
});
if (child.error) throw child.error;
assert.equal(child.status, 0, child.stderr);
assert.deepEqual(child.stdout.trim().split("\n").map(line => JSON.parse(line)), [
  { Request: { Output: { text: "worker ready", request_yield: false } } },
  { Finished: { Ok: null } },
]);
