from io import BytesIO
import copy
import hashlib
import json
from pathlib import Path
import runpy
import tempfile
import sys
from types import SimpleNamespace
from unittest.mock import MagicMock
import unittest
from urllib.error import HTTPError
from unittest.mock import patch

m = runpy.run_path(str(Path(__file__).with_name("sync-release-mirror.py")))


def release(tag):
    names = ["AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa", "SHA256SUMS.txt", "AIClaw-" + tag + "-win-x64-setup.exe"]
    for prefix, targets in (("", ["mac-arm64", "mac-x64", "win-x64", "linux-x64"]),
                            ("CLI-", ["darwin-arm64", "darwin-x64", "windows-x64", "linux-x64"])):
        names.extend("AIClaw-" + prefix + tag + "-" + target + ".zip" for target in targets)
    return dict(tag_name=tag, draft=False, prerelease=False,
                assets=[dict(name=n, size=1, digest="sha256:" + hashlib.sha256(b"x").hexdigest()) for n in names])


class MirrorTest(unittest.TestCase):
    def test_publish_only_complete_stable_assets(self):
        raw = release("v3.15.3")
        for field, value in (("draft", True), ("prerelease", True), ("assets", raw["assets"][1:])):
            with self.assertRaises(ValueError):
                m["manifest"](dict(raw, **{field: value}))

    def test_receipt_is_uploaded_last_and_corrupt_input_never_publishes_it(self):
        raw = release("v3.15.3")
        stored = {}

        def put(key, source, headers):
            stored[key] = source.read() if hasattr(source, "read") else source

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
        sdk = SimpleNamespace(AuthV4=lambda *a: None, Bucket=lambda *a, **kw: bucket, OBJECT_ACL_PUBLIC_READ="public-read")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(sys.modules, {"oss2": sdk}), \
                patch.dict("os.environ", OSS_ACCESS_KEY_ID="test", OSS_ACCESS_KEY_SECRET="test"), \
                patch.dict(m["upload"].__globals__, urlopen=head):
            for a in raw["assets"]:
                (Path(tmp) / a["name"]).write_bytes(b"x")
            m["upload"](raw, Path(tmp))
            self.assertEqual(readable, set(stored))
            self.assertEqual(list(stored)[-1], "releases/v3.15.3/manifest.json")
            with patch.object(bucket, "put_object", wraps=put) as repeated:
                m["upload"](raw, Path(tmp))
                self.assertEqual({c[0][0].split("/")[-1] for c in repeated.call_args_list},
                                 {"AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa"})
            stored.clear()
            readable.clear()
            (Path(tmp) / "SHA256SUMS.txt").write_bytes(b"y")
            with self.assertRaises(ValueError):
                m["upload"](raw, Path(tmp))
            self.assertNotIn("releases/v3.15.3/manifest.json", stored)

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
