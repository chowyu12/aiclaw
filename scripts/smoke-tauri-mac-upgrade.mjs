import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import {
  closeSync, createReadStream, existsSync, mkdirSync, mkdtempSync, openSync,
  readFileSync, rmSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { createContext, runInContext } from "node:vm";
import ts from "typescript";

const legacyTag = "v3.15.18";
const legacyCommit = "cacca1a6f3f7617682101794a5d5237063f89f4b";
const legacyDigest = {
  arm64: "fa625fade0c9a9c8edd05d4b4c2325a7aaf291d143bcefcf5245ca58a1b57cfb",
  x64: "5a03cd9c7dc69fc3b8ffcb8aa248a220c0aa8805c83fdb191bdfc3519ea0984a",
};

function execute(command, args, options = {}) {
  return execFileSync(command, args, { encoding: "utf8", timeout: 120_000, ...options }).trim();
}

async function sha256(path) {
  const hash = createHash("sha256");
  for await (const data of createReadStream(path)) hash.update(data);
  return hash.digest("hex");
}

function getBundle(appParent) {
  return execute("/usr/bin/find", [appParent, "-maxdepth", "3", "-name", "AIClaw.app", "-print", "-quit"]);
}

function plist(bundle, key) {
  return execute("/usr/bin/plutil", ["-extract", key, "raw", join(bundle, "Contents", "Info.plist")]);
}

function sqlite(db, sql) {
  return execute("/usr/bin/sqlite3", ["-cmd", ".timeout 2000", db, sql]);
}

async function until(description, check, limitMs = 30_000) {
  const deadline = Date.now() + limitMs;
  while (Date.now() < deadline) {
    if (check()) return;
    await delay(125);
  }
  throw new Error("Timed out waiting for " + description);
}

function watch(child) {
  const result = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code, signal) => resolve({ code, signal }));
  });
  return { child, result };
}

async function stop(instance, signal = "SIGTERM") {
  if (!instance) return;
  const alive = () => instance.child.exitCode === null && instance.child.signalCode === null;
  if (alive()) {
    instance.child.kill(signal);
    await until("test process to stop", () => !alive(), 4000).catch(() => instance.child.kill("SIGKILL"));
  }
  await instance.result.catch(() => {});
}

function loadLegacyUpdater(app, launch, pid, logStatus) {
  const source = execute("git", ["show", `${legacyCommit}:apps/desktop/src/main/updater.ts`]);
  const file = ts.createSourceFile("updater.ts", source, ts.ScriptTarget.ESNext, true);
  const updater = file.statements.find(node => ts.isClassDeclaration(node) && node.name?.text === "Updater");
  const method = updater?.members.find(node => ts.isMethodDeclaration(node) && node.name.getText(file) === "replaceAndRelaunch");
  assert(method, "The pinned Electron updater must expose its macOS replacement method");
  const context = createContext({
    app, resolve, dirname, basename, join, openSync, closeSync,
    spawn: launch, process: { pid }, logStatus,
  });
  // Execute the replacement method from the published source with only Electron's
  // file locations and child-process launcher supplied by the isolated harness.
  const input = `class LegacyUpdater { log = logStatus; ${method.getText(file)} }; globalThis.updater = new LegacyUpdater();`;
  const { outputText } = ts.transpileModule(input, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  });
  runInContext(outputText, context, { timeout: 1000 });
  return context.updater;
}

