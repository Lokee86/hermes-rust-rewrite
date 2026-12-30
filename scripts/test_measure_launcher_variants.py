"""Fixtures for matched launcher graph and artifact comparisons."""

import copy
import importlib.util
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("variants", Path(__file__).with_name("measure-launcher-variants.py"))
measure = importlib.util.module_from_spec(spec)
spec.loader.exec_module(measure)


class LauncherVariants(unittest.TestCase):
    def test_packaging_feature_parser_accepts_multiple_values(self):
        command = ('cargo build --locked -p mercury-cliproxyapi-launcher '
                   '--features "embedded-herdr,openai-server" --bin mercury-cliproxyapi-desktop')
        self.assertEqual(measure.package_features(command), ["embedded-herdr", "openai-server"])
        measure.validate_packaged_reference()

    def test_new_optional_routes_must_match_across_variants(self):
        packaged = ["embedded-herdr", "openai-server"]
        variants = measure.aligned_variants([packaged] * 3)
        self.assertEqual(variants["packaged"][1], packaged)
        self.assertEqual(variants["matched-headless"][1], ["gateway", "mercury-gateway/openai-server"])
        with self.assertRaisesRegex(ValueError, "differ"):
            measure.aligned_variants([packaged, ["embedded-herdr"]])
        with self.assertRaisesRegex(ValueError, "changed"):
            measure.aligned_variants([["other"]])

    def test_graph_features_and_package_differences(self):
        graph = measure.parse_graph("app v1.0 (/checkout)|default\ndep v2.0|a,b\ndep v2.0|a,b (*)")
        self.assertEqual(graph, {"app v1.0": ["default"], "dep v2.0": ["a", "b"]})
        changed = {"dep v2.0": ["a"], "other v1.0": []}
        difference = measure.graph_difference(graph, changed)
        self.assertEqual(difference["added_packages"], ["other v1.0"])
        self.assertEqual(difference["removed_packages"], ["app v1.0"])
        self.assertEqual(difference["changed_features"]["dep v2.0"]["after"], ["a"])

    def test_gateway_feature_confounds_are_rejected(self):
        graph = {"mercury-gateway v0.5.0": ["default"], "mercury-gateway-core v0.5.0": []}
        graphs = {variant: copy.deepcopy(graph) for variant in measure.MATCHED}
        measure.validate_gateway_alignment(graphs)
        graphs["matched-headless"]["mercury-gateway v0.5.0"].append("openai-server")
        with self.assertRaisesRegex(ValueError, "Gateway features differ"):
            measure.validate_gateway_alignment(graphs)

    def test_real_file_inventory_and_receipt_mismatch(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            executable, download = root / "executable", root / "download"
            executable.write_bytes(b"binary")
            download.write_bytes(b"compressed")
            installed = root / "installed"
            installed.mkdir()
            (installed / "payload").write_bytes(b"payload")
            receipts = {variant: {"revision": "same", "target": "same"} for variant in measure.VARIANTS}
            manifest = {variant: {"build": receipt, "executable": str(executable),
                                 "installed_tree": str(installed), "downloads": [str(download)]}
                        for variant, receipt in receipts.items()}
            report = measure.measure_artifacts(manifest, receipts)
            self.assertEqual(report["packaged"]["executable"]["bytes"], 6)
            self.assertEqual(report["packaged"]["installed"]["regular_file_bytes"], 7)
            self.assertEqual(report["packaged"]["download_bytes"], 10)
            manifest["packaged"]["build"] = {"revision": "different"}
            with self.assertRaisesRegex(ValueError, "receipt differs"):
                measure.measure_artifacts(manifest, receipts)
            del manifest["packaged"]
            with self.assertRaisesRegex(ValueError, "all four"):
                measure.measure_artifacts(manifest, receipts)


if __name__ == "__main__":
    unittest.main()
