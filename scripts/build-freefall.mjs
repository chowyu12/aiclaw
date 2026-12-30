// Build from a pinned commit, never from the user's PATH or an installed Freefall app.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  closeSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  mkdtempSync,
  openSync,
  renameSync,
  rmSync,
} from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
const root = fileURLToPath(new URL("../", import.meta.url));
// Warm the macOS bridge before Tauri starts polling Vite. Direct "tauri dev"
// still runs the same build hook, which checks the fingerprint below.
if (process.argv.includes("--prewarm") && process.platform !== "darwin") process.exit(0);
const revision = "548a00995765f6f5c8c3d8b6a3b9ddf98026ba88";
const out = join(root, "apps/desktop/src-tauri/freefall");
const work = join(root, "apps/desktop/dist/freefall-build");
const repo = join(work, "upstream");
const run = (cmd, args, cwd = repo) => execFileSync(cmd, args, { cwd, stdio: "inherit" });
const read = (path) => readFileSync(path, "utf8");
const target =
  process.env.TAURI_ENV_TARGET_TRIPLE ||
  process.env.TARGET ||
  execFileSync("rustc", ["-vV"], { encoding: "utf8" })
    .match(/^host: (.+)$/m)[1]
    .trim();
const brain = join(out, "brain");
const packageBrain = join(root, "scripts/package-freefall-brain.py");
const pythonVersion = "3.13.18";
const bridge = join(root, "tools/freefall/Bridge.swift");
const dylib = join(out, "libAIClawFreefall.dylib");
const stamp = join(work, "mac-dev.sha256");
const devMac = process.platform === "darwin" && process.argv.includes("--dev")
  && !process.argv.includes("--test-windows") && !process.argv.includes("--check-linux");
// SwiftPM sees a fresh source path on every extraction. Only reuse an exact
// signed output in development; distribution builds always rebuild from Git.
const fingerprint = devMac && createHash("sha256")
  .update(readFileSync(fileURLToPath(import.meta.url)))
  .update(readFileSync(bridge))
  .update(readFileSync(packageBrain))
  .update(readFileSync(join(root, "tools/freefall/worker.py")))
  .update(readFileSync(join(out, "LICENSE")))
  .update(target)
  .update(execFileSync("swiftc", ["--version"], { stdio: "pipe" }))
  .update(execFileSync("xcrun", ["--sdk", "macosx", "--show-sdk-path"]))
  .digest("hex");
const signature = () => fingerprint + ":" + createHash("sha256").update(readFileSync(dylib)).digest("hex");
if (devMac && existsSync(join(brain, "worker.py")) && existsSync(dylib) && existsSync(stamp) && read(stamp) === signature()) {
  console.log("Freefall: using cached macOS bridge");
  process.exit(0);
}
mkdirSync(repo, { recursive: true });
if (!existsSync(join(repo, ".git"))) run("git", ["init", "-q"]);
try {
  execFileSync("git", ["cat-file", "-e", revision + "^{commit}"], { cwd: repo, stdio: "ignore" });
} catch {
  run("git", ["fetch", "--depth=1", "https://github.com/walidboulanouar/freefall.git", revision]);
}
const build = mkdtempSync(join(work, "source-"));
try {
  run("git", [
    "--no-replace-objects",
    "archive",
    "--format=tar",
    "-o",
    join(build, "source.tar"),
    revision,
    "app/Package.swift",
    "app/Sources",
    "app/Tests",
    "clients",
    "LICENSE",
    "src/freefall",
    "scripts/brain-lock.txt",
    "scripts/brain-lock-windows.txt",
  ]);
  run("tar", ["xf", "source.tar"], build);
  if (read(join(build, "LICENSE")).replaceAll("\r", "") !== read(join(out, "LICENSE")).replaceAll("\r", ""))
    throw Error("Update Freefall license");
  if (!process.argv.includes("--test-windows") && !process.argv.includes("--check-linux")) {
    const staged = join(build, "brain");
    run("uv", ["run", "--no-project", "--managed-python", "--python", pythonVersion,
      packageBrain, build, staged], build);
    rmSync(brain, { recursive: true, force: true });
    renameSync(staged, brain);
  }
  if (process.argv.includes("--test-windows")) {
    rustBridge("windows", true);
  } else if (process.argv.includes("--check-linux")) {
    rustBridge("linux", true);
  } else if (process.platform === "darwin") {
    const app = join(build, "app");
    const pkg = join(app, "Package.swift");
    const arch = target.startsWith("aarch64") ? "arm64" : "x86_64";
    writeFileSync(
      pkg,
      read(pkg)
        .replace(
          "products: [",
          'products: [\n        .library(name:"AIClawFreefall", type:.dynamic, targets:["AIClawFreefall"]),',
        )
        .replace(
          "\n    targets: [",
          '\n    targets: [\n        .target(name:"AIClawFreefall", dependencies:["FreefallCore","FreefallClient"], swiftSettings:v5),',
        ),
    );
    mkdirSync(join(app, "Sources/AIClawFreefall"));
    copyFileSync(bridge, join(app, "Sources/AIClawFreefall/Bridge.swift"));
    // Only erase-by-ID accepts zero coordinates. The other shapes always require four.
    const draw = join(app, "Sources/FreefallCore/Draw.swift");
    const pattern = "case .box, .highlight, .ellipse, .erase where n == 4:";
    const source = read(draw);
    if (!source.includes(pattern)) throw Error("Freefall draw validation changed");
    writeFileSync(draw, source.replace(pattern,
      "case .box, .highlight, .ellipse, .erase:\n            guard n == 4 else { break }"));
    const flags = ["-c", "release", "--arch", arch, "--scratch-path", join(work, arch)];
    const args = ["build", ...flags, "--product", "AIClawFreefall"];
    if (devMac) {
      const log = join(work, `swift-${arch}.log`);
      console.log(`Freefall: building ${arch} bridge (Swift diagnostics: ${log})`);
      const fd = openSync(log, "w");
      try {
        execFileSync("swift", args, { cwd: app, stdio: ["ignore", fd, fd] });
      } catch (error) {
        process.stderr.write(read(log));
        throw error;
      } finally {
        closeSync(fd);
      }
    } else {
      run("swift", args, app);
    }
    const bin = execFileSync("swift", ["build", ...flags, "--show-bin-path"], {
      cwd: app,
      encoding: "utf8",
    }).trim();
    const dest = join(build, "libAIClawFreefall.dylib");
    copyFileSync(join(bin, "libAIClawFreefall.dylib"), dest);
    run("codesign", ["--force", "--sign", "-", "--identifier", "com.github.chowyu12.aiclaw.freefall", dest]);
    renameSync(dest, dylib);
    if (devMac) writeFileSync(stamp, signature());
  } else {
    rustBridge(process.platform === "win32" ? "windows" : "linux", false);
  }
} finally {
  rmSync(build, { recursive: true, force: true });
}

