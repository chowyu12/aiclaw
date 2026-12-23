#!/usr/bin/env python3
"""Upload immutable release packages to OSS, or refresh the website's small manifest."""
import base64
from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
from threading import Lock
from urllib.error import HTTPError
from urllib.request import Request, urlopen

API = "https://api.github.com/repos/chowyu12/aiclaw/releases"
SITE = "https://zhouyimo.cn/downloads"
BUCKET = "goaiclaw"
REGION = "cn-shanghai"
ENDPOINT = "https://oss-cn-shanghai.aliyuncs.com"
ACCELERATED_ENDPOINT = "https://oss-accelerate.aliyuncs.com"
ORIGIN = "https://goaiclaw.oss-cn-shanghai.aliyuncs.com/releases"
UPLOAD_WORKERS = 8
# Bound both memory and concurrency: at most 8 files x 4 in-flight parts.
PART_WORKERS = 4
PART_SIZE = 2 * 1024 * 1024
MULTIPART_THRESHOLD = 12 * 1024 * 1024

# macOS and Windows have one download per architecture. Linux offers both
# formats, with AppImage occupying the old portable-download slot.
NATIVE_DESKTOP = {
    "mac-arm64.zip": "tauri-mac-arm64.dmg",
    "mac-x64.zip": "tauri-mac-x64.dmg",
    "win-x64-setup.exe": "tauri-win-x64-setup.exe",
    "linux-x64.zip": "tauri-linux-x64.AppImage",
}
NATIVE_LINUX_DEB = "tauri-linux-x64.deb"
LEGACY_DESKTOP = {*NATIVE_DESKTOP, "win-x64.zip"}


def version(tag):
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        raise ValueError("Invalid stable release tag")
    return tuple(map(int, tag[1:].split(".")))


def desktop_names(tag, suffixes):
    return {f"AIClaw-{tag}-{suffix}" for suffix in suffixes}


def release_requirements(tag, names):
    common = {"AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa", "SHA256SUMS.txt"}
    common.update(f"AIClaw-CLI-{tag}-{platform}.zip"
                  for platform in ("darwin-arm64", "darwin-x64", "windows-x64", "linux-x64"))
    native = desktop_names(tag, {*NATIVE_DESKTOP.values(), NATIVE_LINUX_DEB})
    # Installed Electron versions download the legacy names even after we switch
    # the website and Tauri updater to the native installers.
    legacy = desktop_names(tag, LEGACY_DESKTOP)
    return common | legacy | (native if names & native else set())


def manifest(release):
    tag = release["tag_name"]
    version(tag)
    if release["draft"] or release["prerelease"]:
        raise ValueError("Expected a published stable release")
    assets = []
    for asset in sorted(release["assets"], key=lambda item: item["name"]):
        name = asset["name"]
        if (not re.fullmatch(r"(?:AIClaw-[A-Za-z0-9._-]+|SHA256SUMS\.txt)", name)
                or not re.fullmatch(r"sha256:[0-9a-f]{64}", asset.get("digest") or "")
                or not isinstance(asset["size"], int) or asset["size"] <= 0):
            raise ValueError("Invalid release asset: " + name)
        path = "/" + tag + "/" + name
        entry = dict(name=name, size=asset["size"], digest=asset["digest"], browser_download_url=SITE + path)
        if not name.endswith((".apk", ".ipa")):
            entry["oss_download_url"] = ORIGIN + path
        assets.append(entry)
    names = {a["name"] for a in assets}
    missing = release_requirements(tag, names) - names
    if missing:
        raise ValueError("Release files missing: " + ", ".join(sorted(missing)))
    if len(names) != len(assets):
        raise ValueError("Release files duplicated")
    return {"tag_name": tag, "assets": assets}


def atomic_write(path, content):
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=str(path.parent), delete=False) as out:
        out.write(content)
    os.chmod(out.name, 0o644)
    os.replace(out.name, str(path))