async function main(candidateZip, version) {
  assert.equal(process.platform, "darwin");
  assert(legacyDigest[process.arch], "Expected an Intel or arm64 macOS runner");
  assert(/^[0-9]+\.[0-9]+\.[0-9]+$/.test(version), "Expected candidate version");
  candidateZip = resolve(candidateZip);
  const temp = mkdtempSync(join(tmpdir(), "aiclaw-mac-upgrade-"));
  const home = join(temp, "home");
  const userData = join(home, "Library/Application Support/aiclaw");
  const agentHome = join(userData, "agent-home");
  const settings = join(home, ".aiclaw");
  const db = join(agentHome, "sessions.db");
  const bundle = join(temp, "Test user's apps", "AIClaw.app");
  const executable = join(bundle, "Contents/MacOS/AIClaw");
  const opened = join(temp, "opened.txt");
  const log = join(userData, "update-install.log");
  const helpers = join(temp, "bin");
  for (const path of [agentHome, settings, dirname(bundle), helpers]) mkdirSync(path, { recursive: true });
  writeFileSync(join(helpers, "open"), '#!/bin/sh\nprintf "%s\\n" "$1" > "$AICLAW_OPEN_RECEIPT"\n', { mode: 0o755 });
  const env = {
    ...process.env, HOME: home, TMPDIR: temp, AICLAW_OPEN_RECEIPT: opened,
    PATH: `${helpers}:/usr/bin:/bin:/usr/sbin:/sbin`,
  };
  const app = { getPath: name => ({ exe: executable, userData })[name] };
  let previous;
  let replacement;
  let upgraded;
  try {
    const archive = join(temp, "legacy.zip");
    execute("/usr/bin/curl", [
      "--fail", "--silent", "--show-error", "--location", "--retry", "2",
      "--proto", "=https", "--proto-redir", "=https", "--output", archive,
      `https://github.com/chowyu12/aiclaw/releases/download/${legacyTag}/AIClaw-${legacyTag}-mac-${process.arch}.zip`,
    ]);
    assert.equal(await sha256(archive), legacyDigest[process.arch], "Published Electron archive digest");
    const extracted = join(temp, "legacy-extracted");
    execute("/usr/bin/ditto", ["-x", "-k", archive, extracted]);
    const legacyBundle = getBundle(extracted);
    assert(legacyBundle, "Published archive is missing AIClaw.app");
    execute("/usr/bin/ditto", [legacyBundle, bundle]);
    assert.equal(plist(bundle, "CFBundleExecutable"), "AIClaw");
    assert.equal(plist(bundle, "CFBundleShortVersionString"), legacyTag.slice(1));
    assert.equal(plist(bundle, "CFBundleIdentifier"), "com.github.chowyu12.aiclaw");
    const before = await sha256(executable);

    // Initialize the real Electron release's Go session schema in the same home
    // the replacement will use. No provider or personal data is configured.
    previous = watch(spawn(join(bundle, "Contents/Resources/claw-agent"), [
      "serve", `--data-home=${agentHome}`, `--app-db=${join(settings, "aiclaw.db")}`,
    ], { env, cwd: home, stdio: ["pipe", "ignore", "inherit"] }));
    previous.child.stdin.on("error", () => {});
    previous.child.stdin.write('{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}\n');
    await until("legacy SQLite schema", () => {
      assert.equal(previous.child.exitCode, null, "Legacy kernel must start");
      return existsSync(db) && sqlite(db, "SELECT count(*) FROM sqlite_schema WHERE name IN ('sessions','work_state')") === "2";
    });
    sqlite(db, `INSERT INTO sessions(id,title,created_at,updated_at,messages)
      VALUES ('upgrade-fixture','Conversation before upgrade',1,1,'[{"role":"user","content":"Historical message"}]');
      INSERT INTO work_state(session_id,kind,body) VALUES ('upgrade-fixture','goal','{"status":"active"}');`);
    const stateBefore = sqlite(db, "SELECT messages FROM sessions WHERE id='upgrade-fixture'");

    const launcher = (command, args, options) => {
      replacement = watch(spawn(command, args, { ...options, env }));
      return replacement.child;
    };
    const statuses = [];
    const updater = loadLegacyUpdater(app, launcher, previous.child.pid, (message) => statuses.push(message));
    updater.replaceAndRelaunch(candidateZip);
    assert(statuses.some((message) => message.endsWith(log)), "Old updater reports the replacement log");
    await until("Electron upgrade helper to begin", () => existsSync(log) && readFileSync(log, "utf8").includes("Starting application replacement"));
    assert.equal(await sha256(executable), before, "Replacement must wait for the old process");
    previous.child.stdin.end();
    await until("legacy process to exit", () => previous.child.exitCode !== null || previous.child.signalCode !== null);
    await until("Electron upgrade helper to exit", () => replacement.child.exitCode !== null || replacement.child.signalCode !== null);
    assert.equal((await replacement.result).code, 0, readFileSync(log, "utf8"));
    assert.equal(readFileSync(opened, "utf8").trim(), bundle, "Old updater requests reopening the replaced app");
    assert.notEqual(await sha256(executable), before);
    assert.equal(plist(bundle, "CFBundleShortVersionString"), version);
    assert.equal(plist(bundle, "CFBundleIdentifier"), "com.github.chowyu12.aiclaw");
    execute("/usr/bin/codesign", ["--verify", "--deep", "--strict", bundle]);

    upgraded = watch(spawn(executable, [], { env, cwd: home, stdio: ["ignore", "ignore", "inherit"] }));
    await until("Tauri runtime to recover the legacy active goal", () => {
      assert.equal(upgraded.child.exitCode, null, "Upgraded application must start");
      return sqlite(db, "SELECT json_extract(body,'$.status') FROM work_state WHERE session_id='upgrade-fixture'") === "paused";
    });
    assert.equal(sqlite(db, "SELECT title FROM sessions WHERE id='upgrade-fixture'"), "Conversation before upgrade");
    assert.equal(sqlite(db, "SELECT messages FROM sessions WHERE id='upgrade-fixture'"), stateBefore);
    console.log("Legacy Electron replacement, Tauri startup and SQLite history checks passed");
  } finally {
    await stop(upgraded);
    await stop(replacement, "SIGKILL");
    await stop(previous);
    rmSync(temp, { recursive: true, force: true });
  }
}

await main(...process.argv.slice(2));
