#!/usr/bin/env bash
# Build distributable artifacts for Duet into dist/:
#   duet_<version>_amd64.deb      (Debian/Ubuntu package)
#   duet_<version>_amd64.tar.gz   (relocatable install tree)
set -euo pipefail

cd "$(dirname "$0")/.."

APP_ID="io.github.miladkarandish.Duet"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="amd64"
DIST="dist"

if [ "${DUET_SKIP_BUILD:-0}" != "1" ]; then
  cargo build --release --locked
fi

rm -rf "$DIST"
mkdir -p "$DIST"

STAGE="$(mktemp -d)"
DEBROOT="$(mktemp -d)"
chmod 755 "$STAGE" "$DEBROOT"
trap 'rm -rf "$STAGE" "$DEBROOT"' EXIT

install -Dm755 target/release/duet "$STAGE/usr/bin/duet"
install -Dm644 "data/$APP_ID.desktop" "$STAGE/usr/share/applications/$APP_ID.desktop"
install -Dm644 "data/$APP_ID.svg" "$STAGE/usr/share/icons/hicolor/scalable/apps/$APP_ID.svg"
install -Dm644 "data/$APP_ID.metainfo.xml" "$STAGE/usr/share/metainfo/$APP_ID.metainfo.xml"
install -Dm644 README.md "$STAGE/usr/share/doc/duet/README.md"
install -Dm644 PLAN.md "$STAGE/usr/share/doc/duet/PLAN.md"
install -Dm644 LICENSE "$STAGE/usr/share/doc/duet/LICENSE"
install -Dm644 /dev/null "$STAGE/usr/share/doc/duet/copyright"
{
  echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
  echo "Upstream-Name: Duet"
  echo "Upstream-Contact: Milad Karandish <miladkaarandish@gmail.com>"
  echo "Source: https://github.com/MiladKarandish/duet"
  echo
  echo "Files: *"
  echo "Copyright: 2026 Milad Karandish"
  echo "License: MIT"
  sed 's/^/ /' LICENSE
} > "$STAGE/usr/share/doc/duet/copyright"

tar -C "$STAGE" -czf "$DIST/duet_${VERSION}_${ARCH}.tar.gz" .

cp -a "$STAGE/." "$DEBROOT/"
mkdir -p "$DEBROOT/DEBIAN"
cat > "$DEBROOT/DEBIAN/control" <<CTRL
Package: duet
Version: ${VERSION}
Section: sound
Priority: optional
Architecture: ${ARCH}
Maintainer: Milad Karandish <miladkaarandish@gmail.com>
Depends: libgtk-4-1 (>= 4.12), libadwaita-1-0 (>= 1.5), pipewire, pipewire-pulse, wireplumber, pulseaudio-utils
Recommends: mpv
Suggests: vlc
Description: Movie nights for two or up to four on Linux, built on PipeWire.
 Shared headphone audio with up to four listeners, independent volumes,
 per-listener sync delay, flash-&-click and measured microphone latency
 calibration, Bluetooth quality checks, hands-off auto-start and background
 mode, optional tray icon/global shortcuts, and one-click movie playback in
 mpv with the right lip-sync offset.
Homepage: https://github.com/MiladKarandish/duet
CTRL
sed -i 's|^Exec=duet|Exec=/usr/bin/duet|' "$DEBROOT/usr/share/applications/$APP_ID.desktop"
dpkg-deb --build --root-owner-group "$DEBROOT" "$DIST/duet_${VERSION}_${ARCH}.deb" >/dev/null

echo "Built:"
ls -lh "$DIST"
