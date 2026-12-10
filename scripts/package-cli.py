"""Package and verify one native Rust CLI build."""

import argparse
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import zipfile

TARGETS = ("darwin-arm64", "darwin-x64", "windows-x64", "linux-x64")
RELEASE_TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--output", type=Path, default=Path("dist-release"))
    args = parser.parse_args()

    if not RELEASE_TAG.fullmatch(args.tag):
        parser.error("expected a version tag such as v3.15.18")
    filename = "aiclaw.exe" if args.target == "windows-x64" else "aiclaw"
    if args.executable.name != filename or not args.executable.is_file():
        parser.error(f"expected a built {filename} binary")

    args.output.mkdir(parents=True, exist_ok=True)
    output = args.output / f"AIClaw-CLI-{args.tag}-{args.target}.zip"
    with tempfile.TemporaryDirectory(dir=args.output) as folder:
        stage = Path(folder)
        archive = stage / output.name
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as package:
            package.write(args.executable, arcname=filename)

        with zipfile.ZipFile(archive) as package:
            if package.namelist() != [filename]:
                raise RuntimeError("CLI archive must contain exactly one executable")
            entry = package.getinfo(filename)
            unpacked = Path(package.extract(entry, stage))
            if os.name != "nt":
                permissions = stat.S_IMODE(entry.external_attr >> 16)
                if permissions & stat.S_IXUSR == 0:
                    raise RuntimeError("CLI archive lost its executable permission")
                unpacked.chmod(permissions)

        version = subprocess.check_output([str(unpacked.resolve()), "--version"], text=True, timeout=15).strip()
        if f"v{version}" != args.tag:
            raise RuntimeError(f"CLI version v{version} does not match {args.tag}")
        archive.replace(output)
    print(output)


if __name__ == "__main__":
    main()
