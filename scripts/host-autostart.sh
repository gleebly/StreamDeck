#!/usr/bin/env bash
# Starts the DeckStream host whenever you log in, without a terminal.
#   ./scripts/host-autostart.sh [host options]   set up and start now
#   ./scripts/host-autostart.sh --undo           stop and remove
set -euo pipefail

unit="${DECKSTREAM_UNIT:-deckstream-host}.service"
file="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$unit"
host="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/target/release/deckstream-host"

if [[ "${1:-}" == "--undo" ]]; then
  systemctl --user disable --now "$unit" 2>/dev/null || true
  rm -f "$file"
  systemctl --user daemon-reload
  echo "Removed. Start the host by hand with: $host"
  exit
fi

[[ -x "$host" ]] || { echo "Not built yet: run cargo build --release first."; exit 1; }
systemctl --user stop "$unit" 2>/dev/null || true
if [[ -z "${DECKSTREAM_UNIT:-}" ]] && pgrep -x deckstream-host >/dev/null; then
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
Description=DeckStream host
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
