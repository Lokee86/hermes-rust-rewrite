"""Report file-backed Mach-O sections and attribute live ranges from an Apple linker map."""
import argparse
from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import re
import struct


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def name(field):
    value = field.split(b"\0", 1)[0].decode("ascii")
    if not re.fullmatch(r"[a-zA-Z0-9_.$]+", value):
        raise ValueError("Unexpected segment or section name")
    return value


def layout(binary):
    """Read a single little-endian 64-bit executable. Never count virtual zero-fill."""
    length = binary.stat().st_size
    sections = {}
    file_ranges = []
    with binary.open("rb") as source:
        magic, cpu, _, kind, count, size, _, _ = struct.unpack("<8I", source.read(32))
        arch = {0x0100000C: "arm64", 0x01000007: "x86_64"}.get(cpu)
        if magic != 0xFEEDFACF or not arch or kind != 2 or size + 32 > length:
            raise ValueError("Expected a thin arm64 or x86_64 Mach-O executable")
        for _ in range(count):
            start = source.tell()
            command, width = struct.unpack("<II", source.read(8))
            if width < 8 or start + width > size + 32:
                raise ValueError("Invalid load command")
            if command == 0x19:  # LC_SEGMENT_64
                segment, _, _, _, _, _, _, entries, _ = struct.unpack("<16s4Q4I", source.read(64))
                if width != 72 + 80 * entries:
                    raise ValueError("Invalid segment length")
                for _ in range(entries):
                    section, parent, address, span, offset, _, _, _, flags, *_ = struct.unpack(
                        "<16s16s2Q8I", source.read(80))
                    key = name(segment) + "/" + name(section)
                    backed = flags & 0xff not in (1, 0xc, 0x12)
                    if parent != segment or key in sections or (backed and offset + span > length):
                        raise ValueError("Invalid section layout")
                    if span:
                        sections[key] = (address, span, backed)
                        if backed:
                            file_ranges.append((offset, offset + span))
            source.seek(start + width)
        if source.tell() != size + 32:
            raise ValueError("Incomplete load commands")
    if "__TEXT/__text" not in sections:
        raise ValueError("Missing executable code")
    virtual_ranges = [(address, address + span) for address, span, _ in sections.values()]
    for ranges in (file_ranges, virtual_ranges):
        ranges.sort()
        if any(end > start for (_, end), (start, _) in zip(ranges, ranges[1:])):
            raise ValueError("Overlapping executable sections")
    return arch, sections


def owner(path):
    # Preserve Cargo's disambiguator so independent builds of one crate stay visible.
    archive = re.search(r"(?:^|/)lib([a-zA-Z0-9_+-]+)\.(?:rlib|a)\(", path)
    if archive:
        return archive[1]
    if path == "linker synthesized":
        return "(linker)"
    return "(other objects)"


def attribute(lines, arch, sections):
    objects = {}
    mapped = {}
    totals = defaultdict(Counter)
    ranges = sorted((base, base + span, key, backed) for key, (base, span, backed) in sections.items())
    cursor = end = 0
    state = "header"
    for raw in lines:
        line = raw.rstrip("\r\n")
        if line.startswith("# Dead Stripped Symbols"):
            break
        if line.startswith("# Arch:"):
            if line.split(":", 1)[1].strip() != arch:
                raise ValueError("Linker map architecture mismatch")
            state = "arch"
        elif line == "# Object files:" and state == "arch":
            state = "objects"
        elif line == "# Sections:" and state == "objects":
            state = "sections"
        elif line == "# Symbols:" and state == "sections":
            if mapped != {key: value[:2] for key, value in sections.items()}:
                raise ValueError("Linker map and executable section layouts differ")
            state = "symbols"
        elif not line or line.startswith("#"):
            continue
        elif state == "objects":
            match = re.fullmatch(r"\[\s*(\d+)\]\s+(.+)", line)
            if not match or int(match[1]) in objects:
                raise ValueError("Invalid object record")
            objects[int(match[1])] = owner(match[2])
        elif state == "sections":
            address, size, segment, section = line.split()
            key = segment + "/" + section
            if key in mapped:
                raise ValueError("Duplicate map section")
            mapped[key] = int(address, 16), int(size, 16)
        elif state == "symbols":
            match = re.match(r"(0x[\da-fA-F]+)\s+(0x[\da-fA-F]+)\s+\[\s*(\d+)\]", line)
            if not match or int(match[3]) not in objects:
                raise ValueError("Invalid live symbol record")
            address, size = int(match[1], 16), int(match[2], 16)
            if not size:
                continue
            while cursor < len(ranges) and address >= ranges[cursor][1]:
                cursor += 1
            if cursor == len(ranges) or address < end:
                raise ValueError("Overlapping or out-of-order live symbols")
            start, limit, key, backed = ranges[cursor]
            end = address + size
            if address < start or end > limit:
                raise ValueError("Symbol outside its section")
            if backed:
                totals[objects[int(match[3])]][key] += size
        else:
            raise ValueError("Unexpected linker map record")
    if state != "symbols" or not totals:
        raise ValueError("Incomplete linker map")
    rows = [{"object_group": group, "bytes": sum(parts.values()), "sections": dict(parts)}
            for group, parts in totals.items()]
    return sorted(rows, key=lambda row: (-row["bytes"], row["object_group"]))


def measure(binary, link_map=None):
    arch, sections = layout(binary)
    sizes = {key: span for key, (_, span, backed) in sections.items() if backed}
    length = binary.stat().st_size
    report = {"architecture": arch, "sha256": digest(binary), "file_bytes": length,
              "sections": sizes, "outside_sections": length - sum(sizes.values())}
    if link_map:
        with link_map.open(encoding="utf-8", errors="replace") as lines:
            groups = attribute(lines, arch, sections)
        report["map_sha256"] = digest(link_map)
        report["contributors"] = groups
        report["unattributed_section_bytes"] = sum(sizes.values()) - sum(row["bytes"] for row in groups)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--map", type=Path, help="Apple ld map from the same link as the executable")
    args = parser.parse_args()
    try:
        print(json.dumps(measure(args.binary, args.map), indent=2))
    except (OSError, ValueError, struct.error) as exc:
        parser.error(str(exc))
