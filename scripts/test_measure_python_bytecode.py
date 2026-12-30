"""Safety checks for the packaged Python bytecode comparison."""
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest


spec = importlib.util.spec_from_file_location("measure", Path(__file__).with_name("measure-python-bytecode.py"))
measure = importlib.util.module_from_spec(spec)
spec.loader.exec_module(measure)


class BytecodeInventory(unittest.TestCase):
    def test_only_tagged_caches_with_matching_source_are_candidates(self):
        with tempfile.TemporaryDirectory() as root:
            runtime = Path(root)
            cache = runtime / "pkg" / "__pycache__"
            cache.mkdir(parents=True)
            (cache.parent / "__init__.py").touch()
            (cache.parent / "module.py").write_text("x = 1")
            (cache.parent / "legacy.pyc").write_bytes(b"keep")
            (cache.parent / "native.pyd").write_bytes(b"keep")
            for name in ("__init__.cpython-313", "module.cpython-313.opt-1",
                         "no_source.cpython-313", "module.unknown"):
                (cache / (name + ".pyc")).write_bytes(b"cache")
            inventory = measure.cache_files(runtime)
            self.assertEqual(sum(inventory.values()), 24)
            candidates = {p.name for p in inventory if measure.source_backed(runtime, p)}
            self.assertEqual(candidates, {"__init__.cpython-313.pyc", "module.cpython-313.opt-1.pyc"})

    def test_staged_runtime_is_independent_of_the_installation(self):
        with tempfile.TemporaryDirectory() as root:
            app = Path(root) / "app"
            host = app / ("mercury-python-host.exe" if os.name == "nt" else "bin/mercury-python-host")
            host.parent.mkdir(parents=True)
            host.write_bytes(b"host")
            runtime = app / ("python" if os.name == "nt" else "lib/mercury/python")
            runtime.mkdir(parents=True)
            (runtime / "only.pyc").write_bytes(b"preserve")
            copy = Path(root) / "copy"
            copy.mkdir()
            exe, staged = measure.stage(host, copy)
            self.assertEqual(exe.read_bytes(), b"host")
            (staged / "only.pyc").unlink()
            self.assertEqual((runtime / "only.pyc").read_bytes(), b"preserve")


if __name__ == "__main__":
    unittest.main()
