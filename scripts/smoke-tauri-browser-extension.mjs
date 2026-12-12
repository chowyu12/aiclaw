import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { createServer } from 'node:http';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import browserFixture from './browser-test-fixture.cjs';
import assert from 'node:assert/strict';

const browserBinary = process.argv[2];
if (!browserBinary) {
  throw new Error("Usage: node scripts/smoke-tauri-browser-extension.mjs /path/to/Chrome-or-Edge");
}
const root = fileURLToPath(new URL("..", import.meta.url));
const built = spawnSync("cargo", ["test", "--locked", "--no-run", "--message-format=json",
  "--manifest-path", "apps/desktop/src-tauri/Cargo.toml", "--features", "custom-protocol"], {
  cwd: root, encoding: "utf8", env: { ...process.env, CARGO_INCREMENTAL: "0" },
});
if (built.error) throw built.error;
assert.equal(built.status, 0, built.stderr + built.stdout);
const executable = built.stdout.trim().split("\n").map(line => JSON.parse(line)).find(
  item => item.reason === "compiler-artifact" && item.target?.name === "aiclaw-desktop" && item.profile?.test && item.executable
)?.executable;
assert.ok(executable, "Cargo did not produce the desktop test runner");
const directory = await mkdtemp(resolve(tmpdir(), "aiclaw-extension-smoke-"));
const profile = resolve(directory, 'profile');
const downloads = resolve(directory, 'downloads');
await mkdir(resolve(profile, 'Default'), { recursive: true });
await mkdir(downloads);
await writeFile(resolve(downloads, 'receipt.txt'), 'Existing file');
await writeFile(resolve(profile, 'Default', 'Preferences'), JSON.stringify({
  download: {default_directory: downloads, prompt_for_download: false}
}));
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
let bridge;
let bridgeOutput = "";
let bridgeError = "";

