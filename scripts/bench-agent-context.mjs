// Replay deterministic Chat Completions turns through the desktop/mobile
// runtime and the CLI. No credentials, real providers or user files required.
// "passed" checks scripted tool availability, results and final delivery, not LLM reasoning.
// Build agent-client, aiclaw and aiclaw-app-server first. Default output is JSONL.
// For token counts without adding a project dependency:
//   npm install --prefix /tmp/agent-meter js-tiktoken@1.0.21
//   NODE_PATH=/tmp/agent-meter/node_modules node scripts/bench-agent-context.mjs --count
// Add --long to both runs for five four-file batches and two paged lookups.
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
const xlsx = createRequire(import.meta.url)("xlsx");
const book = xlsx.utils.book_new();
xlsx.utils.book_append_sheet(
  book,
  xlsx.utils.aoa_to_sheet([
    ["地区", "销量"],
    ["北区", 3721],
    ["南区", 1800],
  ]),
  "Sales",
);
const cases = [
  ["chat", "你好", []],
  ["goal", "查看当前目标。", [["get_goal", {}]]],
  [
    "discover",
    "读取工作区中唯一的工作簿，查出北区销量。",
    [
      ["list_dir", {}],
      ["read_office", { path: "sales.xlsx", sheet: "Sales" }],
    ],
  ],
  ["describe", "列出最近的聊天记录。", [["list_threads", { limit: 2 }]]],
  ["search", "找出 events.log 中最早的三条 worker 记录。", [search]],
  ["read", "读取 events.log 开头，确认第一条任务的状态。", [read]],
  ["full", "读取 full.log 的全部内容。", [["read_file", { path: "full.log" }]]],
  [
    "multi",
    "查看工作区文件，检查 worker 样例和日志开头，再确认本地时间。",
    [["list_dir", {}], search, read, ["current_time", {}]],
  ],
];
const long = process.argv.includes("--long");
const baseline = process.argv.includes("--baseline");
const files = new Map();
if (long) {
  cases.length = 0;
  for (const [name, period] of [
    ["repeated", 2],
    ["mixed", 10],
    ["distinct", 20],
  ]) {
    const calls = Array.from({ length: 20 }, (_, i) => {
      const index = i % period;
      const path = "part-" + index + ".log";
      const text = rows.slice(0, 4050) + "\n核验🧪记录-" + index + "\n" + rows.slice(4050, 7200);
      files.set(path, text);
      writeFileSync(join(workdir, path), text);
      return ["read_file", { path }];
    });
    cases.push([name, "仅限读取，按清单核对 20 份日志，最后复查最早两份的核验记录。", calls]);
  }
}

