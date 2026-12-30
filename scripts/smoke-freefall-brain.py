"""macOS Freefall probe. Live trials use the selected model only with --live."""
import argparse
import json
from pathlib import Path
import plistlib
from statistics import mean, median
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
    # Collect the real handlers independently of planner and model claims.
    needle = "        results = query.isEmpty"
    code = source.read_text()
    if code.count(needle) != 1:
        raise RuntimeError("fixture search handler changed")
    code = code.replace(needle, '        FileHandle.standardOutput.write(Data((result + "\\n").utf8))\n' + needle)
    archive = 'model.opened = "Archived from the window"'
    if code.count(archive) != 1:
        raise RuntimeError("fixture archive handler changed")
    source.write_text(code.replace(archive, archive + '; FileHandle.standardOutput.write(Data("Archived\\n".utf8))'))
    run("swiftc", source, "-o", binary)
    run("codesign", "-s", "-", "--force", contents.parent)
    return binary


EXPECTED = {"empty": b"Type something first\n", "archive": b"Archived\n", "type": b"Results for Maple\n"}


def benchmark(args, binary, folder, env, live, results, auto):
    # Swap order on the second pass to reduce warm-cache and network timing bias.
    for iteration in range(2):
        for index, task in enumerate(EXPECTED):
            order = ["direct", "auto" if auto else "brain"]
            if (iteration + index) % 2:
                order.reverse()
            for variant in order:
                print("Trial", iteration + 1, task, variant, flush=True)
                with sp.Popen(args, stdout=sp.PIPE, env=env) as target:
                    try:
                        time.sleep(2)
                        if target.poll() is not None:
                            raise RuntimeError("fixture launch failed")
                        cmd = [binary, str(target.pid), Path.home() / ".aiclaw/aiclaw.db", *live, variant, task]
                        proc = sp.run(cmd, cwd=folder, env=env, timeout=180, stdout=sp.PIPE, text=True)
                    finally:
                        target.terminate()
                        output, _ = target.communicate(timeout=5)
                print(proc.stdout[-1300:], flush=True)
                raw = next((s[6:] for s in proc.stdout.splitlines() if s.startswith("BENCH ")), None)
                if not raw or proc.returncode:
                    raise RuntimeError("missing measurement")
                data = json.loads(raw)
                data.update(task=task, variant=variant, round=iteration + 1, model=live[1],
                            callback=output == EXPECTED[task])
                data["success"] = data["callback"] and data["verified"] and not data["failed"]
                print(json.dumps(data), file=results, flush=True)


def summarize(rows):
    """Compare matched trials, including failed attempts in time and token totals."""
    variants = ("direct", "auto" if any(r["variant"] == "auto" for r in rows) else "brain")
    keys = {(r["task"], r["round"], r["variant"]) for r in rows}
    expected = {(task, i, variant) for task in EXPECTED for i in (1, 2)
                for variant in variants}
    if keys != expected or len(rows) != len(keys) or len({r["model"] for r in rows}) != 1:
        raise ValueError("Incomplete, duplicate or mismatched trials")
    print("task route completed input output total mean_tokens mean_s median_s")
    for task in [*EXPECTED, "all"]:
        for variant in variants:
            group = [r for r in rows if (task == "all" or r["task"] == task)
                     and r["variant"] == variant]
            times = [r["ms"] / 1000 for r in group]
            usage = [r["usage"] for r in group]
            if any(not u or not u.get("totalTokens") for u in usage):
                raise ValueError("Missing token counts; do not treat as zero")
            total = sum(u["totalTokens"] for u in usage)
            print(task, variant, f"{sum(r['success'] for r in group)}/{len(group)}",
                  sum(u["inputTokens"] for u in usage), sum(u["outputTokens"] for u in usage),
                  total, f"{total / len(group):.1f}", f"{mean(times):.2f}", f"{median(times):.2f}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--live", nargs=2, metavar=("PROVIDER_ID", "MODEL"))
    parser.add_argument("--benchmark", type=Path, help="write paired live trials as JSONL; requires --live")
    parser.add_argument("--summary", type=Path, help="summarize a completed JSONL file without model calls")
    parser.add_argument("--auto", action="store_true", help="compare direct tools with automatic routing")
    options = parser.parse_args()
    if options.auto and not options.benchmark:
        parser.error("--auto requires --benchmark")
    if options.summary:
        summarize([json.loads(line) for line in options.summary.read_text().splitlines()])
        return
    if sys.platform != "darwin":
        raise SystemExit("macOS only")
    live = options.live
    if options.benchmark and not live:
        parser.error("--benchmark requires --live")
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
        if options.benchmark:
            with options.benchmark.open("x") as results:
                benchmark(args, binary, folder, env, live, results, options.auto)
            summarize([json.loads(line) for line in options.benchmark.read_text().splitlines()])
            return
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
