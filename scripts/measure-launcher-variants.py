"""Compare target-specific launcher graphs and supplied matched build artifacts."""

import argparse
import hashlib
import json
import os
import shlex
import subprocess
from pathlib import Path


PACKAGE = "mercury-cliproxyapi-launcher"
VARIANTS = {
    "packaged": ("mercury-cliproxyapi-desktop", ["embedded-herdr"]),
    "matched-terminal": ("mercury-cliproxyapi-desktop", ["embedded-herdr", "mercury-gateway/default"]),
    "matched-desktop": ("mercury-cliproxyapi-desktop", ["desktop", "mercury-gateway/default"]),
    "matched-headless": ("mercury-cliproxyapi-gateway", ["gateway"]),
}
MATCHED = ("matched-terminal", "matched-desktop", "matched-headless")
GATEWAY_CRATES = ("mercury-gateway", "mercury-gateway-core")


def package_features(text):
    for line in text.splitlines():
        if "cargo build" in line and PACKAGE in line and "mercury-cliproxyapi-desktop" in line:
            words = shlex.split(line)
            return sorted(filter(None, words[words.index("--features") + 1].split(",")))
    raise ValueError("Could not find the packaged Desktop feature selection")


def validate_packaged_reference():
    names = ("package-linux.sh", "package-macos.sh", "package-windows.ps1")
    selections = [package_features((Path("scripts") / name).read_text()) for name in names]
    return aligned_variants(selections)


def aligned_variants(selections):
    features = selections[0]
    if any(other != features for other in selections[1:]):
        raise ValueError("Platform packaging features differ; compare one equivalent selection")
    if features == ["embedded-herdr"]:
        return VARIANTS
    if features == ["embedded-herdr", "openai-server"]:
        # The headless launcher must never select a Desktop feature.
        return {key: (binary, flags + ["mercury-gateway/openai-server" if key == "matched-headless"
                                      else "openai-server"])
                for key, (binary, flags) in VARIANTS.items()}
    raise ValueError("Packaging features changed; update the reference and align matched capabilities")


def output(command):
    return subprocess.check_output(command, text=True).strip()


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            value.update(block)
    return value.hexdigest()


def parse_graph(text):
    packages = {}
    for line in text.splitlines():
        package, features = line.removesuffix(" (*)").split("|", 1)
        # Cargo's display includes checkout paths for workspace and Git packages.
        identity = package.split(" (", 1)[0]
        packages.setdefault(identity, set()).update(filter(None, features.removesuffix(" (*)").split(",")))
    return {identity: sorted(features) for identity, features in sorted(packages.items())}


def crate_features(graph, name):
    matches = [features for identity, features in graph.items() if identity.split()[0] == name]
    if len(matches) != 1:
        raise ValueError(f"Expected exactly one resolved {name}")
    return matches[0]


def validate_gateway_alignment(graphs):
    for crate in GATEWAY_CRATES:
        reference = crate_features(graphs[MATCHED[0]], crate)
        for variant in MATCHED[1:]:
            if crate_features(graphs[variant], crate) != reference:
                raise ValueError(f"Gateway features differ for {crate}: {MATCHED[0]} and {variant}")


def graph_difference(before, after):
    return {
        "added_packages": sorted(after.keys() - before.keys()),
        "removed_packages": sorted(before.keys() - after.keys()),
        "changed_features": {
            package: {"before": before[package], "after": after[package]}
            for package in sorted(before.keys() & after.keys()) if before[package] != after[package]
        },
    }


def file_measurement(path):
    if not path.is_file() or path.is_symlink():
        raise ValueError("Expected a regular artifact file")
    return {"bytes": path.stat().st_size, "sha256": digest(path)}


