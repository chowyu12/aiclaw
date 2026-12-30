"""Build a temporary offline macOS host for the Freefall Brain integration probe."""
import argparse
from pathlib import Path
import plistlib
import shutil
import subprocess as sp
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
DESKTOP = ROOT / "apps/desktop/src-tauri"
WORK = ROOT / "apps/desktop/dist/freefall-build"


def run(*args, **kwargs):
    return sp.run(args, check=True, **kwargs)


def package(folder, live):
    revision = (ROOT / "scripts/build-freefall.mjs").read_text().split('const revision = "')[1].split('"')[0]
    run("git", "-C", WORK / "upstream", "archive", "-o", folder / "source.tar", revision,
        "src/freefall", "scripts/brain-lock.txt", "app/Sources/FixtureApp",
        "app/Resources/FixtureApp-Info.plist", "LICENSE")
    run("tar", "xf", "source.tar", cwd=folder)
    contents = folder / "AIClaw.app/Contents"
    resources = contents / "Resources"
    binary = contents / "MacOS/AIClaw"
    binary.parent.mkdir(parents=True)
    (contents / "Info.plist").write_bytes(plistlib.dumps(dict(
        CFBundleIdentifier="com.github.chowyu12.aiclaw.brainprobe",
        CFBundleExecutable="AIClaw", CFBundlePackageType="APPL", CFBundleName="AIClaw")))
    name = "freefall_live" if live else "freefall_brain"
    shutil.copy2(DESKTOP / "target/debug/examples" / name, binary)
    if live:
        shutil.copytree(DESKTOP / "freefall", resources / "freefall")
        run("codesign", "--force", "--sign", "-", contents.parent)
        return binary
    shutil.copytree(DESKTOP / "freefall", resources / "native/freefall", ignore=shutil.ignore_patterns("brain"))
    shutil.copytree(folder / "src/freefall", resources / "freefall")
    shutil.copy2(folder / "LICENSE", resources / "LICENSE-Freefall")
    shutil.copy2(ROOT / "tools/freefall/brain_probe.py", resources / "probe.py")

    # Use the same pinned Pillow wheels and hashes as the official macOS Brain.
    lock = (folder / "scripts/brain-lock.txt").read_text().replace("\\\n", "")
    deps = folder / "requirements.txt"
    deps.write_text(next(line for line in lock.splitlines() if line.startswith("pillow==")) + "\n")
    python = Path(sp.check_output(["uv", "python", "find", "--managed-python", "3.13"],
                                  text=True).strip()).resolve()
    run("uv", "pip", "install", "--python", python, "--target", resources,
        "--require-hashes", "-r", deps)
    lib = resources / "python/lib"
    shutil.copytree(python.parent.parent / "lib/python3.13", lib / "python3.13",
                    ignore=shutil.ignore_patterns("__pycache__", "site-packages", "test", "idlelib"))
    shutil.copy2(python.parent.parent / "lib/libpython3.13.dylib", lib)
    (resources / "python/bin").mkdir()
    run("codesign", "--force", "--sign", "-", contents.parent)
    return binary


def fixture_app(folder):
    contents = folder / "FixtureApp.app/Contents"
    binary = contents / "MacOS/FixtureApp"
    binary.parent.mkdir(parents=True)
    shutil.copy2(folder / "app/Resources/FixtureApp-Info.plist", contents / "Info.plist")
    source = folder / "app/Sources/FixtureApp/main.swift"
    # Report the actual search handler's value independently of the planner.
    needle = "        results = query.isEmpty"
    code = source.read_text()
    if code.count(needle) != 1:
        raise RuntimeError("fixture search handler changed")
    source.write_text(code.replace(needle, '        FileHandle.standardOutput.write(Data((result + "\\n").utf8))\n' + needle))
    run("swiftc", source, "-o", binary)
    run("codesign", "-s", "-", "--force", contents.parent)
    return binary


def main():
    if sys.platform != "darwin":
        raise SystemExit("macOS only")
    parser = argparse.ArgumentParser()
    parser.add_argument("--live", nargs=2, metavar=("PROVIDER_ID", "MODEL"))
    live = parser.parse_args().live
    run("node", ROOT / "scripts/build-freefall.mjs", "--dev")
    run("cargo", "build", "--locked", "--example", "freefall_live" if live else "freefall_brain", cwd=DESKTOP)
    with tempfile.TemporaryDirectory(dir=WORK) as tmp:
        folder = Path(tmp)
        binary = package(folder, live)
        fixture = fixture_app(folder)
        if sp.run(["pgrep", "-x", "FixtureApp"]).returncode != 1:
            raise RuntimeError("expected no other FixtureApp")
        env = {"PATH": "/usr/bin:/bin", "HOME": str(folder), "TMPDIR": str(folder)}
        # Fixture-local Cocoa arguments only. A blinking caret can change an
        # otherwise identical JPEG between observation and dispatch.
        args = [fixture, "-NSTextInsertionPointBlinkPeriodOn", "60000",
                "-NSTextInsertionPointBlinkPeriodOff", "1"]
        with sp.Popen(args, stdout=sp.PIPE, env=env) as target:
            try:
                time.sleep(2)
                if target.poll() is not None:
                    raise RuntimeError("fixture launch failed")
                extra = [Path.home() / ".aiclaw/aiclaw.db", *live] if live else []
                run(binary, str(target.pid), *extra, env=env, timeout=180 if live else 45, cwd=folder)
            finally:
                target.terminate()
                output, _ = target.communicate(timeout=5)
        if output != (b"Type something first\n" if live else b"Results for AIClaw-Embedded\n"):
            raise RuntimeError(f"unexpected fixture output: {output!r}")
        print("Verified one native search:", output.decode().strip())


if __name__ == "__main__":
    main()
