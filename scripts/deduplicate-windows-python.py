"""Deduplicate identical Python runtime DLLs after Windows package staging."""

import argparse
import json
import os
import subprocess
import tempfile
import zipfile
from pathlib import Path


RUNTIME_DLLS = ("python3.dll", "python313.dll", "vcruntime140.dll", "vcruntime140_1.dll")
RUNTIME_PROBE = """
import asyncio, bz2, ctypes, lzma, multiprocessing, os, pathlib, sqlite3, ssl, subprocess, sys, zlib
assert pathlib.Path(sys.prefix).resolve() == pathlib.Path(os.environ['MERCURY_PACKAGE_PYTHON']).resolve()
assert ssl.OPENSSL_VERSION
assert sqlite3.connect(':memory:').execute('SELECT 1').fetchone() == (1,)
assert ctypes.sizeof(ctypes.c_void_p) == 8
for codec in (bz2, lzma, zlib):
    assert codec.decompress(codec.compress(b'Mercury runtime probe')) == b'Mercury runtime probe'
asyncio.run(asyncio.sleep(0))
subprocess.run([sys.executable, '-c', 'import ssl, sqlite3, ctypes, bz2, lzma, zlib'], check=True, timeout=30)
context = multiprocessing.get_context('spawn')
# The embedded host exits after running the child command. Check a distinct
# process exit code directly, without depending on a queue feeder at shutdown.
worker = context.Process(target=sys.exit, args=(3,))
worker.start()
try:
    worker.join(30)
    if worker.exitcode != 3:
        raise RuntimeError(f"Unexpected worker exit code: {worker.exitcode}")
finally:
    if worker.is_alive():
        worker.terminate()
        worker.join(10)
"""


def deduplicate(root: Path) -> dict:
    nested = root / "python"
    if not root.is_dir() or not nested.is_dir() or any(
        p.is_symlink() or (os.name == "nt" and p.is_junction()) for p in (root, nested)
    ):
        raise RuntimeError("Expected a staged Windows package with a real python directory")
    if not (root / "mercury-python-host.exe").is_file():
        raise RuntimeError("Expected mercury-python-host.exe beside the bundled runtime")
    duplicates = []
    # Validate the whole set first. A mismatched runtime is a packaging error, not
    # a reason to silently choose one copy and risk a different loader result.
    for name in RUNTIME_DLLS:
        candidate, retained = nested / name, root / name
        if candidate.is_symlink() or retained.is_symlink():
            raise RuntimeError(f"Runtime DLL must not be a symlink: {name}")
        if candidate.exists():
            if not candidate.is_file() or not retained.is_file():
                raise RuntimeError(f"Missing root runtime DLL for nested copy: {name}")
            if candidate.read_bytes() != retained.read_bytes():
                raise RuntimeError(f"Runtime DLL copies differ: {name}")
            duplicates.append(candidate)
    removed_bytes = sum(path.stat().st_size for path in duplicates)
    for path in duplicates:
        path.unlink()
    return {"removed_files": [path.name for path in duplicates], "removed_bytes": removed_bytes}


def probe_wheel(directory: Path) -> Path:
    wheel = directory / "mercury_package_probe-1.0-py3-none-any.whl"
    metadata = "mercury_package_probe-1.0.dist-info"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("mercury_package_probe.py", "VALUE = 'installed from local wheel'\n")
        archive.writestr(f"{metadata}/METADATA", "Metadata-Version: 2.1\nName: mercury-package-probe\nVersion: 1.0\n")
        archive.writestr(f"{metadata}/WHEEL", "Wheel-Version: 1.0\nGenerator: Mercury packaging check\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
        archive.writestr(f"{metadata}/RECORD", "")
    return wheel


def verify_runtime(root: Path) -> None:
    if os.name != "nt":
        raise RuntimeError("The packaged runtime probe requires Windows")
    host = root / "mercury-python-host.exe"
    environment = os.environ.copy()
    # Do not resolve DLLs or a child interpreter through a developer's Python.
    environment["PATH"] = str(Path(environment["SystemRoot"]) / "System32")
    environment["MERCURY_PACKAGE_PYTHON"] = str(root / "python")
    for name in ("PYTHONHOME", "PYTHONPATH", "PYTHONSTARTUP", "PYTHONUSERBASE"):
        environment.pop(name, None)
    with tempfile.TemporaryDirectory(prefix="mercury-python-probe-") as temporary:
        work = Path(temporary)
        subprocess.run([str(host), "-c", RUNTIME_PROBE], cwd=work, env=environment, check=True, timeout=90)
        wheel = probe_wheel(work)
        packages = work / "packages"
        subprocess.run([str(host), "install", str(packages), "--no-index", "--no-deps", str(wheel)],
                       cwd=work, env=environment, check=True, timeout=60)
        source = (f"import sys; sys.path.insert(0, {str(packages)!r}); "
                  "import mercury_package_probe; assert mercury_package_probe.VALUE == 'installed from local wheel'")
        subprocess.run([str(host), "-c", source], cwd=work, env=environment, check=True, timeout=30)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--verify-runtime", action="store_true")
    args = parser.parse_args()
    root = args.root.absolute()
    report = deduplicate(root)
    if args.verify_runtime:
        verify_runtime(root)
    print(json.dumps({"windows_python_dlls": report}, sort_keys=True))


if __name__ == "__main__":
    main()