function rustBridge(platform, check) {
  const clients = join(build, "clients");
  const crate = join(clients, platform);
  const core = join(clients, "core/src");
  const session = join(core, "session.rs");
  const privacy = join(core, "privacy.rs");
  const manifest = join(crate, "Cargo.toml");
  const lib = join(crate, "src/lib.rs");
  const linux = platform === "linux";
  if (!linux) {
    copyFileSync(join(root, "tools/freefall/windows.rs"), join(core, "aiclaw_windows.rs"));
    copyFileSync(join(root, "tools/freefall/windows_tests.rs"), join(crate, "tests/aiclaw_windows_tests.rs"));
  }
  if (linux || !check) writeFileSync(manifest, read(manifest) + '\n[lib]\ncrate-type=["cdylib"]\n');
  writeFileSync(privacy, read(privacy).replace("pub(crate) fn private_display(", "pub fn private_display("));
  if (linux) {
    writeFileSync(
      session,
      read(session).replace(
        "    fn execute(&mut self, c: &WireCommand)",
        "    pub fn execute(&mut self, c: &WireCommand)",
      ) +
        "\n" +
        read(join(root, "tools/freefall/session.rs")),
    );
  } else {
    // Freefall omits focus from the public table. Keep a local fingerprint
    // from the same UIA read as the frame, without sending field data.
    const capture = "let tree = self.b.ax.tree(target, region, size)?;";
    const source = read(session);
    if (!source.includes(capture)) throw Error("Freefall UIA capture hook changed");
    writeFileSync(
      session,
      source
        .replace("table_serial: u32,", "table_serial: u32, pub focus_stamp: u64,")
        .replace("table_serial: 0,", "table_serial: 0, focus_stamp: 0,")
        .replace(
          capture,
          capture + "\n        self.focus_stamp = aiclaw_windows::focus_stamp(&tree, target);",
        ) + '\n#[path = "aiclaw_windows.rs"] mod aiclaw_windows;\n',
    );
  }
  // Keep the native interrupt monitor but do not install a process-wide SIGUSR1 handler.
  writeFileSync(
    lib,
    read(lib).replaceAll("add_stop_file(stopfile::default_path(), true, &mut stops, &mut monitors);", "") +
      (linux ? "\nmod aiclaw;\n" : "\n#[cfg(windows)] mod aiclaw;\n"),
  );
  copyFileSync(join(root, "tools/freefall/bridge.rs"), join(crate, "src/aiclaw.rs"));
  const cache = join(work, "rust");
  if (!linux && check) {
    run(
      "cargo",
      [
        "test",
        "--locked",
        "--target",
        target,
        "--target-dir",
        cache,
        "-p",
        "freefall-windows",
        "--test",
        "aiclaw_windows_tests",
      ],
      clients,
    );
    return;
  }
  run(
    "cargo",
    [
      check ? "check" : "build",
      "--locked",
      "--release",
      "--target",
      target,
      "--target-dir",
      cache,
      "--lib",
      "-p",
      "freefall-" + platform,
    ],
    clients,
  );
  if (check) return;
  const name = linux ? "libaiclaw_freefall.so" : "aiclaw_freefall.dll";
  copyFileSync(
    join(cache, target, "release", linux ? "libfreefall_linux.so" : "freefall_windows.dll"),
    join(build, name),
  );
  renameSync(join(build, name), join(out, name));
}