def update_index(path, manifest):
    if path is None:
        return
    html = path.read_text(encoding="utf-8")
    tag = manifest["tag_name"]
    release_tag = r"v[0-9]+\.[0-9]+\.[0-9]+"
    notes = "https://github.com/chowyu12/aiclaw/releases/tag/"
    updated = re.sub(re.escape(notes) + release_tag + r'(?=")', notes + tag, html)
    updated = re.sub(r">" + release_tag + r"(?= 发布说明</a>)", ">" + tag, updated)
    origins = (SITE, ORIGIN, "https://github.com/chowyu12/aiclaw/releases/download")
    base = "(?:" + "|".join(map(re.escape, origins)) + ")"
    targets = {asset["name"]: asset.get("oss_download_url", asset["browser_download_url"])
               for asset in manifest["assets"]}
    for asset in manifest["assets"]:
        name = re.escape(asset["name"]).replace(re.escape(tag), release_tag)
        href = r'href="' + base + "/" + release_tag + "/" + name + '"'
        updated = re.sub(href, 'href="' + targets[asset["name"]] + '"', updated)
    updated = update_desktop_links(updated, tag, targets, base, release_tag)
    if updated != html:
        atomic_write(path, updated)


def update_desktop_links(html, tag, targets, base, release_tag):
    desktop_prefix = "AIClaw-" + release_tag + "-"
    href_prefix = r'href="' + base + "/" + release_tag + "/" + desktop_prefix
    prefix = f"AIClaw-{tag}-"
    for legacy, native in NATIVE_DESKTOP.items():
        target = targets.get(prefix + native)
        if target:
            html = re.sub(href_prefix + re.escape(legacy) + '"', 'href="' + target + '"', html)
        elif legacy_target := targets.get(prefix + legacy):
            html = re.sub(href_prefix + re.escape(native) + '"', 'href="' + legacy_target + '"', html)

    appimage = targets.get(prefix + NATIVE_DESKTOP["linux-x64.zip"])
    deb = targets.get(prefix + NATIVE_LINUX_DEB)
    if appimage and deb:
        appimage_link = f'href="{appimage}"'
        html = re.sub(
            r"(<h3>Linux</h3><p>)x86_64 · 解压后运行",
            r"\g<1>x86_64 · AppImage / Debian",
            html,
        )
        html = re.sub(re.escape(appimage_link) + r">下载 ZIP(?=\s*↓</a>)",
                      appimage_link + ">下载 AppImage", html)
        if f'href="{deb}"' not in html:
            html = re.sub(
                r"(<a\b[^>]*" + re.escape(appimage_link) + r"[^>]*>[^<]*</a>)",
                lambda match: match[0] + f'<a href="{deb}">下载 DEB ↓</a>',
                html,
                count=1,
            )
    elif linux_zip := targets.get(prefix + "linux-x64.zip"):
        html = re.sub(
            r"(<h3>Linux</h3><p>)x86_64 · AppImage / Debian",
            r"\g<1>x86_64 · 解压后运行",
            html,
        )
        zip_link = f'href="{linux_zip}"'
        html = re.sub(re.escape(zip_link) + r">下载 AppImage(?=\s*↓</a>)",
                      zip_link + ">下载 ZIP", html)
        html = re.sub(r"<a " + href_prefix + re.escape(NATIVE_LINUX_DEB) + r'">下载 DEB ↓</a>',
                      "", html)
    return html


def read_json(url):
    return json.loads(subprocess.check_output(["curl", "-fsSL", "--proto", "=https", "--proto-redir",
                                               "=https", "--retry", "2", "--max-time", "25", url]))


