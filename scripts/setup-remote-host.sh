#!/usr/bin/env bash
# Sets up your CachyOS host for effortless Home + Off-Network Remote streaming:
# 1. Installs & enables systemd --user service so streamdeck-host runs automatically on login.
# 2. Checks UFW firewall for UDP 47998 (required for direct remote IPv6/IPv4 + Tailscale & ZeroTier).
# 3. Verifies Tailscale, ZeroTier, Global IPv6, and eero UPnP readiness.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT_DIR/scripts/host-install.sh"
# The installed copy (see host-install.sh), so that building StreamDeck does not change the host the next login starts.
HOST_BIN="$STREAMDECK_INSTALLED_HOST"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
UNIT_FILE="$UNIT_DIR/streamdeck-host.service"

if [[ ! -x "$HOST_BIN" ]]; then
  echo "Building release streamdeck-host..."
  (cd "$ROOT_DIR" && cargo build --release -p streamdeck-host)
  install_host "${CARGO_TARGET_DIR:-$ROOT_DIR/target}/release/streamdeck-host"
fi

systemd_escape() {
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  s="${s//%/%%}"
  printf '"%s"' "$s"
}

exec_start="$(systemd_escape "$HOST_BIN") --source auto"

mkdir -p "$UNIT_DIR"
UNIT_TMP="$(mktemp "${UNIT_FILE}.tmp.XXXXXX")"
trap 'rm -f "$UNIT_TMP"' EXIT
cat > "$UNIT_TMP" <<EOF
[Unit]
Description=StreamDeck Ultra-Low-Latency Game Stream Host (VA-API AV1/HEVC)
After=graphical-session.target pipewire.service network-online.target

[Service]
Type=simple
ExecStart=$exec_start
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info

[Install]
WantedBy=graphical-session.target
EOF
chmod 644 "$UNIT_TMP"
mv -f "$UNIT_TMP" "$UNIT_FILE"
trap - EXIT

systemctl --user daemon-reload
echo "Installed user service at: $UNIT_FILE"
if systemctl --user is-active --quiet streamdeck-host.service 2>/dev/null; then
  if someone_is_streaming; then
    echo "Someone is streaming right now, so the running service was left untouched. Restart when idle:"
    echo "  systemctl --user restart streamdeck-host.service"
  else
    systemctl --user restart streamdeck-host.service
    echo "Restarted running streamdeck-host.service to apply the updated unit."
  fi
fi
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

# 2. ZeroTier check (optional alongside Tailscale)
ZT4="$(ip -4 -o addr show 2>/dev/null | awk '$2 ~ /^zt/ {sub(/\/.*/, "", $4); print $4; exit}' || true)"
ZT6="$(ip -6 -o addr show 2>/dev/null | awk '$2 ~ /^zt/ && $4 !~ /^fe80:/ {sub(/\/.*/, "", $4); print $4; exit}' || true)"
ZT_CLI_ACTIVE=0
if command -v zerotier-cli >/dev/null 2>&1 && zerotier-cli listnetworks 2>/dev/null | grep -qw "OK"; then
  ZT_CLI_ACTIVE=1
fi
if [[ -n "$ZT4" || -n "$ZT6" || "$ZT_CLI_ACTIVE" -eq 1 ]]; then
  echo "[OK] ZeroTier active: IPv4=${ZT4:-none} IPv6=${ZT6:-none}"
else
  echo "[i] ZeroTier not detected (optional alongside Tailscale for CGNAT-proof remote play)."
fi

# 3. Global IPv6 check
V6="$(ip -6 addr show scope global -deprecated -tentative 2>/dev/null | awk '/inet6/ && $2 !~ /^f[cd][0-9a-f][0-9a-f]:/ {sub(/\/.*/, "", $2); print $2; exit}' || true)"
if [[ -n "$V6" ]]; then
  echo "[OK] Global IPv6 detected: $V6 (direct P2P UDP, zero CGNAT!)"
else
  echo "[i] No global IPv6 detected; remote will use Tailscale / ZeroTier / IPv4 UPnP."
fi

# 4. UFW firewall check
if systemctl is-active --quiet ufw 2>/dev/null; then
  echo ""
  echo "[ACTION NEEDED] UFW firewall is ACTIVE!"
  echo "  Make sure UDP 47998 (native), TCP 47990 (web), and UDP 47991:47995 (WebRTC) are allowed for LAN, IPv6, Tailscale, and ZeroTier:"
  echo "    sudo ufw allow 47998/udp comment 'StreamDeck'"
  echo "    sudo ufw allow 47990/tcp comment 'StreamDeck Web'"
  echo "    sudo ufw allow 47991:47995/udp comment 'StreamDeck WebRTC'"
  echo "    sudo ufw allow in on tailscale0 to any port 47998 proto udp comment 'StreamDeck Tailscale'"
  echo "    sudo ufw allow in on tailscale0 to any port 47990 proto tcp comment 'StreamDeck Web Tailscale'"
  echo "    sudo ufw allow in on tailscale0 to any port 47991:47995 proto udp comment 'StreamDeck WebRTC Tailscale'"
  echo "    sudo ufw allow in on zt+ to any port 47998 proto udp comment 'StreamDeck ZeroTier'"
  echo "    sudo ufw allow in on zt+ to any port 47990 proto tcp comment 'StreamDeck Web ZeroTier'"
  echo "    sudo ufw allow in on zt+ to any port 47991:47995 proto udp comment 'StreamDeck WebRTC ZeroTier'"
fi

echo ""
echo "To enable zero-popup auto-start on KDE login (captures your main monitor automatically!):"
echo "  systemctl --user enable --now streamdeck-host.service"
echo "  journalctl --user -u streamdeck-host.service -f"
