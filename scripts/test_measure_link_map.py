"""Small Mach-O fixtures, runnable without an Apple toolchain."""
import importlib.util
import json
from pathlib import Path
import struct
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("measurement", Path(__file__).with_name("measure-link-map.py"))
measurement = importlib.util.module_from_spec(spec)
spec.loader.exec_module(measurement)


def executable():
    header = struct.pack("<8I", 0xfeedfacf, 0x0100000c, 0, 2, 2, 304, 0, 0)

    def segment(name, section, base, flags):
        return (struct.pack("<II16s4Q4I", 0x19, 152, name, base, 16, 336, 16, 7, 5, 1, 0)
                + struct.pack("<16s16s2Q8I", section, name, base, 16, 336, 0, 0, 0, flags, 0, 0, 0))

    return (header + segment(b"__TEXT", b"__text", 4096, 0)
            + segment(b"__DATA", b"__bss", 8192, 1) + bytes(16))


MAP = """# Path: /private/build directory/launcher
# Arch: arm64
# Object files:
[  0] linker synthesized
[  1] /private/build directory/libsocket-aa11.rlib(unit.o)
[  2] /private/libsocket-bb22.rlib(another.o)
# Sections:
0x1000 0x10 __TEXT __text
0x2000 0x10 __DATA __bss
# Symbols:
0x1000 0x0 [  0] alias
0x1000 0x4 [  2] private_symbol
0x1004 0x8 [  1] private_symbol
0x100c 0x2 [  0] stub
0x2000 0x10 [  2] storage
# Dead Stripped Symbols:
<<dead>> 0xffff [  2] unused
"""


class LinkMapTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.binary = Path(folder.name) / "launcher"
        self.binary.write_bytes(executable())
        self.link_map = self.binary.with_suffix(".map")
        self.link_map.write_text(MAP)

    def test_rejects_overlapping_file_and_virtual_sections(self):
        for field, value, fmt in [(64, 0, "I"), (32, 4096, "Q")]:
            data = bytearray(executable())
            # Make the second section file-backed at the same offset or
            # move its virtual address onto __text, retaining zero-fill.
            struct.pack_into("<" + fmt, data, 32 + 152 + 72 + field, value)
            self.binary.write_bytes(data)
            with self.assertRaisesRegex(ValueError, "Overlapping"):
                measurement.measure(self.binary)

    def test_attributes_separate_archives_and_preserves_unassigned_bytes(self):
        report = measurement.measure(self.binary, self.link_map)
        self.assertEqual([(r["object_group"], r["bytes"]) for r in report["contributors"]],
                         [("socket-aa11", 8), ("socket-bb22", 4), ("(linker)", 2)])
        self.assertEqual(report["unattributed_section_bytes"], 2)
        self.assertEqual(report["file_bytes"], report["outside_sections"] + 16)
        self.assertNotIn("private", json.dumps(report))

    def test_released_file_without_map(self):
        report = measurement.measure(self.binary)
        self.assertEqual(report["sections"], {"__TEXT/__text": 16})
        self.assertNotIn("contributors", report)

    def test_rejects_inconsistent_or_ambiguous_map(self):
        for old, new in [("arm64", "x86_64"), ("0x10 __TEXT", "0x12 __TEXT"),
                         ("0x1004", "0x1003"), ("0x100c", "0x100f"),
                         ("[  0] stub", "[  8] stub"), ("# Symbols:", "# Missing:")]:
            with self.subTest(old=old):
                self.link_map.write_text(MAP.replace(old, new))
                with self.assertRaises(ValueError):
                    measurement.measure(self.binary, self.link_map)

    def test_rejects_truncated_or_fat_binary(self):
        for data in (executable()[:-1], bytes(128)):
            self.binary.write_bytes(data)
            with self.assertRaises(ValueError):
                measurement.measure(self.binary)


if __name__ == "__main__":
    unittest.main()
