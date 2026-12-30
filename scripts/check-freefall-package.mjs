// Run the actual packaged executable, without a user session, input or network.
import { spawnSync } from "node:child_process";
import { readdirSync, realpathSync } from "node:fs";
import { dirname, join } from "node:path";
import assert from "node:assert/strict";
import { loadMacSigning, verifyMacBundle } from "./mac-signing.mjs";

// Tauri rejects symlink components in macOS executable paths (including /var).
const executable = realpathSync(process.argv[2]);
if (process.platform === "darwin") {
  const contents = dirname(dirname(executable));
  const resources = join(contents, "Resources/freefall");
  assert.deepEqual(readdirSync(join(contents, "MacOS")), ["AIClaw"]);
  const paths = readdirSync(contents, { recursive: true });
  assert(!paths.some(name => /\.app$|\/bin\/(?:freefall|python[0-9.]*)$/i.test(name)),
    "Unexpected secondary application");
  if (process.env.SIGNED_CANDIDATE === "true") {
    const signing = loadMacSigning();
    const id = "com.github.chowyu12.aiclaw";
    verifyMacBundle(dirname(contents), id, signing);
    verifyMacBundle(join(resources, "libAIClawFreefall.dylib"), id + ".freefall", signing);
    const lib = join(resources, "brain");
    const files = readdirSync(lib, {recursive:true}).filter(f => /\.(so|dylib)$/.test(f)).sort();
    assert(files.includes("python/lib/libpython3.13.dylib"));
    files.forEach((file, i) => verifyMacBundle(join(lib, file), id + ".brain." + i, signing));
    console.log("Verified one AIClaw application and", files.length, "Brain libraries with the pinned certificate");
  }
}
const test = spawnSync(executable, ["--check-freefall"], {
  encoding: "utf8", timeout: 60000, windowsHide: true,
  env: {...process.env, PYTHONHOME: "invalid-host-python", PYTHONPATH: "invalid-host-path"},
});
if (test.error) throw test.error;
assert.equal(test.status, 0, test.stderr);
assert.match(test.stdout, /Freefall in-process check passed\. pid=\d+/);
console.log(test.stdout.trim());
