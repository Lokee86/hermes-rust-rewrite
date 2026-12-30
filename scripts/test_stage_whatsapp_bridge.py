"""Regression checks for the production WhatsApp bridge staging policy."""

import importlib.util
import os
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("stage_bridge", Path(__file__).with_name("stage-whatsapp-bridge.py"))
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)


class BridgeStaging(unittest.TestCase):
    @unittest.skipUnless(os.name == "nt", "Windows directory junction")
    def test_junction_does_not_remove_external_files(self):
        import _winapi

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "stage"
            root.mkdir()
            outside = root.parent / "outside"
            outside.mkdir()
            target = outside / "external.d.ts"
            target.write_bytes(b"preserve")
            _winapi.CreateJunction(str(outside), str(root / "node_modules"))
            with self.assertRaises(RuntimeError):
                stage.trim_development_artifacts(root)
            self.assertEqual(target.read_bytes(), b"preserve")

    def test_trim_retains_runtime_data_notices_and_native_code(self):
        with tempfile.TemporaryDirectory() as temporary:
            destination = Path(temporary)
            root = destination / "node_modules"
            root.mkdir()
            (destination / "root.d.ts").write_text("keep root declaration")
            removed = ["types.d.ts", "types.d.cts", "types.d.mts", "index.js.map",
                       "index.cjs.map", "index.mjs.map", "types.d.ts.map"]
            retained = ["index.js", "index.ts", "package.json", "WAProto.proto", "LICENSE",
                        "NOTICE.txt", "COPYING", "sharp.node", "libvips.dylib", "lookup.map"]
            for name in removed + retained:
                (root / name).write_text(name)
            before = stage.inventory(root)
            stage.trim_development_artifacts(destination)
            self.assertEqual(sorted(path.name for path in root.iterdir()), sorted(retained))
            self.assertEqual(stage.inventory(root)["files"], before["files"] - len(removed))
            self.assertEqual(stage.inventory(root)["bytes"], sum(len(name) for name in retained))
            stage.trim_development_artifacts(destination)
            self.assertEqual(stage.inventory(root)["files"], len(retained))
            self.assertEqual((destination / "root.d.ts").read_text(), "keep root declaration")

    def test_destination_refuses_unrelated_files_without_removing_them(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source"
            source.mkdir()
            destination = root / "stage"
            destination.mkdir()
            modules = destination / "node_modules"
            modules.mkdir()
            unrelated = modules / "keep.txt"
            unrelated.write_text("unrelated dependency")
            lock = destination / "bun.lock"
            lock.write_text("unrelated lock")
            with self.assertRaisesRegex(RuntimeError, "not a bridge stage"):
                stage.validate_destination(destination, source)
            self.assertEqual(unrelated.read_text(), "unrelated dependency")
            self.assertEqual(lock.read_text(), "unrelated lock")
            for asset in stage.BRIDGE_ASSETS:
                (source / asset).write_text(asset)
                (destination / asset).write_text(asset)
            stage.validate_destination(destination, source)
            (destination / "keep.txt").touch()
            with self.assertRaisesRegex(RuntimeError, "unrecognized"):
                stage.validate_destination(destination, source)
            self.assertTrue(unrelated.is_file())

    def test_pruning_rejects_links_outside_modules_and_keeps_root_artifacts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            stage_root = root / "stage"
            stage_root.mkdir()
            modules = stage_root / "node_modules"
            modules.mkdir()
            outside = root / "outside.d.ts"
            outside.write_text("keep")
            try:
                (modules / "linked.d.ts").symlink_to(outside)
            except OSError as error:
                self.skipTest(f"Symlink creation is unavailable: {error}")
            with self.assertRaisesRegex(RuntimeError, "escapes node_modules"):
                stage.trim_development_artifacts(stage_root)
            self.assertEqual(outside.read_text(), "keep")
            (modules / "linked.d.ts").unlink()
            (stage_root / "root.d.ts").write_text("keep root")
            (modules / "types.d.ts").touch()
            stage.trim_development_artifacts(stage_root)
            self.assertEqual((stage_root / "root.d.ts").read_text(), "keep root")
            self.assertFalse((modules / "types.d.ts").exists())
            modules.rmdir()
            modules.symlink_to(root, target_is_directory=True)
            with self.assertRaisesRegex(RuntimeError, "must not be a symlink"):
                stage.trim_development_artifacts(stage_root)

    def test_inventory_rejects_missing_runtime_and_untrimmed_tree(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaisesRegex(RuntimeError, "Required WhatsApp bridge file"):
                stage.verify_inventory(root, False)
            for relative in stage.REQUIRED_FILES:
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            declaration = root / "node_modules/types.d.ts"
            declaration.touch()
            with self.assertRaisesRegex(RuntimeError, "Development artifact remains"):
                stage.verify_inventory(root, False)
            stage.verify_inventory(root, True)
            declaration.unlink()
            stage.verify_inventory(root, False)


if __name__ == "__main__":
    unittest.main()
