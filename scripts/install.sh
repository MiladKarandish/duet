#!/usr/bin/env bash
# Build and install Duet for the current user (no root needed).
set -euo pipefail

cd "$(dirname "$0")/.."

PREFIX="${PREFIX:-$HOME/.local}"
APP_ID="io.github.miladkarandish.Duet"

# Quote one Exec= argument per the Desktop Entry spec (mirrors
# hands_off.rs::quote_exec_arg in the application).
quote_exec_arg() {
  local arg="$1"
  local escaped="${arg//%/%%}"
  local needs_quotes=0
  if [ -z "$escaped" ]; then
    needs_quotes=1
  else
    local i ch
    for ((i = 0; i < ${#escaped}; i++)); do
      ch="${escaped:i:1}"
      case "$ch" in
        [[:space:]]|'"'|"'"|'\'|'>'|'<'|'~'|'|'|'&'|';'|'$'|'*'|'?'|'#'|'('|')'|'`')
          needs_quotes=1
          break
          ;;
      esac
    done
  fi
  if [ "$needs_quotes" -eq 0 ]; then
    printf '%s' "$escaped"
    return
  fi
  printf '"'
  local i ch
  for ((i = 0; i < ${#escaped}; i++)); do
    ch="${escaped:i:1}"
    case "$ch" in
      '"'|'`'|'$'|'\') printf '\\%s' "$ch" ;;
      *) printf '%s' "$ch" ;;
    esac
  done
  printf '"'
}

echo "Building Duet (release)…"
cargo build --release

install -Dm755 target/release/duet "$PREFIX/bin/duet"
# Point the launcher at the installed binary explicitly: some desktop sessions
# do not include ~/.local/bin in the PATH they hand to applications. Keep the
# %f argument for "Open With Duet".
EXEC_LINE="Exec=$(quote_exec_arg "$PREFIX/bin/duet") %f"
install -d "$PREFIX/share/applications"
awk -v line="$EXEC_LINE" '{
  if ($0 ~ /^Exec=duet( |$)/) print line; else print
}' "data/$APP_ID.desktop" > "$PREFIX/share/applications/$APP_ID.desktop"
chmod 644 "$PREFIX/share/applications/$APP_ID.desktop"
install -Dm644 "data/$APP_ID.svg" "$PREFIX/share/icons/hicolor/scalable/apps/$APP_ID.svg"
install -Dm644 "data/$APP_ID.metainfo.xml" "$PREFIX/share/metainfo/$APP_ID.metainfo.xml"
install -Dm644 README.md "$PREFIX/share/doc/duet/README.md"
install -Dm644 PLAN.md "$PREFIX/share/doc/duet/PLAN.md"
install -Dm644 LICENSE "$PREFIX/share/doc/duet/LICENSE"

# If login autostart is already enabled, point it at this installed binary so
# upgrading from a dev build does not leave the old path in the autostart file.
AUTOSTART="${XDG_CONFIG_HOME:-$HOME/.config}/autostart/$APP_ID.desktop"
if [ -f "$AUTOSTART" ]; then
  AUTOSTART_EXEC="Exec=$(quote_exec_arg "$PREFIX/bin/duet") --background"
  tmp_autostart="$AUTOSTART.tmp"
  awk -v line="$AUTOSTART_EXEC" '{
    if ($0 ~ /^Exec=/) print line; else print
  }' "$AUTOSTART" > "$tmp_autostart"
  mv "$tmp_autostart" "$AUTOSTART"
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$PREFIX/share/applications" >/dev/null 2>&1 || true
fi
if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$PREFIX/share/applications/$APP_ID.desktop"
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo
echo "Installed:"
echo "  $PREFIX/bin/duet"
echo "  $PREFIX/share/applications/$APP_ID.desktop"
echo "  $PREFIX/share/doc/duet/"
echo
echo "If $PREFIX/bin is not in your PATH yet, add it or launch with the full path."