// Simulated provider: use only model-visible pages for the final answer.
// Compare each reassembled tool result against its original wire representation.
function recall(messages, step) {
  if (step === 0) return;
  const outputs = messages.filter((m) => m.role === "tool");
  if (step <= 5) {
    const batch = outputs.slice(-4);
    assert.equal(outputs.length, step * 4);
    for (const [i, m] of batch.entries()) {
      const index = (step - 1) * 4 + i;
      assert.equal(JSON.parse(m.content).text, files.get(run.calls[index][1].path));
      if (index < 2) run.originals.push(m.content);
    }
    if (step < 5) return;
    for (const [i, m] of outputs.slice(0, 2).entries()) {
      if (baseline) {
        assert.equal(m.content, run.originals[i]);
        run.recalled.push(m.content);
      } else {
        run.calls.push(["read_tool_output", { output_id: m.content.match(/output_id=([a-f0-9]{32})/)[1] }]);
      }
    }
  } else {
    for (const [i, m] of outputs.slice(-2).entries()) {
      const page = JSON.parse(m.content);
      assert.equal(page.complete, true);
      assert.equal(page.offset, Buffer.byteLength(run.buffers[i]));
      run.buffers[i] += page.text;
      if (step === 6) {
        assert.ok(page.hasMore && page.nextOffset > 0);
        run.calls.push([
          "read_tool_output",
          { output_id: run.calls[20 + i][1].output_id, offset: page.nextOffset },
        ]);
      } else {
        assert.equal(page.hasMore, false);
        assert.equal(run.buffers[i], run.originals[i]);
        run.recalled.push(run.buffers[i]);
        run.restored++;
      }
    }
  }
  if (run.recalled.length === 2)
    run.reply = run.recalled.map((s) => JSON.parse(s).text.match(/核验🧪记录-\d+/)[0]).join(",");
}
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
  if (long) {
    try {
      recall(messages, step);
    } catch (error) {
      run.failure = error.message.slice(0, 250);
    }
  }
  // The fixture may only call tools actually advertised by the current sample.
  // Include the entire extra round when a schema has to be discovered first.
  const available = new Set(tools.map((t) => t.function.name));
  const start = long ? Math.min(5, step) * 4 + Math.max(0, step - 5) * 2 : step;
  const wanted = run.calls[start]?.[0];
  if (wanted && !available.has(wanted)) {
    if (step === 1 && run.name === "discover" && available.has("tool_search")) {
      run.calls.splice(step, 0, ["tool_search", { query: "read excel", limit: 1 }]);
    } else if (step === 0 && run.name === "describe" && available.has("tool_describe")) {
      run.calls.unshift(["tool_describe", { name: wanted }]);
    } else {
      run.failure = "Missing tool: " + wanted;
    }
  }
  const next = !run.failure && run.calls[start];
  const delta = next
    ? {
        tool_calls: run.calls
          .slice(start, start + (long ? (step < 5 ? 4 : 2) : 1))
          .map(([name, args], index) => ({
            index,
            id: "call_" + (start + index),
            type: "function",
            function: { name, arguments: JSON.stringify(args) },
          })),
      }
    : { content: run.reply ?? "ok" };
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
        if (name === "discover") xlsx.writeFile(book, join(workdir, "sales.xlsx"));
        run = {
          platform,
          name,
          calls: [...calls],
          requests: [],
          originals: [],
          recalled: [],
          restored: 0,
          buffers: ["", ""],
        };
        if (platform === "cli") {
          const { stdout } = await promisify(execFile)(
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
            { env, timeout: 45000, maxBuffer: 4194304 },
          );
          const events = stdout
            .trim()
            .split("\n")
            .map((line) => JSON.parse(line));
          run.answer = events.findLast((event) => event.type === "message.completed")?.text;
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
          const history = await client.sessionHistory(session.sessionId);
          if (long) {
            const reads = history.filter((item) => item.kind === "toolCall" && item.toolName === "read_file");
            assert.equal(reads.length, 20);
            for (const [i, item] of reads.entries()) {
              assert.equal(JSON.parse(item.toolResult).text, files.get(calls[i][1].path));
            }
          }
          run.answer = history.findLast((item) => item.kind === "agentMessage")?.text;
        }
        if (name === "discover") rmSync(join(workdir, "sales.xlsx"));
        try {
          assert.ok(!run.failure, run.failure);
          assert.equal(run.answer, long ? "核验🧪记录-0,核验🧪记录-1" : "ok");
          if (long) {
            assert.equal(run.restored, baseline ? 0 : 2);
            for (const { messages } of run.requests)
              assert.equal(JSON.stringify(messages).split(prompt).length, 2);
          }
          assert.equal(run.requests.length, long ? (baseline ? 6 : 8) : run.calls.length + 1);
          const result = run.requests.at(-1).messages.at(-1).content;
          if (name === "goal") assert.equal(result, "null");
          if (name === "discover") {
            assert.match(run.requests[1].messages.at(-1).content, /sales\.xlsx/);
            assert.match(result, /北区/);
            assert.match(result, /3721/);
          }
          if (name === "describe") assert.ok(Array.isArray(JSON.parse(result).threads));
          if (name === "multi") {
            const outputs = run.requests.at(-1).messages.filter((m) => m.role === "tool");
            assert.ok(JSON.parse(outputs[0].content).entries.includes("events.log"));
            assert.match(outputs.at(-1).content, /UTC/);
          }
          if (name === "search") assert.match(result, /event=2 module=worker/);
          if (name === "read") assert.match(result, /task=0 status=completed/);
          if (name === "full")
            assert.equal(
              run.requests
                .at(-1)
                .messages.filter((m) => m.role === "tool")
                .map((m) => JSON.parse(m.content).text)
                .join(""),
              fullText,
            );
          if (!baseline) {
            if (name === "discover" || name === "describe") {
              assert.equal(run.requests.length, calls.length + 2);
              const loaded = run.requests.at(-2);
              const target = calls.at(-1)[0];
              assert.deepEqual(JSON.parse(loaded.messages.at(-1).content).loaded, [target]);
              assert.equal(loaded.tools.filter((t) => t.function.name === target).length, 1);
            }
            if (name === "chat") {
              const names = run.requests[0].tools.map((t) => t.function.name);
              assert.ok(names.includes("tool_search") && names.includes("tool_describe"));
              assert.ok(!names.includes("get_goal") && !names.includes("write_docx"));
            }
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
            if (name === "multi")
              assert.match(JSON.stringify(run.requests.at(-1).messages), /AIClaw context≈/);
          }
          for (const [index, [tool]] of (long ? [] : run.calls).entries()) {
            const content = run.requests[index + 1].messages.filter((m) => m.role === "tool").at(-1)?.content;
            if (tool === "search_files" || tool === "read_file")
              assert.match(content, /event=0 module=worker/);
          }
        } catch (error) {
          run.failure = error.message;
          console.error(platform, name, error.message);
          process.exitCode = 1;
        }
        const tokens =
          tokenizer &&
          run.requests.reduce((sum, request) => sum + tokenizer.encode(JSON.stringify(request)).length, 0);
        console.log(
          JSON.stringify(
            tokenizer || long
              ? {
                  platform,
                  name,
                  tokens,
                  ...(long ? { restored: run.restored, recalled: run.recalled.length } : {}),
                  requests: run.requests.length,
                  passed: !run.failure,
                }
              : run,
          ),
        );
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
