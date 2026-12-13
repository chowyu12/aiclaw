/** Rust app server → isolated QuickJS worker → fixture tools → incremental wait. */
import { strict as assert } from "node:assert";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { ClawAgentClient } from "../packages/agent-client/dist/index.js";

const repo = resolve(import.meta.dirname, "..");
const targetDir = resolve(repo, process.env.CARGO_TARGET_DIR || "tools/claw-agent-rs/target");
const executable = process.platform === "win32" ? "aiclaw-app-server.exe" : "aiclaw-app-server";
const command = process.env.AICLAW_TEST_KERNEL || join(targetDir, "debug", executable);
if (!existsSync(command)) {
  throw new Error(`${command} 不存在，请先运行 make build-app-server`);
}
const root = mkdtempSync(join(tmpdir(), "aiclaw-code-mode-smoke-"));
const workspace = join(root, "workspace");
mkdirSync(workspace);
const mobile = process.argv.includes("--mobile");
const client = new ClawAgentClient({
  command,
  args: mobile
    ? ["serve", "--mobile", `--data-home=${join(root, "private")}`]
    : ["serve", `--data-home=${join(root, "agent")}`, `--app-db=${join(root, "app", "aiclaw.db")}`],
  env: { ...process.env },
});
let stage = 9;
let requestId = 0;
let archiveId = "";
const largeOutput = "archivable-fixture ".repeat(80).trimEnd();
let failure: unknown;
const server = createServer(async (req, res) => {
  try {
    let body = "";
    for await (const chunk of req) body += chunk;
    const request = JSON.parse(body) as {
      messages: { role: string; content?: unknown }[];
      tools: {function: {name: string; description: string}}[];
    };
    const result = request.messages.filter(message => message.role === "tool").at(-1);
    const output = String(result?.content ?? "");
    let tool: { name: string; arguments: string } | undefined;
    if (stage === 9) {
      assert.ok(request.tools.some(item => item.function.name === "tool_search"));
      assert.ok(!request.tools.some(item => item.function.name === "write_file"));
      tool = { name: "tool_search", arguments: '{"query":"write_file","limit":1}' };
      stage = 10;
    } else if (stage === 10) {
      const match = JSON.parse(output).tools[0];
      assert.equal(match.name, "write_file");
      assert.equal(match.inputSchema, undefined);
      tool = { name: "tool_describe", arguments: '{"name":"write_file"}' };
      stage = 0;
    } else if (stage === 0) {
      assert.ok(JSON.parse(output).tools[0].inputSchema.properties.path);
      tool = { name: "exec", arguments: JSON.stringify({ title: "Verify code mode", yield_time_ms: 5000, code: `
        store('runs', (load('runs') ?? 0) + 1);
        store('retained', {count:7});
        const spec=await tools.tool_describe({name:'write_file'});
        if (!spec.tools[0].inputSchema.properties.path) throw new Error('missing schema');
        await tools.write_file({path:'worker.txt',content:'exactly once'});
        await tools.read_file({path:'worker.txt'});
        notify('phase-one');
        await new Promise(resolve=>setTimeout(resolve,500));
        notify('phase-two');
        return 'phase-three';
      ` }) };
      stage = 1;
    } else if (stage === 1) {
      const cell = /Script running with cell ID (cell_\d+)/.exec(output)?.[1];
      if (cell) tool = { name: "wait", arguments: JSON.stringify({ cell_id: cell, until_complete: true }) };
      else {
        assert.match(output, /phase-two[\s\S]*phase-three/);
        assert.ok(!output.includes("phase-one"), "wait must not replay output already delivered");
        tool = { name: "exec", arguments: JSON.stringify({ title: "Check retained state", code: "return {runs:load('runs'),retained:load('retained')};" }) };
        stage = 2;
      }
    } else if (stage === 4) {
      assert.ok(!request.messages.some(message => message.content === largeOutput), "archive must survive resume");
      tool = { name: "exec", arguments: JSON.stringify({ title: "Check state after remount", code: "return {runs:load('runs'),retained:load('retained')};" }) };
      stage = 5;
    } else if (stage === 5) {
      assert.deepEqual(JSON.parse(output), { runs: 1, retained: { count: 7 } });
      stage = 6;
    } else if (stage === 7) {
      tool = { name: "exec", arguments: JSON.stringify({
        title: "Cancel a pending script write",
        code: "return await tools.write_file({path:'interrupted.txt',content:'must not be written'});",
        yield_time_ms: 5000,
      }) };
      stage = 8;
    } else if (stage === 2) {
      assert.deepEqual(JSON.parse(output), { runs: 1, retained: { count: 7 } });
      stage = 3;
    } else if (stage === 15) {
      tool = { name: "exec", arguments: JSON.stringify({title:"Create an observation",code:`return ${JSON.stringify(largeOutput)};`}) };
      stage = 11;
    } else if (stage === 11) {
      assert.equal(output, largeOutput);
      tool = { name: "context_archive", arguments: '{"action":"list"}' };
      stage = 12;
    } else if (stage === 12) {
      const candidate = JSON.parse(output).candidates.find((item: {bytes: number}) => item.bytes === largeOutput.length);
      assert.ok(candidate);
      tool = { name: "context_archive", arguments: JSON.stringify({action:"archive",id:candidate.id,summary:"The fixture observation was verified."}) };
      stage = 13;
    } else if (stage === 13) {
      assert.ok(!request.messages.some(message => message.content === largeOutput));
      assert.ok(request.messages.some(message => String(message.content).includes("The fixture observation was verified.")));
      assert.ok(request.messages.some(message => String(message.content).includes("Archive a large observation.")));
      archiveId = JSON.parse(output).output_id;
      tool = { name: "read_tool_output", arguments: JSON.stringify({output_id:archiveId,limit:16}) };
      stage = 14;
    } else if (stage === 14) {
      assert.equal(JSON.parse(output).text, largeOutput.slice(0,16));
      stage = 16;
    }
    const delta = tool
      ? { tool_calls: [{ index: 0, id: `call-${++requestId}`, type: "function", function: tool }] }
      : { content: "code-mode verified" };
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    res.end(`data: ${JSON.stringify({ choices: [{ delta, finish_reason: tool ? "tool_calls" : "stop" }] })}\n\ndata: [DONE]\n\n`);
  } catch (error) {
    failure = error;
    res.writeHead(400, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: { message: String(error) } }));
  }
});
await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
try {
  await client.start();
  const provider = await client.providerCreate({ name: "code-mode fixture", type: "openai-compatible", baseUrl: `http://127.0.0.1:${(server.address() as { port: number }).port}/v1`, apiKey: "fixture-key", models: ["fixture"] });
  const session = await client.sessionStart({ model: { providerId: provider.id, baseUrl: "", model: "fixture" }, workdir: workspace, codeMode: true, approvalPolicy: "always" });
  assert.ok(session.tools.includes("exec") && session.tools.includes("wait"));
  let approvals = 0;
  let runtimeUpdates = 0;
  let observePendingApproval: (id: number | string) => void;
  const pendingApproval = new Promise<number | string>(resolve => { observePendingApproval = resolve; });
  client.on("approval", request => {
    if (request.sessionId === session.sessionId && stage === 8) {
      observePendingApproval(request.id);
      return;
    }
    const allowed = request.sessionId === session.sessionId && approvals === 0
      && !existsSync(join(workspace, "worker.txt"));
    if (allowed) approvals++;
    client.respondApproval(request.id, allowed);
  });
  const failures: string[] = [];
  const finished = new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("code-mode smoke exceeded 15 seconds")), 15000);
    client.on("notification", note => {
      const params = note.params as { sessionId?: string; error?: string; item?: { toolFailed?: boolean; toolResult?: string } };
      if (params.sessionId !== session.sessionId) return;
      if (note.method === "turn/runtime") {
        assert.ok(note.params.estimatedTokens > 0);
        assert.ok(note.params.elapsedMs >= 0);
        runtimeUpdates++;
      }
      if (params.item?.toolFailed) failures.push(params.item.toolResult ?? "failed child tool");
      if (note.method === "turn/completed") {
        clearTimeout(timeout);
        if (params.error) reject(new Error(params.error));
        else resolve();
      }
    });
  });
  await client.turnStart(session.sessionId, "Verify isolated code-mode execution.");
  await finished;
  if (failure) throw failure;
  assert.equal(stage, 3);
  assert.equal(approvals, 1);
  assert.deepEqual(failures, []);
  assert.equal(readFileSync(join(workspace, "worker.txt"), "utf8"), "exactly once");
  const archived = new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("context archive turn timed out")), 15000);
    const listener = (note: import("../packages/agent-client/dist/index.js").AgentNotification) => {
      if (note.method !== "turn/completed" || note.params.sessionId !== session.sessionId) return;
      clearTimeout(timeout);
      client.off("notification", listener);
      if (note.params.error) reject(new Error(note.params.error));
      else resolve();
    };
    client.on("notification", listener);
  });
  stage = 15;
  await client.turnStart(session.sessionId, "Archive a large observation.");
  await archived;
  if (failure) throw failure;
  assert.equal(stage, 16);
  assert.ok(runtimeUpdates >= 2);
  const history = await client.sessionHistory(session.sessionId);
  assert.ok(history.some(item => item.toolResult === largeOutput), "archival must not change the user-visible transcript");
  assert.deepEqual(
    history.filter(item => item.parentId).map(item => item.toolName).sort(),
    ["read_file", "write_file"],
    "nested file operations must survive history readback",
  );
  await client.sessionResume(session.sessionId, { mcpServers: {}, skillDirs: [], memoryFile: "", enableComputerUse: false, disableSandbox: false, codeMode: true, approvalPolicy: "always", locale: "en" });
  stage = 4;
  const remounted = new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("remounted code-mode turn timed out")), 15000);
    client.on("notification", note => {
      const params = note.params as { sessionId?: string; error?: string };
      if (params.sessionId === session.sessionId && note.method === "turn/completed") { clearTimeout(timeout); if (params.error) reject(new Error(params.error)); else resolve(); }
    });
  });
  await client.turnStart(session.sessionId, "Check the retained state after remount.");
  await remounted;
  if (failure) throw failure;
  assert.equal(stage, 6);
  stage = 7;
  const interrupted = new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("interrupting the Code Mode worker timed out")), 15000);
    client.on("notification", note => {
      const params = note.params as { sessionId?: string };
      if (params.sessionId === session.sessionId && note.method === "turn/completed") {
        clearTimeout(timer);
        resolve();
      }
    });
  });
  const cancel = async () => {
    const id = await pendingApproval;
    assert.ok(!existsSync(join(workspace, "interrupted.txt")));
    await client.turnInterrupt(session.sessionId);
    await interrupted;
    client.respondApproval(id, true);
    const after = await client.sessionHistory(session.sessionId);
    assert.ok(after.some(item => item.toolName === "write_file" && item.toolFailed));
    assert.ok(!existsSync(join(workspace, "interrupted.txt")));
  };
  await client.turnStart(session.sessionId, "Cancel the pending script write.");
  await Promise.all([cancel(), interrupted]);
  console.log(`PASS: ${mobile ? "embedded mobile QuickJS" : "desktop QuickJS worker"} verified discovery, approvals, incremental wait, stored state, settings remount, nested history and cancellation.`);
} catch (error) {
  throw failure ?? error;
} finally {
  await client.stop().catch(() => undefined);
  server.closeAllConnections();
  await new Promise<void>(resolve => server.close(() => resolve()));
  rmSync(root, { recursive: true, force: true });
}