def sync(root, index=None, requested_tag=None):
    if requested_tag:
        version(requested_tag)
    release = manifest(read_json(API + ("/tags/" + requested_tag if requested_tag else "/latest")))
    if requested_tag and release["tag_name"] != requested_tag:
        raise ValueError("GitHub returned a different release")
    tag = release["tag_name"]
    # This file is published only after every OSS object passes its public check.
    if read_json(ORIGIN + "/" + tag + "/manifest.json") != release:
        raise ValueError("OSS publication differs from GitHub Release")
    root.mkdir(parents=True, exist_ok=True)
    lock = os.open(str(root), os.O_RDONLY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        latest = root / "latest.json"
        current = json.loads(latest.read_text()) if latest.exists() else None
        if current and version(current["tag_name"]) > version(tag):
            return
        if current != release:
            atomic_write(latest, json.dumps(release))
        update_index(index, release)
    finally:
        os.close(lock)
    print(tag, len(release["assets"]), "OSS assets published", flush=True)


def multipart(bucket, key, source, size, digest, content_type, progress):
    import oss2

    upload_id = bucket.init_multipart_upload(key, headers={
        "Content-Type": content_type, "x-oss-meta-sha256": digest,
    }).upload_id
    lock = Lock()
    sent = 0

    def send(offset):
        nonlocal sent
        length = min(PART_SIZE, size - offset)
        data = os.pread(source.fileno(), length, offset)
        if len(data) != length:
            raise ValueError("Short read while uploading " + key)
        number = offset // PART_SIZE + 1
        md5 = hashlib.md5(data)
        for attempt in range(3):
            try:
                part = bucket.upload_part(key, upload_id, number, data, headers={
                    "Content-MD5": base64.b64encode(md5.digest()).decode(),
                })
                break
            except (oss2.exceptions.RequestError, oss2.exceptions.ServerError) as err:
                if attempt == 2 or (isinstance(err, oss2.exceptions.ServerError)
                                    and err.status < 500 and err.status not in (408, 429)):
                    raise
                print(f"Retrying {key} part {number} after {type(err).__name__}", flush=True)
                time.sleep(2 ** attempt)
        if part.etag.strip('"').lower() != md5.hexdigest() or part.crc is None:
            raise ValueError(f"OSS part checksum mismatch: {key} part {number}")
        with lock:
            sent += length
            progress(sent, size)
        return oss2.models.PartInfo(number, part.etag, size=length, part_crc=part.crc)

    try:
        with ThreadPoolExecutor(max_workers=PART_WORKERS) as pool:
            parts = list(pool.map(send, range(0, size, PART_SIZE)))
        # The SDK also compares the combined part CRC64 to the completion response.
        bucket.complete_multipart_upload(key, upload_id, parts,
                                         headers={"x-oss-forbid-overwrite": "true"})
    except BaseException:
        try:
            bucket.abort_multipart_upload(key, upload_id)
        except oss2.exceptions.OssError as err:
            print(f"Could not abort {key}: {type(err).__name__}", flush=True)
        raise


def upload(release, directory):
    import oss2  # Only the GitHub runner needs the SDK.
    result = manifest(release)
    tag = result["tag_name"]
    auth = oss2.AuthV4(os.environ["OSS_ACCESS_KEY_ID"], os.environ["OSS_ACCESS_KEY_SECRET"])
    endpoint = ACCELERATED_ENDPOINT if os.environ.get("AICLAW_OSS_TRANSFER_ACCELERATION") == "true" else ENDPOINT
    bucket = oss2.Bucket(auth, endpoint, BUCKET, region=REGION)

    def put(name, source, md5, size, content_type, download_url, digest=None, crc=None):
        started = time.monotonic()
        key = "releases/" + tag + "/" + name
        headers = {"Content-MD5": base64.b64encode(md5.digest()).decode(),
                   "Content-Type": content_type, "x-oss-forbid-overwrite": "true"}

        def check(headers):
            etag = headers.get("ETag", "").strip('"').lower()
            if headers.get("Content-Length") == str(size) and etag:
                if etag == md5.hexdigest():
                    return  # Original single-PUT packages remain reusable.
                if crc is not None:
                    # A multipart ETag is opaque. Match the public version to the
                    # authenticated object and verify its full content checksum.
                    stored = bucket.head_object(key).headers
                    if (stored.get("ETag", "").strip('"').lower() == etag
                            and stored.get("Content-Length") == str(size)
                            and stored.get("x-oss-hash-crc64ecma") == str(crc)
                            and stored.get("x-oss-meta-sha256") == digest):
                        return
            raise ValueError("OSS content differs from release: " + name)

        request = Request(download_url, method="HEAD")

        def check_public():
            with urlopen(request, timeout=30) as response:
                check(response.headers)

        try:
            check_public()
        except HTTPError as err:
            if err.code not in (403, 404):
                raise
            err.close()
        else:
            print(f"Verified {name} (already published, {time.monotonic() - started:.1f}s)", flush=True)
            return

        print(f"Uploading {name} ({size / 2**20:.1f} MiB)", flush=True)
        upload_started = time.monotonic()
        next_progress = upload_started + 60

        def progress(sent, _total):
            nonlocal next_progress
            now = time.monotonic()
            if now >= next_progress:
                print(f"Sending {name}: {sent / 2**20:.1f}/{size / 2**20:.1f} MiB "
                      f"in {now - upload_started:.0f}s", flush=True)
                next_progress = now + 60

        try:
            if crc is not None:
                multipart(bucket, key, source, size, digest, content_type, progress)
            else:
                bucket.put_object(key, source, headers=headers, progress_callback=progress)
        except oss2.exceptions.ServerError as err:
            if err.status != 409 or err.code != "FileAlreadyExists":
                raise
        uploaded = time.monotonic()
        try:
            check_public()
        except HTTPError as err:
            if err.code != 403:
                raise
            err.close()
            # Only expose this verified object, including on an idempotent retry.
            check(bucket.head_object(key).headers)
            bucket.put_object_acl(key, oss2.OBJECT_ACL_PUBLIC_READ)
            check_public()
        print(f"Verified {name} (upload {uploaded - upload_started:.1f}s, "
              f"public check {time.monotonic() - uploaded:.1f}s)", flush=True)

    def upload_asset(asset):
        name = asset["name"]
        path = directory / name
        md5, sha = hashlib.md5(), hashlib.sha256()
        crc = oss2.utils.Crc64() if asset["size"] >= MULTIPART_THRESHOLD else None
        with path.open("rb") as inp:
            for chunk in iter(lambda: inp.read(1024 * 1024), b""):
                md5.update(chunk)
                sha.update(chunk)
                if crc is not None:
                    crc.update(chunk)
            if path.stat().st_size != asset["size"] or "sha256:" + sha.hexdigest() != asset["digest"]:
                raise ValueError("Local package differs from GitHub Release: " + name)
            inp.seek(0)
            put(name, inp, md5, asset["size"], "application/octet-stream",
                asset.get("oss_download_url", asset["browser_download_url"]),
                sha.hexdigest(), crc.crc if crc is not None else None)

    # Schedule large uploads first without changing the published manifest order.
    assets = sorted(result["assets"], key=lambda asset: asset["size"], reverse=True)
    print(f"Mirroring {len(assets)} files with {UPLOAD_WORKERS} workers via {endpoint}", flush=True)
    with ThreadPoolExecutor(max_workers=UPLOAD_WORKERS) as pool:
        list(pool.map(upload_asset, assets))
    data = json.dumps(result, sort_keys=True).encode()
    put("manifest.json", data, hashlib.md5(data), len(data), "application/json",
        ORIGIN + "/" + tag + "/manifest.json")


if __name__ == "__main__":
    if sys.argv[1] == "--upload":
        upload(json.loads(Path(sys.argv[2]).read_text()), Path(sys.argv[3]))
    else:
        sync(Path(sys.argv[1]).resolve(), Path(sys.argv[2]) if len(sys.argv) > 2 else None)
