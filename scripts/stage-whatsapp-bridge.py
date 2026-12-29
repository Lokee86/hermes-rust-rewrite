"""Ship the pinned linked-device bridge alongside the native owner."""

import argparse
import json
import os
import shutil
import subprocess
from pathlib import Path


DEVELOPMENT_SUFFIXES = (
    ".d.ts", ".d.mts", ".d.cts", ".js.map", ".mjs.map", ".cjs.map",
    ".d.ts.map", ".d.mts.map", ".d.cts.map",
)
REQUIRED_FILES = (
    "bridge.mjs", "package.json", "package-lock.json",
    "node_modules/@whiskeysockets/baileys/lib/index.js",
    "node_modules/@whiskeysockets/baileys/WAProto/index.js",
    "node_modules/@whiskeysockets/baileys/WAProto/WAProto.proto",
    "node_modules/@whiskeysockets/baileys/LICENSE",
    "node_modules/sharp/package.json",
)
RUNTIME_PROBE = """
import assert from 'node:assert/strict';
const { default: makeSocket, proto, initAuthCreds } = await import('@whiskeysockets/baileys');
assert.equal(typeof makeSocket, 'function');
assert.ok(initAuthCreds().registrationId >= 0);
const message = { conversation: 'Mercury packaging probe' };
assert.equal(proto.Message.decode(proto.Message.encode(message).finish()).conversation, message.conversation);
const { default: sharp } = await import('sharp');
const image = await sharp({ create: { width: 4, height: 4, channels: 3, background: '#123456' } })
  .png().toBuffer();
const resized = await sharp(image).resize(2, 2).jpeg().toBuffer();
const metadata = await sharp(resized).metadata();
assert.equal(metadata.format, 'jpeg');
assert.equal(metadata.width, 2);
assert.equal(metadata.height, 2);
"""


def development_artifact(path: Path) -> bool:
    return path.name.endswith(DEVELOPMENT_SUFFIXES)


def inventory(directory: Path) -> dict:
    files = [path for path in directory.rglob("*") if path.is_file()]
    return {"files": len(files), "bytes": sum(path.stat().st_size for path in files)}


def trim_development_artifacts(directory: Path) -> None:
    # Only declarations and JavaScript/declaration source maps from the frozen tree.
    # In particular, keep executable TypeScript, protocol data, licenses and native code.
    for path in sorted(directory.rglob("*")):
        if path.is_file() and development_artifact(path):
            path.unlink()


def verify_inventory(destination: Path, include_development_artifacts: bool) -> None:
    for relative in REQUIRED_FILES:
        if not (destination / relative).is_file():
            raise RuntimeError(f"Required WhatsApp bridge file is missing: {relative}")
    if not include_development_artifacts:
        for path in (destination / "node_modules").rglob("*"):
            if path.is_file() and development_artifact(path):
                raise RuntimeError(f"Development artifact remains in WhatsApp bridge: {path}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--include-development-artifacts", action="store_true",
                        help="retain declarations and source maps for debugging the same frozen tree")
    args = parser.parse_args()
    repository = Path(__file__).resolve().parents[1]
    source = repository / "crates/plugins/whatsapp/bridge"
    destination = args.destination.resolve()
    if destination == source:
        parser.error("destination must differ from the bridge source directory")
    bun = os.environ.get("MERCURY_BUN", os.environ.get("HERMES_BUN") or shutil.which("bun"))
    if not bun:
        raise SystemExit("Bun 1.4 or newer is required to package the WhatsApp bridge")
    destination.mkdir(parents=True, exist_ok=True)
    # Reinstall even when inspecting a retained staging directory: Bun's install cache
    # must not leave files from a prior dependency tree or a previous debug staging.
    modules = destination / "node_modules"
    if modules.is_symlink():
        modules.unlink()
    elif modules.exists():
        shutil.rmtree(modules)
    for lock in ("bun.lock", "bun.lockb"):
        (destination / lock).unlink(missing_ok=True)
    for asset in ("bridge.mjs", "package.json", "package-lock.json"):
        shutil.copyfile(source / asset, destination / asset)
    subprocess.run(
        [bun, "install", "--frozen-lockfile", "--production", "--ignore-scripts", "--no-progress"],
        cwd=destination,
        check=True,
    )
    before = inventory(destination)
    if not args.include_development_artifacts:
        trim_development_artifacts(modules)
    verify_inventory(destination, args.include_development_artifacts)
    subprocess.run([bun, "-e", RUNTIME_PROBE], cwd=destination, check=True)
    print(json.dumps({"whatsapp_bridge": {"before": before, "after": inventory(destination)}}, sort_keys=True))


if __name__ == "__main__":
    main()
