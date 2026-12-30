#!/usr/bin/env bash
# Install or remove the StreamDeck Desktop Companion App for the current user.
#   ./scripts/install-desktop-app.sh [--no-build]
#   ./scripts/install-desktop-app.sh --uninstall
#
# Environment overrides (useful for staged/isolated testing):
#   STREAMDECK_BIN_DIR   Install directory for streamdeck-desktop (default: $HOME/.local/bin)
#   XDG_DATA_HOME        Base data directory for icon & .desktop file (default: $HOME/.local/share)
set -euo pipefail

NO_BUILD=0
UNINSTALL=0

usage() {
  echo "Usage: $0 [--no-build | --uninstall]" >&2
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build) NO_BUILD=1; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage; exit 2 ;;
  esac
done

if [[ "$NO_BUILD" -eq 1 && "$UNINSTALL" -eq 1 ]]; then
  echo "Error: --no-build and --uninstall cannot be used together." >&2
  exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
BIN_DIR="${STREAMDECK_BIN_DIR:-$HOME/.local/bin}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"

BIN_DEST="$BIN_DIR/streamdeck-desktop"
ICON_SRC="$ROOT_DIR/assets/streamdeck.svg"
ICON_DEST="$DATA_DIR/icons/hicolor/scalable/apps/streamdeck.svg"
DESKTOP_DIR="$DATA_DIR/applications"
DESKTOP_DEST="$DESKTOP_DIR/streamdeck.desktop"
ICON_THEME_DIR="$DATA_DIR/icons/hicolor"

refresh_caches() {
  if command -v update-desktop-database >/dev/null 2>&1 && [[ -d "$DESKTOP_DIR" ]]; then
    update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -d "$ICON_THEME_DIR" ]]; then
    gtk-update-icon-cache -f -t "$ICON_THEME_DIR" >/dev/null 2>&1 || true
  fi
}

if [[ "$UNINSTALL" -eq 1 ]]; then
  rm -f -- "$BIN_DEST" "$ICON_DEST" "$DESKTOP_DEST"
  refresh_caches
  echo "Removed StreamDeck Desktop App:"
  echo "  $BIN_DEST"
  echo "  $ICON_DEST"
  echo "  $DESKTOP_DEST"
  exit 0
fi

BIN_SRC="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/release/streamdeck-desktop"
if [[ "$NO_BUILD" -eq 0 ]]; then
  echo "Building streamdeck-desktop (release)..."
  (cd "$ROOT_DIR" && cargo build --release -p streamdeck-desktop)
fi

if [[ ! -x "$BIN_SRC" ]]; then
  echo "Error: built binary not found at $BIN_SRC" >&2
  exit 1
fi
if [[ ! -f "$ICON_SRC" ]]; then
  echo "Error: icon file not found at $ICON_SRC" >&2
  exit 1
fi

install -d -- "$BIN_DIR" "$DATA_DIR/icons/hicolor/scalable/apps" "$DESKTOP_DIR"
install -m 0755 -- "$BIN_SRC" "$BIN_DEST"
install -m 0644 -- "$ICON_SRC" "$ICON_DEST"

# Escape Exec path per freedesktop Desktop Entry Specification quoting rules.
escaped_bin="${BIN_DEST//\\/\\\\}"
escaped_bin="${escaped_bin//\"/\\\"}"
escaped_bin="${escaped_bin//\$/\\\$}"
escaped_bin="${escaped_bin//\`/\\\`}"
escaped_bin="${escaped_bin//%/%%}"

desktop_tmp="${DESKTOP_DEST}.tmp.$$"
trap 'rm -f -- "$desktop_tmp"' EXIT
cat > "$desktop_tmp" <<EOF
[Desktop Entry]
Type=Application
Name=StreamDeck
GenericName=Game Streaming Companion
Comment=Manage StreamDeck settings, pair Steam Decks and TVs, and monitor streams
Exec="$escaped_bin"
Icon=streamdeck
Terminal=false
Categories=Game;Network;Utility;
Keywords=steam;deck;stream;remote;play;
StartupWMClass=StreamDeck
EOF
chmod 0644 -- "$desktop_tmp"
mv -f -- "$desktop_tmp" "$DESKTOP_DEST"

refresh_caches

echo "Installed StreamDeck Desktop App:"
echo "  Binary : $BIN_DEST"
echo "  Icon   : $ICON_DEST"
echo "  Entry  : $DESKTOP_DEST"
