#!/usr/bin/env python3
"""Assemble the verified desktop, CLI and mobile artifacts without publishing."""

import json
from pathlib import Path
import re
import runpy
from shutil import copyfile
import sys
from zipfile import BadZipFile


ROOT = Path(__file__).resolve().parent.parent
DESKTOP = runpy.run_path(str(ROOT / "scripts/verify-tauri-candidate.py"))


def names(version):
    return {
        "desktop": {f"AIClaw-v{version}-{suffix}" for suffix in DESKTOP["SUFFIXES"]},
        "cli": {
            f"AIClaw-CLI-v{version}-{platform}.zip"
            for platform in ("darwin-arm64", "darwin-x64", "windows-x64", "linux-x64")
        },
        "mobile": {"AIClaw-android-arm64.apk", "AIClaw-ios-arm64-unsigned.ipa"},
    }


def package_version():
    versions = [
        json.loads((ROOT / path).read_text(encoding="utf-8"))["version"]
        for path in (
            "apps/desktop/package.json",
            "apps/mobile/package.json",
            "apps/mobile/src-tauri/tauri.conf.json",
        )
    ]
    if len(set(versions)) != 1 or not re.fullmatch(r"(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}", versions[0]):
        raise ValueError("Desktop and mobile package versions must match a stable release version")
    return versions[0]


def assemble(source, output, version):
    files = {}
    for family, expected in names(version).items():
        actual = {item.name for item in (source / family).iterdir()}
        if family == "desktop":
            expected = expected | {"SHA256SUMS.txt"}
        if actual != expected:
            raise ValueError(
                f"{family}: missing {sorted(expected - actual)}, unexpected {sorted(actual - expected)}"
            )
        for name in expected:
            path = source / family / name
            if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
                raise ValueError(f"{path}: expected a non-empty file")
            if name != "SHA256SUMS.txt":
                files[name] = path

    checksums = {name: DESKTOP["file_digest"](path) for name, path in sorted(files.items())}
    desktop_checksums = "".join(
        f"{checksums[name]}  {name}\n" for name in sorted(names(version)["desktop"])
    )
    if (source / "desktop" / "SHA256SUMS.txt").read_text(encoding="utf-8") != desktop_checksums:
        raise ValueError("Desktop install packages do not match the previously verified checksums")
    output.mkdir()
    for name, path in files.items():
        copyfile(path, output / name)
        if DESKTOP["file_digest"](output / name) != checksums[name]:
            raise ValueError(f"{name}: copied artifact failed checksum verification")
    (output / "SHA256SUMS.txt").write_text(
        "".join(f"{value}  {name}\n" for name, value in checksums.items()),
        encoding="utf-8",
    )


if __name__ == "__main__":
    try:
        source, output = map(Path, sys.argv[1:])
        assemble(source, output, package_version())
    except (BadZipFile, OSError, KeyError, ValueError) as error:
        sys.exit(str(error))
