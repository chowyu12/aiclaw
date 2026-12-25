// Replay deterministic Chat Completions turns through the desktop/mobile
// runtime and the CLI. No credentials, real providers or user files required.
// Build agent-client, aiclaw and aiclaw-app-server first. Default output is JSONL.
// For token counts without adding a project dependency:
//   npm install --prefix /tmp/agent-meter js-tiktoken@1.0.21
//   NODE_PATH=/tmp/agent-meter/node_modules node scripts/bench-agent-context.mjs --count
// Set AICLAW_TEST_KERNEL and AICLAW_TEST_CLI to old binaries and add --baseline
// for the comparison. Counts include repeated input, not output or cache discounts.
import { createRequire } from "node:module";
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createServer } from "node:http";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";
import { ClawAgentClient } from "../packages/agent-client/dist/index.js";

const tokenizer = process.argv.includes("--count")
  ? createRequire(import.meta.url)("js-tiktoken").getEncoding("o200k_base")
  : null;
const bin = resolve(import.meta.dirname, "../tools/claw-agent-rs/target/debug");
const ext = process.platform === "win32" ? ".exe" : "";
const kernel = process.env.AICLAW_TEST_KERNEL || join(bin, "aiclaw-app-server" + ext);
const cli = process.env.AICLAW_TEST_CLI || join(bin, "aiclaw" + ext);
const root = mkdtempSync(join(tmpdir(), "agent-bench-"));
const env = { ...process.env, HOME: root, USERPROFILE: root };
const workdir = join(root, "workspace");
mkdirSync(workdir);
const rows = Array.from(
  { length: 500 },
  (_, i) => `event=${i} module=worker task=${i % 13} status=completed elapsed=${i * 7}ms`,
).join("\n");
writeFileSync(join(workdir, "events.log"), rows);
const fullText = rows.slice(0, 14000);
writeFileSync(join(workdir, "full.log"), fullText);
const search = ["search_files", { pattern: "module=worker", path: "events.log" }];
const read = ["read_file", { path: "events.log" }];
const cases = [
  ["chat", "你好", []],
  ["search", "找出 events.log 中最早的三条 worker 记录。", [search]],
  ["read", "读取 events.log 开头，确认第一条任务的状态。", [read]],
  ["full", "读取 full.log 的全部内容。", [["read_file", { path: "full.log" }]]],
  [
    "multi",
    "查看工作区文件，检查 worker 样例和日志开头，再确认本地时间。",
    [["list_dir", {}], search, read, ["current_time", {}]],
  ],
];
let run;
const server = createServer(async (req, res) => {
  let raw = "";
  for await (const chunk of req) raw += chunk;
  const { messages, tools } = JSON.parse(raw);
  const step = run.requests.length;
  run.requests.push({ messages, tools });
  if (run.name === "full" && step > 0 && step < 10) {
    const page = JSON.parse(messages.at(-1).content);
    if (page.nextByteOffset != null)
      run.calls.push(["read_file", { path: "full.log", byte_offset: page.nextByteOffset }]);
  }
  const next = run.calls[step];
  const delta = next
    ? {
        tool_calls: [
          {
            index: 0,
            id: "call_" + step,
            type: "function",
            function: { name: next[0], arguments: JSON.stringify(next[1]) },
          },
        ],
      }
    : { content: "ok" };
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  res.end(
    "data: " +
      JSON.stringify({ choices: [{ delta, finish_reason: next ? "tool_calls" : "stop" }] }) +
      "\n\ndata: [DONE]\n\n",
  );
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
try {
  for (const platform of ["desktop", "mobile", "cli"]) {
    const home = join(root, platform);
    const db = join(home, "app.db");
    mkdirSync(home);
    const flags = platform === "mobile" ? ["--mobile"] : ["--desktop", "--app-db=" + db];
    const client = new ClawAgentClient({
      command: kernel,
      args: ["serve", "--data-home=" + home, ...flags],
      env,
    });
    try {
      await client.start();
      const provider = await client.providerCreate({
        name: "fixture",
        type: "openai-compatible",
        baseUrl: "http://127.0.0.1:" + server.address().port + "/v1",
        apiKey: "fixture-key",
        models: ["fixture"],
      });
      if (platform === "cli") await client.stop();
      for (const [name, prompt, calls] of cases) {
        run = { platform, name, calls: [...calls], requests: [] };
        if (platform === "cli") {
          await promisify(execFile)(
            cli,
            [
              "exec",
              "--json",
              "--data-home",
              home,
              "--app-db",
              db,
              "--cwd",
              workdir,
              "--provider",
              String(provider.id),
              "--model",
              "fixture",
              "--approval",
              "on-write",
              prompt,
            ],
            { env, timeout: 15000 },
          );
        } else {
          const session = await client.sessionStart({
            model: { providerId: provider.id, baseUrl: "", model: "fixture" },
            workdir,
            approvalPolicy: "on-write",
          });
          await new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(Error("Turn timeout")), 15000);
            function onNote({ method, params }) {
              if (method !== "turn/completed" || params.sessionId !== session.sessionId) return;
              clearTimeout(timer);
              client.off("notification", onNote);
              if (params.error) reject(Error(params.error));
              else resolve();
            }
            client.on("notification", onNote);
            client.turnStart(session.sessionId, prompt).catch(reject);
          });
        }
        assert.equal(run.requests.length, run.calls.length + 1);
        if (name === "full")
          assert.equal(
            run.requests
              .at(-1)
              .messages.filter((m) => m.role === "tool")
              .map((m) => JSON.parse(m.content).text)
              .join(""),
            fullText,
          );
        if (!process.argv.includes("--baseline")) {
          if (name === "full") assert.equal(run.requests.length, 2);
          for (const { messages } of run.requests) {
            assert.equal(JSON.stringify(messages).match(/Current local time/g)?.length, 1);
          }
          if (name === "read")
            assert.equal(JSON.parse(run.requests.at(-1).messages.at(-1).content).nextByteOffset, 8192);
          if (name === "search")
            assert.equal(
              run.requests
                .at(-1)
                .messages.at(-1)
                .content.match(/events\.log:/g).length,
              20,
            );
          if (name === "multi") assert.match(JSON.stringify(run.requests.at(-1).messages), /AIClaw context≈/);
        }
        for (const [index, [tool]] of calls.entries()) {
          const content = run.requests[index + 1].messages.filter((m) => m.role === "tool").at(-1)?.content;
          if (tool === "search_files" || tool === "read_file") assert.match(content, /event=0 module=worker/);
        }
        const tokens =
          tokenizer &&
          run.requests.reduce((sum, request) => sum + tokenizer.encode(JSON.stringify(request)).length, 0);
        console.log(JSON.stringify(tokenizer ? { platform, name, tokens } : run));
      }
    } finally {
      await client.stop().catch(() => {});
    }
  }
} finally {
  server.closeAllConnections();
  server.close();
  rmSync(root, { recursive: true, force: true });
}