def installed_measurement(root):
    if not root.is_dir() or root.is_symlink():
        raise ValueError("Expected an installed payload directory")
    files = [path for path in root.rglob("*") if path.is_file() and not path.is_symlink()]
    links = [path for path in root.rglob("*") if path.is_symlink()]
    return {"regular_files": len(files), "regular_file_bytes": sum(path.stat().st_size for path in files),
            "symlinks": len(links)}


def measure_artifacts(manifest, receipts):
    result = {}
    if set(manifest) != set(VARIANTS):
        raise ValueError("Artifact manifest must cover all four variants")
    for variant, entry in manifest.items():
        if entry["build"] != receipts[variant]:
            raise ValueError(f"Artifact build receipt differs from this comparison: {variant}")
        result[variant] = {
            "executable": file_measurement(Path(entry["executable"])),
            "installed": installed_measurement(Path(entry["installed_tree"])),
            "downloads": [file_measurement(Path(path)) for path in entry["downloads"]],
        }
        if not result[variant]["downloads"]:
            raise ValueError(f"No download artifacts supplied: {variant}")
        result[variant]["download_bytes"] = sum(item["bytes"] for item in result[variant]["downloads"])
    return result


def compare(target, profile, offline=False, manifest=None):
    variants = validate_packaged_reference()
    rustc = output(["rustc", "-Vv"])
    identity = {
        "revision": output(["git", "rev-parse", "HEAD"]),
        "cargo_lock_sha256": digest(Path("Cargo.lock")), "rustc": rustc,
        "target": target, "profile": profile,
        "tracked_changes": bool(output(["git", "status", "--porcelain", "--untracked-files=no"])),
        "environment": {key: value for key, value in sorted(os.environ.items())
                        if key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS") or key.startswith("CARGO_PROFILE_")},
    }
    graphs, receipts, commands = {}, {}, {}
    for variant, (binary, features) in variants.items():
        selection = ["--locked", "-p", PACKAGE, "--no-default-features", "--features", ",".join(features), "--target", target]
        tree = ["cargo", "tree", *selection, "--edges", "normal,build", "--prefix", "none", "--format", "{p}|{f}"]
        if offline:
            tree.append("--offline")
        graphs[variant] = parse_graph(output(tree))
        commands[variant] = ["cargo", "build", *selection, "--profile", profile, "--bin", binary]
        receipts[variant] = {**identity, "features": features, "binary": binary}
    validate_gateway_alignment(graphs)
    comparisons = {"packaged_to_matched_terminal": graph_difference(graphs["packaged"], graphs["matched-terminal"]),
                   "terminal_to_desktop": graph_difference(graphs["matched-terminal"], graphs["matched-desktop"]),
                   "desktop_to_headless": graph_difference(graphs["matched-desktop"], graphs["matched-headless"])}
    report = {"build_receipts": receipts, "build_commands": commands,
              "package_counts": {variant: len(graph) for variant, graph in graphs.items()},
              "gateway_features": {variant: {crate: crate_features(graph, crate) for crate in GATEWAY_CRATES}
                                   for variant, graph in graphs.items()},
              "comparisons": comparisons,
              "limits": ["Dependency graphs do not measure executable or runtime costs.",
                         "Artifact receipts are operator supplied and do not authenticate how a binary was built.",
                         "Installed bytes count regular-file lengths, excluding symlink targets and filesystem allocation.",
                         "Startup, loaded libraries, memory, throughput and client equivalence require runtime qualification."]}
    if manifest is not None:
        if identity["tracked_changes"]:
            raise ValueError("Commit tracked changes before recording matched artifacts")
        report["artifacts"] = measure_artifacts(manifest, receipts)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, help="same Rust target triple for every variant")
    parser.add_argument("--profile", default="release")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--artifacts", type=Path, help="JSON manifest containing build receipts and actual artifact paths")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    manifest = json.loads(args.artifacts.read_text()) if args.artifacts else None
    args.output.write_text(json.dumps(compare(args.target, args.profile, args.offline, manifest), indent=2) + "\n")


if __name__ == "__main__":
    main()
