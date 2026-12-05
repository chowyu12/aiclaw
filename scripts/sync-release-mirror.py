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
from urllib.error import HTTPError
from urllib.request import Request, urlopen

API = "https://api.github.com/repos/chowyu12/aiclaw/releases"
SITE = "https://zhouyimo.cn/downloads"
BUCKET = "goaiclaw"
REGION = "cn-shanghai"
ENDPOINT = "https://oss-cn-shanghai.aliyuncs.com"
ORIGIN = "https://goaiclaw.oss-cn-shanghai.aliyuncs.com/releases"


def version(tag):
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        raise ValueError("Invalid stable release tag")
    return tuple(map(int, tag[1:].split(".")))


def manifest(release):
    tag = release["tag_name"]
    version(tag)
    if release["draft"] or release["prerelease"]:
        raise ValueError("Expected a published stable release")
    expected = {"AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa", "SHA256SUMS.txt",
                "AIClaw-" + tag + "-win-x64-setup.exe"}
    for prefix, platforms in (("AIClaw-", ("mac-arm64", "mac-x64", "win-x64", "linux-x64")),
                              ("AIClaw-CLI-", ("darwin-arm64", "darwin-x64", "windows-x64", "linux-x64"))):
        expected.update(prefix + tag + "-" + platform + ".zip" for platform in platforms)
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
    if not expected.issubset(names) or len(names) != len(assets):
        raise ValueError("Release files missing or duplicated")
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
    for asset in manifest["assets"]:
        name = re.escape(asset["name"]).replace(re.escape(tag), release_tag)
        href = r'href="' + base + "/" + release_tag + "/" + name + '"'
        target = asset.get("oss_download_url", asset["browser_download_url"])
        updated = re.sub(href, 'href="' + target + '"', updated)
    if updated != html:
        atomic_write(path, updated)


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


def upload(release, directory):
    import oss2  # Only the GitHub runner needs the SDK.
    result = manifest(release)
    tag = result["tag_name"]
    auth = oss2.AuthV4(os.environ["OSS_ACCESS_KEY_ID"], os.environ["OSS_ACCESS_KEY_SECRET"])
    bucket = oss2.Bucket(auth, ENDPOINT, BUCKET, region=REGION)

    def put(name, source, md5, size, content_type, download_url):
        key = "releases/" + tag + "/" + name
        headers = {"Content-MD5": base64.b64encode(md5.digest()).decode(),
                   "Content-Type": content_type, "x-oss-forbid-overwrite": "true"}
        def check(headers):
            if (headers.get("ETag", "").strip('"').lower() != md5.hexdigest()
                    or headers.get("Content-Length") != str(size)):
                raise ValueError("OSS content differs from release: " + name)

        request = Request(download_url, method="HEAD")
        if download_url.startswith(ORIGIN + "/"):
            try:
                with urlopen(request, timeout=30) as response:
                    check(response.headers)
                    return
            except HTTPError as err:
                if err.code not in (403, 404):
                    raise
                err.close()
        try:
            bucket.put_object(key, source, headers=headers)
        except oss2.exceptions.ServerError as err:
            if err.status != 409 or err.code != "FileAlreadyExists":
                raise
        try:
            with urlopen(request, timeout=30) as response:
                check(response.headers)
                return
        except HTTPError as err:
            if err.code != 403:
                raise
            err.close()
        # Only expose this verified release object, including on an idempotent retry.
        check(bucket.head_object(key).headers)
        bucket.put_object_acl(key, oss2.OBJECT_ACL_PUBLIC_READ)
        with urlopen(request, timeout=30) as response:
            check(response.headers)

    def upload_asset(asset):
        name = asset["name"]
        path = directory / name
        md5, sha = hashlib.md5(), hashlib.sha256()
        with path.open("rb") as inp:
            for chunk in iter(lambda: inp.read(1024 * 1024), b""):
                md5.update(chunk)
                sha.update(chunk)
            if path.stat().st_size != asset["size"] or "sha256:" + sha.hexdigest() != asset["digest"]:
                raise ValueError("Local package differs from GitHub Release: " + name)
            inp.seek(0)
            put(name, inp, md5, asset["size"], "application/octet-stream",
                asset.get("oss_download_url", asset["browser_download_url"]))
        print("Verified", name, flush=True)
    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(upload_asset, result["assets"]))
    data = json.dumps(result, sort_keys=True).encode()
    put("manifest.json", data, hashlib.md5(data), len(data), "application/json",
        ORIGIN + "/" + tag + "/manifest.json")


if __name__ == "__main__":
    if sys.argv[1] == "--upload":
        upload(json.loads(Path(sys.argv[2]).read_text()), Path(sys.argv[3]))
    else:
        sync(Path(sys.argv[1]).resolve(), Path(sys.argv[2]) if len(sys.argv) > 2 else None)
