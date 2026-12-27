#!/usr/bin/env bash
# Build and install Duet for the current user (no root needed).
set -euo pipefail

cd "$(dirname "$0")/.."

PREFIX="${PREFIX:-$HOME/.local}"
APP_ID="io.github.miladkarandish.Duet"

echo "Building Duet (release)…"
cargo build --release

install -Dm755 target/release/duet "$PREFIX/bin/duet"
# Point the launcher at the installed binary explicitly: some desktop sessions
# do not include ~/.local/bin in the PATH they hand to applications. Keep
# trailing arguments such as `%f` for "Open With Duet".
install -d "$PREFIX/share/applications"
awk -v exe="$PREFIX/bin/duet" '{
  if ($0 ~ /^Exec=duet( |$)/) print "Exec=" exe substr($0, 10); else print
}' "data/$APP_ID.desktop" > "$PREFIX/share/applications/$APP_ID.desktop"
chmod 644 "$PREFIX/share/applications/$APP_ID.desktop"
install -Dm644 "data/$APP_ID.svg" "$PREFIX/share/icons/hicolor/scalable/apps/$APP_ID.svg"
install -Dm644 "data/$APP_ID.metainfo.xml" "$PREFIX/share/metainfo/$APP_ID.metainfo.xml"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$PREFIX/share/applications" >/dev/null 2>&1 || true
fi
if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$PREFIX/share/applications/$APP_ID.desktop" || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo
echo "Installed:"
echo "  $PREFIX/bin/duet"
echo "  $PREFIX/share/applications/$APP_ID.desktop"
echo
echo "If $PREFIX/bin is not in your PATH yet, add it or launch with the full path."