const waitUntil = async (operation, label, ms = 16000, checkBridge = true) => {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    const found = await operation().catch(() => undefined);
    if (found) return found;
    if (checkBridge && bridge.exitCode !== null) throw new Error(`${label}: bridge stopped ${bridgeOutput} ${bridgeError}`);
    await sleep(100);
  }
  throw new Error(`${label}: timed out; ${bridgeOutput} ${bridgeError}`);
};
const fixture = browserFixture.browserTasks();
const web = createServer((request, response) => {
  if (fixture.handle(request, response)) return;
  if (request.url === "/failed") {
    response.writeHead(404).end();
    return;
  }
  response.writeHead(200, {"Content-Type":"text/html","Set-Cookie":"download_fixture=1; Path=/; HttpOnly; SameSite=Lax"});
  response.end(request.url === "/second"
    ? "<title>Edge test second</title><main>Second fixture body</main>"
    : "<title>Edge test first</title><main>First fixture body<button id='inspect'>Inspect</button><input aria-label='Name'><select aria-label='Color'><option value='red'>Red</option><option value='blue'>Blue</option></select><p id='result'></p><a href='/second'>Go to second</a><a href='/download-report'>Download report</a><a href='/failed'>Broken download</a><a href='/download-slow'>Slow download</a><p id='scroll'>At top</p><div style='height:1800px'></div><script>addEventListener('scroll',()=>document.querySelector('#scroll').textContent=scrollY>0?'Scrolled down':'At top');let count=0;document.querySelector('#inspect').onclick=()=>{document.querySelector('#result').textContent=++count===2?'Clicked twice':document.querySelector('input').value+' '+document.querySelector('select').value;document.activeElement.blur();};</script></main>");
});
let browser;
let debuggerOutput = "";
try {
  web.listen(0, "127.0.0.1");
  await once(web, "listening");
  const extensionPath = resolve(root, "apps/browser-extension");
  const page = `http://127.0.0.1:${web.address().port}/`;
  bridge = spawn(executable, ["native_extension_actions_and_cleanup", "--ignored", "--nocapture"], {
    env: { ...process.env, AICLAW_BROWSER_FIXTURE: page, AICLAW_BROWSER_FIXTURE_DOWNLOADS: downloads }
  });
  bridge.stdout.on("data", (chunk) => bridgeOutput += chunk);
  bridge.stderr.on("data", (chunk) => bridgeError += chunk);
  await waitUntil(async () => bridgeOutput.includes("EXTENSION_FIXTURE_LISTENING"), "Rust listener");
  browser = spawn(browserBinary, [
    "--headless=new", "--window-size=1280,800", "--no-first-run", "--no-default-browser-check", "--disable-sync",
    "--disable-background-networking", "--remote-debugging-port=0", `--user-data-dir=${profile}`,
    `--disable-extensions-except=${extensionPath}`, `--load-extension=${extensionPath}`, page,
  ]);
  browser.on("error", error => { debuggerOutput += String(error); });
  browser.stderr.on("data", (chunk) => debuggerOutput += chunk);
  const port = await waitUntil(async () => (await readFile(resolve(profile,"DevToolsActivePort"),"utf8")).split("\n")[0], "Edge test debugger");
  const pair = await waitUntil(async () => (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json())
    .find((tab) => tab.url === "chrome-extension://doofgbncfflbmekanpfocimbideeiadd/pair.html"), "extension pairing page");
  async function requestCdp(method, params, target = pair.webSocketDebuggerUrl) {
    const ws = new WebSocket(target);
    return await new Promise((resolve, reject) => {
      ws.addEventListener("error", reject, {once:true});
      ws.addEventListener("open", () => ws.send(JSON.stringify({id:1,method,params})),{once:true});
      ws.addEventListener("message", (event) => {
        const reply=JSON.parse(event.data);
        if (reply.id!==1) return;
        ws.close();
        if (reply.error || reply.result?.exceptionDetails) reject(new Error(JSON.stringify(reply)));
        else resolve(reply.result);
      });
    });
  }
  const devtools = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
  await requestCdp("Browser.setDownloadBehavior", {behavior:"allow",downloadPath:downloads}, devtools.webSocketDebuggerUrl);
  const evaluate = async (expression) => (await requestCdp("Runtime.evaluate",{expression,returnByValue:true}))?.result?.value;
  await waitUntil(async () => {
    const shown = await evaluate("document.getElementById('code').textContent");
    const latest = Array.from(bridgeOutput.matchAll(/EXTENSION_FIXTURE_PAIR (\d{4})/g)).at(-1)?.[1];
    return latest && shown === latest;
  }, "matching pairing codes");
  // Pairing opens its own tab. Bring the fixture forward so Chromium delivers its scroll events.
  const fixtureTab = (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()).find(tab => tab.url === page);
  await requestCdp("Page.bringToFront", {}, fixtureTab.webSocketDebuggerUrl);
  await evaluate("document.getElementById('allow').click(); true");
  await waitUntil(async () => bridgeOutput.includes("EXTENSION_FIXTURE_DISCONNECT"),
    "adopt, read, navigate, go back and scoped close", 115000);
  const [status] = bridge.exitCode === null ? await once(bridge,"exit") : [bridge.exitCode];
  assert.equal(status,0,bridgeOutput + bridgeError);
  await waitUntil(async () => {
    const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    return targets.some((tab) => tab.url === page) && !targets.some((tab) => tab.url === page + "second");
  }, "disconnect cleaned up only AIClaw's tab", 12000, false);
  console.log("Verified browser pairing, tab operations, scrolling, screenshots, authenticated downloads, cancellation and disconnect cleanup.");

} catch (error) {
  console.error(debuggerOutput.slice(-800), String(error));
  process.exitCode = 1;
} finally {
  if (browser?.exitCode === null && browser?.signalCode === null && browser.pid) {
    const done = once(browser, "exit");
    browser.kill("SIGTERM");
    await Promise.race([done, sleep(3000)]);
  }
  if (bridge?.exitCode === null) bridge.kill("SIGTERM");
  web.closeAllConnections();
  web.close();
  await rm(directory, { recursive: true, force: true });

}
