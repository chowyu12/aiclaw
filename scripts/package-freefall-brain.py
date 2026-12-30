"""Build-time only. Package the pinned upstream planner and an isolated interpreter."""
from pathlib import Path
import shutil
import subprocess
import sys

source, out = map(Path, sys.argv[1:])
prefix = Path(sys.base_prefix)
windows = sys.platform == "win32"
lock = "brain-lock-windows.txt" if windows else "brain-lock.txt"
pins = (source / "scripts" / lock).read_text().replace("\\\n", "")
requirements = source / "brain-requirements.txt"
requirements.write_text(next(line for line in pins.splitlines() if line.startswith("pillow==")) + "\n")
subprocess.run(["uv", "pip", "install", "--python", sys.executable, "--target", out,
                "--only-binary", ":all:", "--require-hashes", "-r", requirements], check=True)
shutil.copytree(source / "src/freefall", out / "freefall")
shutil.copy2(Path(__file__).resolve().parents[1] / "tools/freefall/worker.py", out)
runtime = out / "python"
lib = "Lib" if windows else "lib/python3.13"
shutil.copytree(prefix / lib, runtime / lib, ignore=shutil.ignore_patterns(
    "__pycache__", "site-packages", "test", "tests", "idlelib", "tkinter", "_tkinter*", "ensurepip"))
if windows:
    shutil.copytree(prefix / "DLLs", runtime / "DLLs")
    for dll in prefix.glob("*.dll"):
        shutil.copy2(dll, runtime)
    shutil.copy2(prefix / "LICENSE.txt", runtime)
else:
    name = "libpython3.13.dylib" if sys.platform == "darwin" else "libpython3.13.so.1.0"
    shutil.copy2(prefix / "lib" / name, runtime / "lib")
    (runtime / "bin").mkdir()
