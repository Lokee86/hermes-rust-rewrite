#!/bin/sh
# Build a relocatable Linux native distribution. Its bin and share directories
# also follow the XDG layout when installed under the same prefix.
set -eu
cd "$(dirname "$0")/.."
destination=${1:-"$PWD/dist"}
mkdir -p "$destination"
destination=$(cd "$destination" && pwd)
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
# mercury-python-host embeds this exact CPython; it ships in lib/mercury/python.
if [ -z "${PYO3_CONFIG_FILE:-}" ]; then
    python_settings=$(scripts/python-runtime.sh)
    while IFS= read -r setting; do
        export "$setting"
    done <<EOF
$python_settings
EOF
fi
# Releases build optimized. A pull request only smoke-tests the package, so CI sets PACKAGE_PROFILE=dev
# there: that reuses every crate its tests just compiled instead of building the release from scratch.
profile=${PACKAGE_PROFILE:-release}
cargo build --locked --profile "$profile" -p mercury-cliproxyapi-launcher --features "embedded-herdr,openai-server" --bin mercury-cliproxyapi-desktop
cargo build --locked --profile "$profile" -p mercury-python-host
target=$(cargo metadata --locked --no-deps --format-version 1 | "$PYO3_PYTHON" -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
case $profile in dev) out=debug ;; *) out=$profile ;; esac
stage="$build/Mercury"
install -d "$stage/bin" "$stage/share/applications" "$stage/share/icons/hicolor/512x512/apps" "$stage/share/licenses/mercury"
install -m755 "$target/$out/mercury-cliproxyapi-desktop" "$stage/bin/mercury"
install -m755 "$target/$out/mercury-python-host" "$stage/bin/"
scripts/bundle-python.sh "$PYO3_PYTHON" "$stage/lib/mercury/python"
"$PYO3_PYTHON" scripts/stage-whatsapp-bridge.py "$stage/share/mercury/whatsapp-bridge"
"$stage/bin/mercury-python-host" --version | grep -q " $stage/lib/mercury/python\$" || { echo "mercury-python-host does not run the bundled Python" >&2; exit 1; }
"$PYO3_PYTHON" scripts/smoke-openai-server.py "$stage/bin/mercury"
install -m644 assets/icon.png "$stage/share/icons/hicolor/512x512/apps/io.github.itsflownium.mercury.png"
install -m644 packaging/linux/io.github.itsflownium.mercury.desktop "$stage/share/applications/"
"$PYO3_PYTHON" scripts/reliquary-notices.py stage "$stage/share/licenses/mercury" "$stage/bin/mercury" \
    --save-runtime-notices "$stage/share/licenses/mercury/Herdr-THIRD-PARTY-NOTICES"
for notice in crates/desktop/assets/fonts/*NOTICE.txt crates/desktop/assets/fonts/*LICENSE*.txt; do
  if [ -f "$notice" ]; then install -m644 "$notice" "$stage/share/licenses/mercury/"; fi
done
tar -C "$build" -czf "$destination/Mercury-linux-$(uname -m).tar.gz" Mercury
# Preserve the launch path used by older scripted installers.
cp -al "$stage" "$build/Hermes"
ln -s mercury "$build/Hermes/bin/hermes"
tar -C "$build" -czf "$destination/Hermes-linux-$(uname -m).tar.gz" Hermes
# The same files as a Debian package, under /opt with a launcher on the path.
if command -v dpkg-deb >/dev/null; then
    version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
    deb="$build/deb"
    install -d "$deb/DEBIAN" "$deb/opt" "$deb/usr/bin" "$deb/usr/share/applications" "$deb/usr/share/icons/hicolor/512x512/apps"
    cp -a "$stage" "$deb/opt/mercury"
    ln -s /opt/mercury/bin/mercury "$deb/usr/bin/mercury"
    cp "$stage"/share/icons/hicolor/512x512/apps/*.png "$deb/usr/share/icons/hicolor/512x512/apps/"
    for entry in "$stage"/share/applications/*.desktop; do
        sed 's|^Exec=[^ ]*|Exec=/opt/mercury/bin/mercury|' "$entry" > "$deb/usr/share/applications/$(basename "$entry")"
    done
    cat > "$deb/DEBIAN/control" <<CONTROL
Package: mercury-desktop
Conflicts: hermes-rust
Replaces: hermes-rust
Provides: hermes-rust
Version: $version
Architecture: $(dpkg --print-architecture)
Maintainer: itsflownium <157689911+itsflownium@users.noreply.github.com>
Depends: libwebkit2gtk-4.1-0, libgtk-3-0t64 | libgtk-3-0, libasound2t64 | libasound2, libxdo3, libdbus-1-3, libxkbcommon-x11-0
Section: utils
Priority: optional
Description: Mercury desktop, the community Rust rewrite
CONTROL
    chmod -R u+rwX,go+rX,go-w "$deb"
    arch=$(dpkg --print-architecture)
    dpkg-deb --root-owner-group --build "$deb" "$destination/Mercury-linux-$arch.deb" >/dev/null
    cp "$destination/Mercury-linux-$arch.deb" "$destination/Hermes-linux-$arch.deb"
fi
