from io import BytesIO
import base64
import copy
import hashlib
import json
from pathlib import Path
import runpy
import re
import tempfile
import sys
from types import SimpleNamespace
from unittest.mock import MagicMock
import unittest
from urllib.error import HTTPError
from unittest.mock import patch

m = runpy.run_path(str(Path(__file__).with_name("sync-release-mirror.py")))


def release(tag, tauri=False):
    names = ["AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa", "SHA256SUMS.txt"]
    desktop = (
        ["tauri-mac-arm64.dmg", "tauri-mac-x64.dmg", "tauri-win-x64-setup.exe",
         "tauri-linux-x64.AppImage", "tauri-linux-x64.deb"]
        if tauri else
        ["win-x64-setup.exe", "mac-arm64.zip", "mac-x64.zip", "win-x64.zip", "linux-x64.zip"]
    )
    names.extend(f"AIClaw-{tag}-{suffix}" for suffix in desktop)
    names.extend(f"AIClaw-CLI-{tag}-{target}.zip"
                 for target in ("darwin-arm64", "darwin-x64", "windows-x64", "linux-x64"))
    return dict(tag_name=tag, draft=False, prerelease=False,
                assets=[dict(name=n, size=1, digest="sha256:" + hashlib.sha256(b"x").hexdigest()) for n in names])


