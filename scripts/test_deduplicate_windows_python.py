"""Platform-independent fixtures for the Windows package DLL inventory."""

import importlib.util
import os
import tempfile
import unittest
import zipfile
from pathlib import Path

spec = importlib.util.spec_from_file_location("windows_python", Path(__file__).with_name("deduplicate-windows-python.py"))
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)


class WindowsPythonInventory(unittest.TestCase):
    def make_runtime(self, root):
        (root / "python").mkdir()
        (root / "mercury-python-host.exe").touch()
        for name in stage.RUNTIME_DLLS:
            (root / name).write_bytes(name.encode())
            (root / "python" / name).write_bytes(name.encode())

    @unittest.skipUnless(os.name == "nt", "Windows directory junction")
    def test_junction_does_not_remove_external_files(self):
        import _winapi

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "stage"
            root.mkdir()
            (root / "mercury-python-host.exe").touch()
            (root / "python3.dll").write_bytes(b"preserve")
            outside = root.parent / "outside"
            outside.mkdir()
            target = outside / "python3.dll"
            target.write_bytes(b"preserve")
            _winapi.CreateJunction(str(outside), str(root / "python"))
            with self.assertRaises(RuntimeError):
                stage.deduplicate(root)
            self.assertEqual(target.read_bytes(), b"preserve")

    def test_identical_nested_dlls_removed_and_everything_else_retained(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_runtime(root)
            for name in ("_ssl.pyd", "libcrypto-3.dll", "LICENSE.txt"):
                (root / "python" / name).write_text(name)
            result = stage.deduplicate(root)
            self.assertEqual(result["removed_files"], list(stage.RUNTIME_DLLS))
            self.assertEqual(result["removed_bytes"], sum(len(name) for name in stage.RUNTIME_DLLS))
            for name in stage.RUNTIME_DLLS:
                self.assertEqual((root / name).read_bytes(), name.encode())
                self.assertFalse((root / "python" / name).exists())
            self.assertEqual(sorted(path.name for path in (root / "python").iterdir()),
                             ["LICENSE.txt", "_ssl.pyd", "libcrypto-3.dll"])
            self.assertEqual(stage.deduplicate(root), {"removed_files": [], "removed_bytes": 0})

    def test_mismatch_or_missing_root_preserves_all_nested_copies(self):
        for missing in (False, True):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                self.make_runtime(root)
                last = root / stage.RUNTIME_DLLS[-1]
                if missing:
                    last.unlink()
                else:
                    last.write_bytes(b"different runtime")
                with self.assertRaises(RuntimeError):
                    stage.deduplicate(root)
                self.assertTrue(all((root / "python" / name).is_file() for name in stage.RUNTIME_DLLS))

    def test_linked_runtime_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_runtime(root)
            candidate = root / "python" / stage.RUNTIME_DLLS[0]
            candidate.unlink()
            try:
                candidate.symlink_to(root / stage.RUNTIME_DLLS[0])
            except OSError as error:
                self.skipTest(f"Symlink creation is unavailable: {error}")
            with self.assertRaisesRegex(RuntimeError, "symlink"):
                stage.deduplicate(root)
            self.assertTrue(candidate.is_symlink())

    def test_offline_probe_wheel_contains_metadata_and_module(self):
        with tempfile.TemporaryDirectory() as temporary:
            wheel = stage.probe_wheel(Path(temporary))
            with zipfile.ZipFile(wheel) as archive:
                self.assertIn("installed from local wheel", archive.read("mercury_package_probe.py").decode())
                self.assertIn("Tag: py3-none-any", archive.read("mercury_package_probe-1.0.dist-info/WHEEL").decode())


if __name__ == "__main__":
    unittest.main()
