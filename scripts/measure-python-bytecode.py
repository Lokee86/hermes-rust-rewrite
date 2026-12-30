"""Compare a packaged Python host with and without source-backed bytecode.

Pass the path of the installed mercury-python-host. Only temporary copies change.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import tempfile
import time


IMPORTS = """import asyncio, bz2, ctypes, lzma, sqlite3, ssl, sys, zlib
from pathlib import Path
if not Path(sys.prefix).samefile(sys.argv[1]):
    raise RuntimeError('host is using another Python installation')
"""
CHILD = """import subprocess, sys
subprocess.run([sys.executable, '-c', sys.argv[1], sys.argv[2]], check=True, timeout=30)
"""
PLUGIN = """def register(ctx):
    schema = {"name": "probe", "description": "Packaging probe",
              "parameters": {"type": "object", "properties": {}}}
    ctx.register_tool("probe", "probe", schema, lambda args: "ok")
"""
REQUESTS = "".join(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n"
                   for i, (method, params) in enumerate([
                       ("initialize", {"protocolVersion": "2025-06-18"}), ("tools/list", {})]))


def cache_files(runtime):
    return {p.relative_to(runtime): p.stat().st_size for p in runtime.rglob("*.pyc")
            if p.is_file() and not p.is_symlink()}


def source_backed(runtime, path):
    match = re.fullmatch(r"(.+)\.cpython-\d+(?:\.opt-\d+)?\.pyc", path.name)
    if path.parent.name != "__pycache__" or not match:
        return False
    source = runtime / path.parent.parent / (match[1] + ".py")
    return source.is_file() and not source.is_symlink()


def stage(host, root):
    if os.name == "nt":
        relative = Path("python")
        app = host.parent
        for dll in app.glob("*.dll"):
            shutil.copy2(dll, root)
    else:
        relative = Path("Resources/python" if host.parent.name == "MacOS" else "lib/mercury/python")
        app = host.parent.parent
    exe = root / host.relative_to(app)
    exe.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(host, exe)
    runtime = root / relative
    shutil.copytree(app / relative, runtime, symlinks=True)
    return exe, runtime


def run(exe, runtime, plugin, rounds):
    probes = {"imports": ["-c", IMPORTS, runtime], "plugin": ["serve", plugin],
              "child": ["-c", CHILD, IMPORTS, runtime]}
    timings = {name: [] for name in probes}
    initial = cache_files(runtime)
    environment = os.environ.copy()
    # An inherited cache prefix would move bytecode outside the measured tree.
    environment.pop("PYTHONPYCACHEPREFIX", None)
    for index in range(rounds):
        for name, args in probes.items():
            start = time.perf_counter()
            result = subprocess.run([exe, *args], input=REQUESTS if name == "plugin" else "",
                                    text=True, capture_output=True, timeout=45,
                                    cwd=plugin.parent, env=environment)
            timings[name].append(round((time.perf_counter() - start) * 1000, 2))
            if result.returncode:
                raise RuntimeError(f"{name} failed: {result.stderr}")
            if name == "plugin":
                responses = [json.loads(line) for line in result.stdout.splitlines()]
                if [r.get("id") for r in responses] != [0, 1] or any("error" in r for r in responses):
                    raise RuntimeError(f"Unexpected handshake: {responses}")
                if [t["name"] for t in responses[1]["result"]["tools"]] != ["probe"]:
                    raise RuntimeError("The test plugin did not register its tool")
        if index == 0:
            first = cache_files(runtime)
    final = cache_files(runtime)
    return {"first_ms": {k: values[0] for k, values in timings.items()},
            "repeat_median_ms": {k: median(values[1:]) for k, values in timings.items()},
            "new_after_first": len(first.keys() - initial.keys()),
            "new_after_repeats": len(final.keys() - initial.keys()),
            "final_bytes": sum(final.values())}


def compare(host, rounds):
    # A Windows directory's read-only attribute is not an access-control list.
    for readonly in ([False] if os.name == "nt" else [False, True]):
        for strip in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                exe, runtime = stage(host, root)
                plugin = root / "probe"
                plugin.mkdir()
                (plugin / "__init__.py").write_text(PLUGIN, encoding="utf-8")
                initial = cache_files(runtime)
                candidates = [p for p in initial if source_backed(runtime, p)]
                if strip:
                    for p in candidates:
                        (runtime / p).unlink()
                dirs = [runtime, *(p for p in runtime.rglob("*") if p.is_dir() and not p.is_symlink())]
                try:
                    for folder in dirs:
                        mode = folder.stat().st_mode
                        folder.chmod((mode & ~0o222) if readonly else (mode | 0o700))
                        if readonly and os.access(folder, os.W_OK):
                            raise RuntimeError("Use an unprivileged account for the read-only check")
                    row = run(exe, runtime, plugin, rounds)
                finally:
                    for folder in dirs:
                        folder.chmod(0o700)
                print(json.dumps(dict(row, readonly=readonly, stripped=strip, rounds=rounds,
                                      candidates=len(candidates), retained=len(initial) - len(candidates),
                                      candidate_bytes=sum(initial[p] for p in candidates))), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    parser.add_argument("--rounds", type=int, default=6)
    args = parser.parse_args()
    if args.rounds < 2:
        parser.error("Use at least two rounds")
    compare(args.host.resolve(strict=True), args.rounds)