class MirrorTest(unittest.TestCase):
    def test_publish_only_complete_stable_assets(self):
        raw = release("v3.15.3")
        for field, value in (("draft", True), ("prerelease", True), ("assets", raw["assets"][1:])):
            with self.assertRaises(ValueError):
                m["manifest"](dict(raw, **{field: value}))

    def test_native_release_requires_every_platform_and_keeps_upgrade_aliases(self):
        tag = "v3.16.0"
        raw = release(tag, tauri=True)
        native = [asset for asset in raw["assets"] if "-tauri-" in asset["name"]]
        self.assertEqual(len(native), 5)
        legacy = [asset for asset in release(tag)["assets"] if asset not in raw["assets"]]
        with self.assertRaisesRegex(ValueError, "mac-arm64.zip"):
            m["manifest"](raw)
        bridge = dict(raw, assets=raw["assets"] + legacy)
        self.assertEqual(len(m["manifest"](bridge)["assets"]), 17)
        for missing in native + legacy:
            with self.assertRaisesRegex(ValueError, re.escape(missing["name"])):
                m["manifest"](dict(bridge, assets=[asset for asset in bridge["assets"] if asset != missing]))
        with self.assertRaisesRegex(ValueError, "duplicated"):
            m["manifest"](dict(bridge, assets=bridge["assets"] + native[:1]))

    def test_homepage_replaces_legacy_desktop_links_and_updates_both_linux_formats(self):
        old = "v3.15.18"
        old_prefix = f'{m["ORIGIN"]}/{old}/AIClaw-{old}'
        homepage = (
            f'<a href="{old_prefix}-mac-arm64.zip">Apple 芯片 ↓</a>'
            f'<a href="{old_prefix}-mac-x64.zip">Intel 芯片 ↓</a>'
            f'<a href="{old_prefix}-win-x64-setup.exe">下载安装程序 ↓</a>'
            f'<article><h3>Linux</h3><p>x86_64 · 解压后运行</p>'
            f'<div><a href="{old_prefix}-linux-x64.zip">下载 ZIP ↓</a></div></article>'
            f'<img src="/assets/ui-{old}/logo.png">'
        )
        with tempfile.TemporaryDirectory() as tmp:
            index = Path(tmp) / "index.html"
            index.write_text(homepage, encoding="utf-8")
            for tag in ("v3.16.0", "v3.16.1"):
                raw = release(tag, tauri=True)
                raw["assets"] += [asset for asset in release(tag)["assets"] if asset not in raw["assets"]]
                ready = m["manifest"](raw)
                m["update_index"](index, ready)
                updated = index.read_text(encoding="utf-8")
                for asset in ready["assets"]:
                    if "-tauri-" in asset["name"]:
                        self.assertEqual(updated.count(asset["oss_download_url"]), 1)
                self.assertNotIn("下载 ZIP", updated)
                self.assertIn("下载 AppImage", updated)
                self.assertIn("下载 DEB", updated)
                self.assertIn(f"/assets/ui-{old}/logo.png", updated)
                m["update_index"](index, ready)
                self.assertEqual(index.read_text(encoding="utf-8"), updated)
            m["update_index"](index, m["manifest"](release("v3.16.2")))
            updated = index.read_text(encoding="utf-8")
            self.assertNotIn("-tauri-", updated)
            self.assertIn("下载 ZIP", updated)
            self.assertIn("解压后运行", updated)

    def test_receipt_is_uploaded_last_and_corrupt_input_never_publishes_it(self):
        raw = release("v3.15.3")
        payloads = {asset["name"]: b"x" * size for size, asset in enumerate(raw["assets"], 1)}
        for asset in raw["assets"]:
            data = payloads[asset["name"]]
            asset.update(size=len(data), digest="sha256:" + hashlib.sha256(data).hexdigest())
        stored = {}

        def put(key, source, headers, progress_callback):
            data = source.read() if hasattr(source, "read") else source
            self.assertEqual(headers["x-oss-forbid-overwrite"], "true")
            self.assertEqual(headers["Content-MD5"], base64.b64encode(hashlib.md5(data).digest()).decode())
            progress_callback(len(data), len(data))
            stored[key] = data

        readable = set()
        def head(req, timeout):
            if req.full_url.startswith(m["SITE"] + "/"):
                self.assertTrue(req.full_url.endswith((".apk", ".ipa")))
                key = "releases/" + req.full_url[len(m["SITE"]) + 1:]
            else:
                self.assertFalse(req.full_url.endswith((".apk", ".ipa")))
                key = req.full_url.split(".com/")[1]
            if key not in readable:
                raise HTTPError(req.full_url, 403, "private", {}, BytesIO())
            data = stored[key]
            response = MagicMock()
            response.__enter__.return_value.headers = {"ETag": hashlib.md5(data).hexdigest(), "Content-Length": str(len(data))}
            return response

        def signed_head(key):
            data = stored[key]
            return SimpleNamespace(headers={"ETag": hashlib.md5(data).hexdigest(), "Content-Length": str(len(data))})
        def publish_acl(key, acl):
            self.assertEqual(acl, "public-read")
            readable.add(key)
        bucket = SimpleNamespace(put_object=put, head_object=signed_head, put_object_acl=publish_acl)
        sdk = SimpleNamespace(AuthV4=lambda *a: None, Bucket=MagicMock(return_value=bucket), OBJECT_ACL_PUBLIC_READ="public-read")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(sys.modules, {"oss2": sdk}), \
                patch.dict("os.environ", OSS_ACCESS_KEY_ID="test", OSS_ACCESS_KEY_SECRET="test", AICLAW_OSS_TRANSFER_ACCELERATION=""), \
                patch.dict(m["upload"].__globals__, urlopen=head):
            for name, data in payloads.items():
                (Path(tmp) / name).write_bytes(data)
            executor = MagicMock()
            executor.return_value.__enter__.return_value.map.side_effect = map
            with patch.dict(m["upload"].__globals__, ThreadPoolExecutor=executor):
                m["upload"](raw, Path(tmp))
            executor.assert_called_once_with(max_workers=8)
            sdk.Bucket.assert_called_once_with(None, m["ENDPOINT"], m["BUCKET"], region=m["REGION"])
            self.assertEqual(readable, set(stored))
            self.assertEqual(list(stored), ["releases/v3.15.3/" + name for name in reversed(payloads)]
                             + ["releases/v3.15.3/manifest.json"])
            self.assertEqual(json.loads(stored["releases/v3.15.3/manifest.json"]), m["manifest"](raw))
            with patch.object(bucket, "put_object", wraps=put) as repeated, \
                    patch.dict("os.environ", AICLAW_OSS_TRANSFER_ACCELERATION="true"):
                m["upload"](raw, Path(tmp))
                repeated.assert_not_called()
                sdk.Bucket.assert_called_with(None, m["ACCELERATED_ENDPOINT"], m["BUCKET"], region=m["REGION"])

            # A readable object of the correct size with the wrong ETag
            # must neither be accepted on retry nor overwritten.
            checksum_key = "releases/v3.15.3/SHA256SUMS.txt"
            stored[checksum_key] = b"y" * len(payloads["SHA256SUMS.txt"])
            del stored["releases/v3.15.3/manifest.json"]
            readable.remove("releases/v3.15.3/manifest.json")
            with patch.object(bucket, "put_object", wraps=put) as repeated:
                with self.assertRaisesRegex(ValueError, "OSS content differs"):
                    m["upload"](raw, Path(tmp))
                repeated.assert_not_called()
                self.assertNotIn("releases/v3.15.3/manifest.json", stored)

            stored.clear()
            readable.clear()
            (Path(tmp) / "SHA256SUMS.txt").write_bytes(b"y" * len(payloads["SHA256SUMS.txt"]))
            with self.assertRaises(ValueError):
                m["upload"](raw, Path(tmp))
            self.assertNotIn("releases/v3.15.3/manifest.json", stored)

    def test_multipart_retries_only_failed_part_and_aborts_bad_checksum(self):
        class Transient(Exception):
            pass

        sdk = SimpleNamespace(
            exceptions=SimpleNamespace(RequestError=Transient, ServerError=RuntimeError),
            models=SimpleNamespace(PartInfo=lambda number, etag, **kwargs: (number, etag, kwargs)))
        bucket = MagicMock()
        bucket.init_multipart_upload.return_value.upload_id = 'job'
        received = {}
        attempts = []

        def send(key, upload_id, number, data, headers):
            attempts.append(number)
            self.assertEqual(headers["Content-MD5"], base64.b64encode(hashlib.md5(data).digest()).decode())
            if number == 2 and attempts.count(number) == 1:
                raise Transient()
            received[number] = data
            return SimpleNamespace(etag=hashlib.md5(data).hexdigest(), crc=number)

        bucket.upload_part.side_effect = send
        payload = b'0123456789'
        with tempfile.TemporaryFile() as source, patch.dict(sys.modules, oss2=sdk), \
                patch.dict(m["multipart"].__globals__, PART_SIZE=4), patch("time.sleep"):
            source.write(payload)
            source.flush()
            args = (bucket, 'key', source, len(payload), hashlib.sha256(payload).hexdigest(),
                    'application/octet-stream', MagicMock())
            m["multipart"](*args)
            self.assertEqual(sorted(attempts), [1, 2, 2, 3])
            complete = bucket.complete_multipart_upload.call_args
            self.assertEqual(complete.kwargs['headers']['x-oss-forbid-overwrite'], 'true')
            self.assertEqual(b''.join(received[n] for n, _, _ in complete.args[2]), payload)
            bucket.abort_multipart_upload.assert_not_called()
            bucket.upload_part.side_effect = None
            bucket.upload_part.return_value = SimpleNamespace(etag='wrong', crc=1)
            with self.assertRaisesRegex(ValueError, 'part checksum'):
                m["multipart"](*args)
            bucket.abort_multipart_upload.assert_called_once_with('key', 'job')
            self.assertEqual(bucket.complete_multipart_upload.call_count, 1)

    def test_multipart_requires_matching_public_version_and_verified_oss_digest(self):
        raw = release("v3.18.7")
        asset = raw["assets"][0]
        data = b"multipart"
        sha = hashlib.sha256(data).hexdigest()
        asset.update(size=len(data), digest="sha256:" + sha)
        stored = {"Content-Length": str(len(data)), "ETag": '"multipart-1"',
                  "x-oss-hash-crc64ecma": "123", "x-oss-meta-sha256": sha}
        bucket = MagicMock()
        bucket.head_object.return_value.headers = stored
        sdk = MagicMock()
        sdk.Bucket.return_value = bucket
        sdk.utils.Crc64.return_value.crc = 123
        receipt = json.dumps(m["manifest"](raw), sort_keys=True).encode()

        def head(req, timeout):
            response = MagicMock()
            response.__enter__.return_value.headers = (
                {"Content-Length": str(len(receipt)), "ETag": hashlib.md5(receipt).hexdigest()}
                if req.full_url.endswith("/manifest.json") else
                {"Content-Length": str(len(data)), "ETag": '"multipart-1"'}
                if req.full_url.endswith(asset["name"]) else
                {"Content-Length": "1", "ETag": hashlib.md5(b"x").hexdigest()})
            return response

        with tempfile.TemporaryDirectory() as tmp, patch.dict(sys.modules, oss2=sdk), \
                patch.dict("os.environ", OSS_ACCESS_KEY_ID="test", OSS_ACCESS_KEY_SECRET="test"), \
                patch.dict(m["upload"].__globals__, urlopen=head, MULTIPART_THRESHOLD=8):
            for entry in raw["assets"]:
                (Path(tmp) / entry["name"]).write_bytes(data if entry is asset else b"x")
            for key in stored:
                bucket.head_object.return_value.headers = {**stored, key: 'corrupt'}
                with self.assertRaisesRegex(ValueError, "OSS content differs"):
                    m["upload"](raw, Path(tmp))
            bucket.put_object.assert_not_called()
            bucket.init_multipart_upload.assert_not_called()
            bucket.put_object_acl.assert_not_called()

            # A completed mirror can be verified on rerun without overwriting it.
            bucket.head_object.return_value.headers = stored
            m["upload"](raw, Path(tmp))
            bucket.init_multipart_upload.assert_not_called()
            bucket.put_object.assert_not_called()

    def test_site_checks_oss_manifest_and_never_rolls_back(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "downloads"
            index = Path(tmp) / "index.html"
            index.write_text('<a href="https://github.com/chowyu12/aiclaw/releases/tag/v3.15.1">v3.15.1 发布说明</a>'
                             '<img src="/assets/ui-v3.15.1/logo.png">'
                             '<a href="https://zhouyimo.cn/downloads/v3.15.1/SHA256SUMS.txt">Checksum</a>')
            raw = release("v3.15.3")
            ready = m["manifest"](raw)
            with patch.dict(m["sync"].__globals__, read_json=lambda u: raw if u.endswith("/latest") else ready):
                m["sync"](root, index)
                self.assertEqual(json.loads((root / "latest.json").read_text()), ready)
                self.assertEqual([f.name for f in root.iterdir()], ["latest.json"])
                self.assertIn("/assets/ui-v3.15.1/logo.png", index.read_text())
                self.assertIn(m["ORIGIN"] + "/v3.15.3/SHA256SUMS.txt", index.read_text())
                ready = copy.deepcopy(ready)
                ready["assets"][0]["digest"] = "wrong"
                with self.assertRaises(ValueError):
                    m["sync"](root, index)
                raw = release("v3.15.2")
                ready = m["manifest"](raw)
                m["sync"](root, index)
                self.assertEqual(json.loads((root / "latest.json").read_text())["tag_name"], "v3.15.3")


if __name__ == "__main__":
    unittest.main()
