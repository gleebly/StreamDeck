#!/usr/bin/env bash
# Starts the StreamDeck host whenever you log in, without a terminal.
#   ./scripts/host-autostart.sh [host options]   set up and start now
#   ./scripts/host-autostart.sh --undo           stop and remove
# The service runs an installed copy of the host (see host-install.sh). The first run installs the current build;
# after that, deploy-to-steamdeck.sh installs a new one together with the Deck's client.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$root/scripts/host-install.sh"
unit="${STREAMDECK_UNIT:-streamdeck-host}.service"
file="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$unit"
built="${CARGO_TARGET_DIR:-$root/target}/release/streamdeck-host"
host="$STREAMDECK_INSTALLED_HOST"

if [[ "${1:-}" == "--undo" ]]; then
  systemctl --user disable --now "$unit" 2>/dev/null || true
  rm -f "$file"
  systemctl --user daemon-reload
  [[ -n "${STREAMDECK_UNIT:-}" ]] || rm -f "$host"
  echo "Removed. Start the host by hand with: $built"
  exit
fi

if [[ ! -x "$host" ]]; then
  [[ -x "$built" ]] || { echo "Not built yet: run cargo build --release first."; exit 1; }
  install_host "$built"
  echo "Installed the current build as $host."
elif ! cmp -s "$built" "$host"; then
  echo "Keeping the host installed on $(date -r "$host" '+%F %R'): the Deck's client must come from the same build."
  echo "./scripts/deploy-to-steamdeck.sh installs a new build on both."
fi
if someone_is_streaming; then
  echo "Someone is streaming right now; run this again when they are done."
  exit 1
fi
systemctl --user stop "$unit" 2>/dev/null || true
if [[ -z "${STREAMDECK_UNIT:-}" ]] && pgrep -x streamdeck-host >/dev/null; then
  echo "The host is already running, probably in a terminal. Close it there, then run this again."
  exit 1
fi

systemd_escape() {
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  s="${s//%/%%}"
  printf '"%s"' "$s"
}

exec_start="$(systemd_escape "$host")"
for arg in "$@"; do
  exec_start+=" $(systemd_escape "$arg")"
done

mkdir -p "$(dirname "$file")"
cat > "$file" <<UNIT
[Unit]
Description=StreamDeck host
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=$exec_start
Restart=on-failure
RestartSec=2

[Install]
WantedBy=graphical-session.target
UNIT
systemctl --user daemon-reload
systemctl --user enable --quiet --now "$unit"
sleep 3
if systemctl --user is-active --quiet "$unit"; then
  echo "The host is running, and will start by itself when you log in."
  echo "Stop it for now: systemctl --user stop ${unit%.service}"
else
  echo "The host did not stay up:"
  journalctl --user -u "$unit" -n 5 --no-pager -o cat
  exit 1
fi
