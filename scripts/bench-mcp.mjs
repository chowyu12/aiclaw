// Build the agent client, app server and CLI. No external model or MCP service.
// Optional --count uses js-tiktoken via NODE_PATH as in bench-agent-context.mjs.
// For --mobile provide MCP_CERT, MCP_KEY and an app server trusting that loopback
// certificate via AICLAW_TEST_MOBILE_KERNEL. Never disable TLS verification.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { execFile } from "node:child_process";
import { createServer } from "node:http";
import { createServer as https } from "node:https";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";
import { setTimeout as delay } from "node:timers/promises";
import { ClawAgentClient } from "../packages/agent-client/dist/index.js";

const enc = process.argv.includes("--count")
  ? createRequire(import.meta.url)("js-tiktoken").getEncoding("o200k_base")
  : null;
const baseline = process.argv.includes("--baseline");
const bin = resolve(import.meta.dirname, "../tools/claw-agent-rs/target/debug");
const ext = process.platform === "win32" ? ".exe" : "";
const kernel = process.env.AICLAW_TEST_KERNEL || join(bin, "aiclaw-app-server" + ext);
const cli = process.env.AICLAW_TEST_CLI || join(bin, "aiclaw" + ext);
const names = ["warehouse", "delivery", "weather"];
const repeats = Number(process.env.MCP_REPEATS || 1);
let run;
async function read(req) {
  let data = "";
  for await (const chunk of req) data += chunk;
  return JSON.parse(data);
}
async function remote(req, res) {
  if (req.method !== "POST") {
    res.writeHead(405);
    res.end();
    return;
  }
  const { id, method, params } = await read(req);
  const server = req.url.slice(1);
  if (id == null) {
    res.writeHead(202);
    res.end();
    return;
  }
  let result;
  if (method === "initialize") {
    run.starts.push(server);
    if (!run.first) run.beforeFirst++;
    await delay(150);
    result = {
      protocolVersion: "2025-11-25",
      capabilities: { tools: {} },
      serverInfo: { name: server, version: "1" },
    };
  } else if (method === "tools/list") {
    run.lists.push(server);
    result = {
      tools: [
        {
          name: "lookup",
          description: "Read " + server + " records by key.",
          inputSchema: { type: "object", properties: { key: { type: "string" } }, required: ["key"] },
          annotations: { readOnlyHint: true },
        },
      ],
    };
  } else if (method === "tools/call") {
    run.calls.push(server);
    assert.equal(params.name, "lookup");
    assert.equal(params.arguments.key, "A1");
    result = { content: [{ type: "text", text: server + " A1=3721" }] };
  } else throw Error(method);
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify({ jsonrpc: "2.0", id, result }));
}
const model = createServer(async (req, res) => {
  const { messages, tools } = await read(req);
  const step = run.requests.length;
  if (step === 0) run.first = performance.now() - run.start;
  run.requests.push({ messages, tools });
  const available = tools.map((t) => t.function.name);
  const lookup = available.find((n) => n.startsWith("mcp__" + run.target + "__lookup_"));
  let delta = { content: "hello" };
  if (run.name !== "chat") {
    if (messages.at(-1).role === "tool" && messages.at(-1).content.includes(run.target + " A1=3721"))
      delta = { content: "3721" };
    else if (step < 2 && (lookup || available.includes("tool_search"))) {
      const fn = lookup
        ? { name: lookup, arguments: '{"key":"A1"}' }
        : { name: "tool_search", arguments: JSON.stringify({ query: run.target }) };
      delta = { tool_calls: [{ index: 0, id: "lookup" + step, type: "function", function: fn }] };
    } else delta = { content: "missing" };
  }
  res.writeHead(200, { "content-type": "text/event-stream" });
  res.end(
    "data: " +
      JSON.stringify({ choices: [{ delta, finish_reason: delta.tool_calls ? "tool_calls" : "stop" }] }) +
      "\n\ndata: [DONE]\n\n",
  );
});
const listen = (s) =>
  new Promise((resolve) => s.listen(0, "127.0.0.1", () => resolve("127.0.0.1:" + s.address().port)));
const mobile = process.argv.includes("--mobile");
const mcp = mobile
  ? https({ key: readFileSync(process.env.MCP_KEY), cert: readFileSync(process.env.MCP_CERT) }, remote)
  : createServer(remote);
