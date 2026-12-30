#!/usr/bin/env python3
"""Check the signed desktop candidate used by installed and migrating clients."""

import hashlib
from contextlib import contextmanager
from pathlib import Path, PurePosixPath
import plistlib
import re
import sys
from zipfile import BadZipFile, ZipFile


SUFFIXES = {
    "tauri-mac-arm64.dmg", "tauri-mac-x64.dmg", "tauri-win-x64-setup.exe",
    "tauri-linux-x64.deb", "tauri-linux-x64.AppImage",
    "mac-arm64.zip", "mac-x64.zip", "win-x64-setup.exe", "win-x64.zip", "linux-x64.zip",
}

LEGACY_KERNEL_FILES = {"claw-agent", "claw-agent.exe", "libagent.so"}


def verify_native_payload(entries):
    for entry in entries:
        name = PurePosixPath(entry.replace("\\", "/")).name.casefold()
        if name in LEGACY_KERNEL_FILES:
            raise ValueError(f"Tauri package contains the legacy Go kernel: {entry}")


def digest(handle):
    result = hashlib.sha256()
    for block in iter(lambda: handle.read(1024 * 1024), b""):
        result.update(block)
    return result.hexdigest()


def file_digest(path):
    with path.open("rb") as handle:
        return digest(handle)


@contextmanager
def archive(directory, name):
    path = directory / name
    with ZipFile(path) as contents:
        if len(set(contents.namelist())) != len(contents.namelist()) or contents.testzip() is not None:
            raise ValueError(f"{name}: invalid ZIP contents")
        yield contents


def verify(directory, version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Expected a stable desktop version")
    prefix = f"AIClaw-v{version}-"
    expected = {prefix + suffix for suffix in SUFFIXES}
    files = {path.name for path in directory.iterdir() if path.is_file() and path.name != "SHA256SUMS.txt"}
    if files != expected:
        raise ValueError(f"Missing candidate files {sorted(expected - files)}. Unexpected files {sorted(files - expected)}.")
    if any((directory / name).stat().st_size == 0 for name in files):
        raise ValueError("Candidate includes an empty file")

    for architecture in ("arm64", "x64"):
        name = prefix + f"mac-{architecture}.zip"
        with archive(directory, name) as contents:
            verify_native_payload(contents.namelist())
            bundle = "AIClaw.app/Contents/"
            plist = plistlib.loads(contents.read(bundle + "Info.plist"))
            # Installed Electron updaters look for the name of the running app's executable.
            if (plist["CFBundleIdentifier"], plist["CFBundleExecutable"], plist["CFBundleShortVersionString"]) != (
                "com.github.chowyu12.aiclaw", "AIClaw", version
            ):
                raise ValueError(f"{name}: incompatible upgrade bundle")
            for entry in ("Resources/freefall/libAIClawFreefall.dylib", "Resources/freefall/LICENSE",
                          "Resources/freefall/brain/worker.py", "Resources/freefall/brain/python/lib/libpython3.13.dylib"):
                if not contents.getinfo(bundle + entry).file_size:
                    raise ValueError(f"{name}: missing {entry}")
            binary = contents.getinfo(bundle + "MacOS/AIClaw")
            if not binary.file_size or not (binary.external_attr >> 16) & 0o111:
                raise ValueError(f"{name}: application executable is missing or not executable")

    checksums = {name: file_digest(directory / name) for name in sorted(files)}
    if checksums[prefix + "win-x64-setup.exe"] != checksums[prefix + "tauri-win-x64-setup.exe"]:
        raise ValueError("Legacy and native Windows installers differ")
    with archive(directory, prefix + "win-x64.zip") as contents:
        verify_native_payload(contents.namelist())
        for entry in ("aiclaw-desktop.exe", "browser-extension/manifest.json", "freefall/aiclaw_freefall.dll", "freefall/LICENSE",
                      "freefall/brain/worker.py", "freefall/brain/python/python313.dll"):
            if contents.getinfo(entry).file_size == 0:
                raise ValueError(f"Windows portable ZIP lacks {entry}")
    with archive(directory, prefix + "linux-x64.zip") as contents:
        entries = contents.infolist()
        if len(entries) != 1 or not entries[0].filename.endswith(".AppImage") or not (
            entries[0].external_attr >> 16
        ) & 0o111:
            raise ValueError("Linux portable ZIP must contain one executable AppImage")
        with contents.open(entries[0]) as appimage:
            if digest(appimage) != checksums[prefix + "tauri-linux-x64.AppImage"]:
                raise ValueError("Legacy Linux ZIP and native AppImage differ")

    (directory / "SHA256SUMS.txt").write_text(
        "".join(f"{sha256}  {name}\n" for name, sha256 in checksums.items()), encoding="utf-8"
    )


if __name__ == "__main__":
    try:
        directory, version_or_path = sys.argv[1:]
        if directory == "--native-tree":
            root = Path(version_or_path)
            if not root.is_dir():
                raise ValueError(f"Missing Tauri application tree: {root}")
            verify_native_payload(path.relative_to(root).as_posix() for path in root.rglob("*"))
        else:
            verify(Path(directory), version_or_path)
    except (BadZipFile, OSError, KeyError, ValueError) as error:
        sys.exit(str(error))
