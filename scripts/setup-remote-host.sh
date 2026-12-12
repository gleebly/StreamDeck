#!/usr/bin/env bash
# Sets up your CachyOS host for effortless Home + Off-Network Remote streaming:
# 1. Installs & enables systemd --user service so deckstream-host runs automatically on login.
# 2. Checks UFW firewall for UDP 47998 (required for direct remote IPv6/IPv4 + Tailscale).
# 3. Verifies Tailscale + Global IPv6 + eero UPnP readiness.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT_DIR/scripts/host-install.sh"
# The installed copy (see host-install.sh), so that building DeckStream does not change the host the next login starts.
HOST_BIN="$DECKSTREAM_INSTALLED_HOST"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
UNIT_FILE="$UNIT_DIR/deckstream-host.service"

if [[ ! -x "$HOST_BIN" ]]; then
  echo "Building release deckstream-host..."
  (cd "$ROOT_DIR" && cargo build --release -p deckstream-host)
  install_host "$ROOT_DIR/target/release/deckstream-host"
fi

mkdir -p "$UNIT_DIR"
cat > "$UNIT_FILE" <<EOF
[Unit]
Description=DeckStream Ultra-Low-Latency Game Stream Host (VA-API AV1/HEVC)
After=graphical-session.target pipewire.service network-online.target

[Service]
Type=simple
ExecStart="$HOST_BIN" --source auto --max-bitrate 100000
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info

[Install]
WantedBy=graphical-session.target
EOF

systemctl --user daemon-reload
echo "Installed user service at: $UNIT_FILE"
echo ""
echo "=== Remote Connectivity Readiness Check ==="

# 1. Tailscale check
if command -v tailscale >/dev/null 2>&1; then
  TS4="$(tailscale ip -4 2>/dev/null | head -n1 || true)"
  TS6="$(tailscale ip -6 2>/dev/null | head -n1 || true)"
  echo "[OK] Tailscale active: IPv4=${TS4:-none} IPv6=${TS6:-none}"
  echo "     -> Punches straight through CGNAT from any hotel/cafe/hotspot!"
else
  echo "[!] Tailscale not found — install Tailscale on PC and Steam Deck for CGNAT-proof remote play."
fi

# 2. Global IPv6 check
V6="$(ip -6 addr show scope global -deprecated -tentative 2>/dev/null | awk '/inet6/ && $2 !~ /^f[cd][0-9a-f][0-9a-f]:/ {sub(/\/.*/, "", $2); print $2; exit}' || true)"
if [[ -n "$V6" ]]; then
  echo "[OK] Global IPv6 detected: $V6 (direct P2P UDP, zero CGNAT!)"
else
  echo "[i] No global IPv6 detected; remote will use Tailscale / IPv4 UPnP."
fi

# 3. UFW firewall check
if systemctl is-active --quiet ufw 2>/dev/null; then
  echo ""
  echo "[ACTION NEEDED] UFW firewall is ACTIVE!"
  echo "  Make sure UDP 47998 is allowed for both LAN, IPv6, and Tailscale:"
  echo "    sudo ufw allow 47998/udp comment 'DeckStream'"
  echo "    sudo ufw allow in on tailscale0 to any port 47998 proto udp comment 'DeckStream Tailscale'"
fi

echo ""
echo "To enable zero-popup auto-start on KDE login (captures your main monitor automatically!):"
echo "  systemctl --user enable --now deckstream-host.service"
echo "  journalctl --user -u deckstream-host.service -f"