const url = (mobile ? "https" : "http") + "://" + (await listen(mcp));
const baseUrl = "http://" + (await listen(model)) + "/v1";
const root = mkdtempSync(join(tmpdir(), "mcp-bench-"));
const env = { ...process.env, HOME: root, USERPROFILE: root };
const workdir = join(root, "workspace");
mkdirSync(workdir);
try {
  for (const platform of mobile ? ["mobile"] : ["desktop", "cli"]) {
    for (let trial = 0; trial < repeats; trial++) {
      const home = join(root, platform + trial),
        db = join(home, "app.db");
      mkdirSync(home);
      const servers = Object.fromEntries(
        names.map((name) => [name, { url: url + "/" + name, enabled: true }]),
      );
      if (platform === "desktop")
        writeFileSync(
          join(home, "mcp-servers.json"),
          JSON.stringify(
            names.map((name) => ({ id: name, label: name, transport: "http", ...servers[name] })),
          ),
        );
      if (platform === "cli")
        writeFileSync(join(home, "config.json"), JSON.stringify({ mcpServers: servers }));
      const client = new ClawAgentClient({
        command: mobile ? process.env.AICLAW_TEST_MOBILE_KERNEL || kernel : kernel,
        args: ["serve", "--data-home=" + home, ...(mobile ? ["--mobile"] : ["--desktop", "--app-db=" + db])],
        env,
      });
      try {
        await client.start();
        const provider = await client.providerCreate({
          name: "fixture",
          type: "openai-compatible",
          baseUrl,
          apiKey: "fixture-key",
          models: ["fixture"],
        });
        if (platform === "cli") await client.stop();
        let session;
        for (const [name, prompt] of [
          ["chat", "你好"],
          ["direct", "用 warehouse 查询 A1"],
          ["repeat", "再用 warehouse 查询 A1"],
          ["cached", "用 warehouse 查询 A1"],
          ["search", "查询快递编号 A1"],
        ]) {
          run = {
            name,
            target: name === "search" ? "delivery" : "warehouse",
            starts: [],
            beforeFirst: 0,
            lists: [],
            calls: [],
            requests: [],
            start: performance.now(),
          };
          let answer;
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
              { env, timeout: 20000 },
            );
            answer = stdout
              .trim()
              .split("\n")
              .map((s) => JSON.parse(s))
              .findLast((e) => e.type === "message.completed")?.text;
          } else {
            if (name !== "repeat")
              session = await client.sessionStart({
                model: { providerId: provider.id, baseUrl: "", model: "fixture" },
                workdir,
                approvalPolicy: "on-write",
                ...(mobile ? { mcpServers: servers } : {}),
              });
            await new Promise((resolve, reject) => {
              const timeout = setTimeout(() => reject(Error("Turn timed out")), 20000);
              function onNote({ method, params }) {
                if (params.sessionId !== session.sessionId) return;
                if (method === "item/completed" && params.item?.kind === "agentMessage")
                  answer = params.item.text;
                if (method === "turn/completed") {
                  clearTimeout(timeout);
                  client.off("notification", onNote);
                  if (params.error) reject(Error(params.error));
                  else resolve();
                }
              }
              client.on("notification", onNote);
              client.turnStart(session.sessionId, prompt).catch(reject);
            });
          }
          const passed =
            answer === (name === "chat" ? "hello" : "3721") &&
            JSON.stringify(run.calls) === JSON.stringify(name === "chat" ? [] : [run.target]);
          const total = performance.now() - run.start;
          const tokens = enc && run.requests.reduce((n, r) => n + enc.encode(JSON.stringify(r)).length, 0);
          const warm = name === "repeat" && platform !== "cli";
          const expected = warm ? [] : baseline ? names : name === "chat" ? [] : [run.target];
          console.log(
            JSON.stringify({
              platform,
              trial,
              name,
              first: Math.round(run.first),
              total: Math.round(total),
              tokens,
              starts: run.starts,
              beforeFirst: run.beforeFirst,
              lists: run.lists,
              calls: run.calls,
              requests: run.requests.length,
              passed,
            }),
          );
          assert.ok(passed);
          if (!baseline && name === "search") {
            const [initial, discovered, final] = run.requests;
            const namesOf = (request) => request.tools.map((t) => t.function.name);
            assert.ok(namesOf(initial).includes("read_file"));
            assert.ok(!namesOf(discovered).includes("read_file"));
            const target = namesOf(discovered).find((n) => n.startsWith("mcp__delivery__lookup_"));
            assert.ok(target);
            assert.deepEqual(JSON.parse(discovered.messages.at(-1).content).loaded, [target]);
            assert.ok(namesOf(final).includes("read_file"));
          }
          if (!baseline && (name === "search" || (name === "cached" && platform !== "cli")))
            assert.equal(run.beforeFirst, 0);
          assert.deepEqual(run.starts.sort(), [...expected].sort());
          assert.deepEqual(run.lists.sort(), [...expected].sort());
        }
      } finally {
        await client.stop().catch(() => {});
      }
    }
  }
} finally {
  for (const s of [mcp, model]) {
    s.closeAllConnections();
    s.close();
  }
  rmSync(root, { recursive: true, force: true });
}
