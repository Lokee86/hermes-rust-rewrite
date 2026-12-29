"""Regression checks for the production WhatsApp bridge staging policy."""

import importlib.util
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("stage_bridge", Path(__file__).with_name("stage-whatsapp-bridge.py"))
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)


class BridgeStaging(unittest.TestCase):
    def test_trim_retains_runtime_data_notices_and_native_code(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            removed = ["types.d.ts", "types.d.cts", "types.d.mts", "index.js.map",
                       "index.cjs.map", "index.mjs.map", "types.d.ts.map"]
            retained = ["index.js", "index.ts", "package.json", "WAProto.proto", "LICENSE",
                        "NOTICE.txt", "COPYING", "sharp.node", "libvips.dylib", "lookup.map"]
            for name in removed + retained:
                (root / name).write_text(name)
            before = stage.inventory(root)
            stage.trim_development_artifacts(root)
            self.assertEqual(sorted(path.name for path in root.iterdir()), sorted(retained))
            self.assertEqual(stage.inventory(root)["files"], before["files"] - len(removed))
            self.assertEqual(stage.inventory(root)["bytes"], sum(len(name) for name in retained))
            stage.trim_development_artifacts(root)
            self.assertEqual(stage.inventory(root)["files"], len(retained))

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
