#!/usr/bin/env python3
"""Publish a verified stable AIClaw release into a static downloads directory."""
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

API = "https://api.github.com/repos/chowyu12/aiclaw/releases"
ORIGIN = "https://aiclaw.homes/downloads"

def fetch(url, target, binary=False):
    command = ["curl", "--fail", "--silent", "--show-error", "--location",
               "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "12",
               "--speed-limit", "1024", "--speed-time", "45", "--retry", "2",
               "--max-time", "3600", "--output", str(target)]
    if binary:
        command.extend(["--header", "Accept: application/octet-stream"])
    subprocess.run(command + [url], check=True)

def download(asset, stage):
    name = asset["name"]
    if not re.fullmatch(r"(?:AIClaw-[A-Za-z0-9._-]+|SHA256SUMS\.txt)", name):
        raise ValueError("Unexpected release asset: " + name)
    path = stage / name
    if not re.fullmatch("sha256:[0-9a-f]{64}", asset.get("digest") or ""):
        raise ValueError("Missing digest: " + name)
    for attempt in range(3):
        try:
            if attempt == 1:
                fetch(asset["browser_download_url"], path)
            else:
                fetch(asset["url"] + "?download=" + str(time.time_ns() if hasattr(time, "time_ns") else time.time()), path, True)
            break
        except subprocess.CalledProcessError:
            if attempt == 2:
                raise

    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    if path.stat().st_size != asset["size"] or "sha256:" + digest.hexdigest() != asset["digest"]:
        raise ValueError("Invalid package: " + name)
    return name

def atomic_write(path, content):
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=str(path.parent), delete=False) as out:
        out.write(content)
    os.chmod(out.name, 0o644)
    os.replace(out.name, str(path))


def update_index(path, manifest):
    if path is None:
        return
    html = path.read_text(encoding="utf-8")
    old = re.search(r"/releases/tag/(v[0-9]+\.[0-9]+\.[0-9]+)", html)
    if not old:
        return
    tag = manifest["tag_name"]
    updated = html.replace(old.group(1), tag)
    for asset in manifest["assets"]:
        upstream = "https://github.com/chowyu12/aiclaw/releases/download/" + tag + "/" + asset["name"]
        updated = updated.replace(upstream, asset["browser_download_url"])
    updated = updated.replace("下载来自项目的 GitHub Releases。", "安装包由本站提供，另可从 GitHub Releases 下载。")
    if updated != html:
        atomic_write(path, updated)


def sync(root, index=None):
    root.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=str(root.parent), prefix=".aiclaw-release-") as temp:
        stage = Path(temp)
        meta = stage / "github.json"
        fetch(API + "/latest", meta)
        release = json.loads(meta.read_text())
        tag = release["tag_name"]
        if release["draft"] or release["prerelease"] or not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
            raise ValueError("Expected a stable release")
        latest = root / "latest.json"
        if latest.is_file():
            current = json.loads(latest.read_text())
            if current["tag_name"] == tag:
                update_index(index, current)
                return
            if tuple(map(int, current["tag_name"][1:].split("."))) > tuple(map(int, tag[1:].split("."))):
                return
        assets = release["assets"]
        expected = {"AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa", "SHA256SUMS.txt"}
        expected.update("AIClaw-" + tag + "-" + platform + ".zip"
                        for platform in ("mac-arm64", "mac-x64", "win-x64", "linux-x64"))
        expected.add("AIClaw-" + tag + "-win-x64-setup.exe")
        if not expected.issubset({a["name"] for a in assets}):
            raise ValueError("Release upload is incomplete")
        meta.unlink()
        payload = stage / "packages"
        payload.mkdir()
        final = root / tag
        if not final.exists():
            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                list(pool.map(lambda asset: download(asset, payload), assets))
            (payload / ".aiclaw-managed").touch()
            payload.chmod(0o755)
            payload.rename(final)
        manifest = {"tag_name": tag, "assets": [
            {"name": a["name"], "size": a["size"], "digest": a["digest"],
             "browser_download_url": ORIGIN + "/" + tag + "/" + a["name"]} for a in assets]}
        atomic_write(latest, json.dumps(manifest))
        update_index(index, manifest)
        # Keep recent immutable version URLs available to clients already downloading.
        managed = [d for d in root.iterdir() if re.fullmatch(r"v\d+\.\d+\.\d+", d.name)
                   and not d.is_symlink() and (d / ".aiclaw-managed").is_file()]
        managed.sort(key=lambda d: tuple(map(int, d.name[1:].split("."))), reverse=True)
        for old in managed[3:]:
            shutil.rmtree(str(old))
        print(tag, len(assets), "verified assets", flush=True)

if __name__ == "__main__":
    sync(Path(sys.argv[1]).resolve(), Path(sys.argv[2]) if len(sys.argv) > 2 else None)
