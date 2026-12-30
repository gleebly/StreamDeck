#!/usr/bin/env bash
# Deploy StreamDeck client + self-contained Zen-2-safe hardware VA-API bundle to your Steam Deck OLED.
# Usage:
#   ./scripts/deploy-to-steamdeck.sh deck@steamdeck [--codec hevc10|hevc|av1|h264] [--native] [--pair-on-deck]
#   --native       streams at panel size instead of 1080p: slightly cheaper to decode, visibly softer.
#   --pair-on-deck installs without copying a shared PSK or host IP; pair directly from the Deck using a 6-digit PIN.
set -euo pipefail

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <deck@host> [--lan-ip <IP>] [--remote-ip <IP>] [--ipv6 <IPv6>] [--codec hevc10|hevc|av1|h264] [--native] [--pair-on-deck]"
  exit 1
fi

DECK_SSH="$1"
shift

LAN_IP=""
REMOTE_IP=""
REMOTE_V6=""
IPV6_IP=""
CODEC="hevc10"
WIDTH=1920
HEIGHT=1080
PAIR_ON_DECK=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --lan-ip) LAN_IP="${2:?--lan-ip requires a value}"; shift 2 ;;
    --remote-ip) REMOTE_IP="${2:?--remote-ip requires a value}"; shift 2 ;;
    --ipv6) IPV6_IP="${2:?--ipv6 requires a value}"; shift 2 ;;
    --codec) CODEC="${2:?--codec requires a value}"; shift 2 ;;
    --native) WIDTH=1280; HEIGHT=800; shift ;;
    --pair-on-deck) PAIR_ON_DECK=1; shift ;;
    --supersample) shift ;; # the default now
    *) echo "Unknown arg: $1"; exit 1 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
RELEASE_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/release"
BIN="$RELEASE_DIR/streamdeck-client"
PSK_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/streamdeck/psk"
source "$SCRIPT_DIR/host-install.sh"

echo "Building the client and the host (instant if nothing changed)..."
(cd "$ROOT_DIR" && cargo build --release -p streamdeck-client -p streamdeck-host)

CODEC_QUOTED="$(printf '%q' "$CODEC")"
HOST_FLAGS=""
PSK_QUOTED=""

if [[ "$PAIR_ON_DECK" -eq 0 ]]; then
  if [[ ! -f "$PSK_FILE" ]]; then
    echo "Generating pairing key at $PSK_FILE..."
    (
      umask 077
      mkdir -p -m 700 "$(dirname "$PSK_FILE")"
      tmp_psk="$(mktemp "${PSK_FILE}.tmp.XXXXXX")"
      trap 'rm -f "$tmp_psk"' EXIT
      head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$tmp_psk"
      printf '\n' >> "$tmp_psk"
      chmod 600 "$tmp_psk"
      mv -f "$tmp_psk" "$PSK_FILE"
      trap - EXIT
    )
  fi
  PSK="$(tr -d ' \r\n' < "$PSK_FILE")"

  # Auto-detect ALL host paths (LAN + Global IPv6 + Tailscale IPv4 & IPv6 + ZeroTier IPv4 & IPv6)
  # Note: Even if your ISP rotates your IPv6/IPv4 later, pinging Tailscale or ZeroTier discovers your host's
  # fresh live direct endpoints automatically inside the Pong reply!
  if [[ -z "$LAN_IP" ]]; then
    LAN_IP="$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="src") print $(i+1)}' | head -n1 || true)"
  fi
  if [[ -z "$REMOTE_IP" ]] && command -v tailscale >/dev/null 2>&1; then
    REMOTE_IP="$(tailscale ip -4 2>/dev/null | head -n1 || true)"
    REMOTE_V6="$(tailscale ip -6 2>/dev/null | head -n1 || true)"
  fi
  if [[ -z "$IPV6_IP" ]]; then
    IPV6_IP="$(ip -6 addr show scope global -deprecated -tentative 2>/dev/null | awk '/inet6/ && $2 !~ /^f[cd][0-9a-f][0-9a-f]:/ {sub(/\/.*/, "", $2); print $2; exit}' || true)"
  fi
  ZT_V4="$(ip -4 -o addr show scope global 2>/dev/null | awk '$2 ~ /^zt/ {sub(/\/.*/, "", $4); print $4}' || true)"
  ZT_V6="$(ip -6 -o addr show scope global 2>/dev/null | awk '$2 ~ /^zt/ && $4 !~ /^fe80:/ {sub(/\/.*/, "", $4); print $4}' || true)"

  [[ -n "$LAN_IP" ]] && HOST_FLAGS+=" --host $(printf '%q' "$LAN_IP")"
  [[ -n "$IPV6_IP" ]] && HOST_FLAGS+=" --host $(printf '%q' "[$IPV6_IP]:47998")"
  [[ -n "$REMOTE_IP" ]] && HOST_FLAGS+=" --host $(printf '%q' "$REMOTE_IP")"
  [[ -n "$REMOTE_V6" ]] && HOST_FLAGS+=" --host $(printf '%q' "[$REMOTE_V6]:47998")"
  for zt_ip in $ZT_V4; do
    HOST_FLAGS+=" --host $(printf '%q' "$zt_ip")"
  done
  for zt_v6 in $ZT_V6; do
    HOST_FLAGS+=" --host $(printf '%q' "[$zt_v6]:47998")"
  done
  [[ -n "$HOST_FLAGS" ]] || { echo "Error: could not detect any host IP (pass --lan-ip / --remote-ip / --ipv6)."; exit 1; }
  PSK_QUOTED="$(printf '%q' "$PSK")"
fi

echo "Staging Zen-2-safe SteamOS bundle (client + complete isolated GStreamer 1.28 VA-API plugins)..."
STAGE="$(mktemp -d "${TMPDIR:-/tmp}/streamdeck-bundle.XXXXXX")"
CTL="$STAGE/ssh.sock"
SSH_OPTS=(-o ControlMaster=auto -o "ControlPath=$CTL" -o ControlPersist=30)
trap 'ssh -o "ControlPath=$CTL" -O exit -- "$DECK_SSH" 2>/dev/null || true; rm -rf "$STAGE"' EXIT

mkdir -p "$STAGE/lib" "$STAGE/gst-plugins"
cp "$BIN" "$STAGE/streamdeck-client"

# Include ALL 11 GStreamer 1.28 libs required by libgstva.so & libgstvideoparsersbad.so
# (including libgstpbutils/audio/tag — all verified 0 AVX-512 instructions!).
# Strictly EXCLUDE liborc & libopus (CachyOS znver4 AVX-512 builds!) so SteamOS uses its native Zen 2 copies!
for lib in \
  libgstreamer-1.0.so.0 \
  libgstbase-1.0.so.0 \
  libgstvideo-1.0.so.0 \
  libgstapp-1.0.so.0 \
  libgstallocators-1.0.so.0 \
  libgstcodecparsers-1.0.so.0 \
  libgstcodecs-1.0.so.0 \
  libgstva-1.0.so.0 \
  libgstpbutils-1.0.so.0 \
  libgstaudio-1.0.so.0 \
  libgsttag-1.0.so.0; do
  if [[ -f "/usr/lib/$lib" ]]; then
    cp -L "/usr/lib/$lib" "$STAGE/lib/"
  fi
done

for plug in \
  libgstcoreelements.so \
  libgstapp.so \
  libgstvideoparsersbad.so \
  libgstvideoconvertscale.so \
  libgstva.so; do
  if [[ -f "/usr/lib/gstreamer-1.0/$plug" ]]; then
    cp -L "/usr/lib/gstreamer-1.0/$plug" "$STAGE/gst-plugins/"
  fi
done

if [[ "$PAIR_ON_DECK" -eq 1 ]]; then
  cat > "$STAGE/launch-streamdeck.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
APP_DIR="\$HOME/Applications/streamdeck"
LOG="\$APP_DIR/client.log"
# Keep the recent past, not everything
if [[ -f "\$LOG" && \$(stat -c %s "\$LOG") -gt 4000000 ]]; then tail -c 1000000 "\$LOG" > "\$LOG.tmp" && mv "\$LOG.tmp" "\$LOG"; fi
echo "=== StreamDeck launch (pair-on-deck) \$(date -u +%FT%TZ) ===" >> "\$LOG"

# Keep Steam's old Scout runtime out of the way and isolate GStreamer 1.28 plugins completely
# (audio uses native SDL2 + SteamOS's Zen 2 libopus.so.0 directly!)
unset LD_PRELOAD SDL_VIDEODRIVER
export LD_LIBRARY_PATH="\$APP_DIR/lib"
export GST_PLUGIN_SYSTEM_PATH=""
export GST_PLUGIN_PATH="\$APP_DIR/gst-plugins"
export GST_REGISTRY_1_0="\$APP_DIR/gst-registry.bin"
export RUST_LOG="\${RUST_LOG:-info}"

# Omit --host/--psk so the client opens the LAN discovery & 6-digit PIN pairing screen (hosts.json persists pairs).
exec "\$APP_DIR/streamdeck-client" --codec $CODEC_QUOTED --width $WIDTH --height $HEIGHT --fps 90 --fullscreen >> "\$LOG" 2>&1
EOF
else
  cat > "$STAGE/launch-streamdeck.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
APP_DIR="\$HOME/Applications/streamdeck"
LOG="\$APP_DIR/client.log"
# Keep the recent past, not everything
if [[ -f "\$LOG" && \$(stat -c %s "\$LOG") -gt 4000000 ]]; then tail -c 1000000 "\$LOG" > "\$LOG.tmp" && mv "\$LOG.tmp" "\$LOG"; fi
echo "=== StreamDeck launch \$(date -u +%FT%TZ) ===" >> "\$LOG"

# Keep Steam's old Scout runtime out of the way and isolate GStreamer 1.28 plugins completely
# (audio uses native SDL2 + SteamOS's Zen 2 libopus.so.0 directly!)
unset LD_PRELOAD SDL_VIDEODRIVER
export LD_LIBRARY_PATH="\$APP_DIR/lib"
export GST_PLUGIN_SYSTEM_PATH=""
export GST_PLUGIN_PATH="\$APP_DIR/gst-plugins"
export GST_REGISTRY_1_0="\$APP_DIR/gst-registry.bin"
export RUST_LOG="\${RUST_LOG:-info}"

# Omit --max-bitrate so the client's saved cap in ~/.config/streamdeck/client.conf persists (default 65 Mbps).
exec "\$APP_DIR/streamdeck-client" \\
  $HOST_FLAGS \\
  --psk $PSK_QUOTED \\
  --codec $CODEC_QUOTED \\
  --width $WIDTH --height $HEIGHT --fps 90 \\
  --fullscreen >> "\$LOG" 2>&1
EOF
fi
chmod +x "$STAGE/streamdeck-client"
chmod 700 "$STAGE/launch-streamdeck.sh"

echo "Deploying StreamDeck bundle ($(du -sh "$STAGE" | awk '{print $1}')) to $DECK_SSH (${WIDTH}x${HEIGHT}@90Hz ${CODEC^^})..."
if [[ "$PAIR_ON_DECK" -eq 1 ]]; then
  echo "  Mode: pair-on-deck (no shared PSK copied; pair with a 6-digit PIN from the StreamDeck Desktop App)"
else
  echo "  Endpoints to race:$HOST_FLAGS"
fi

ssh "${SSH_OPTS[@]}" -- "$DECK_SSH" "mkdir -p ~/Applications/streamdeck && rm -rf ~/Applications/streamdeck/lib ~/Applications/streamdeck/gst-plugins ~/Applications/streamdeck/gst-registry.bin"
tar -C "$STAGE" -cf - . | ssh "${SSH_OPTS[@]}" -- "$DECK_SSH" "tar -C ~/Applications/streamdeck -xf -"

# The PC's host from the same build. Only now, with the Deck's client in place: a host that is newer than the Deck
# can lock it out.
install_host "$RELEASE_DIR/streamdeck-host"
echo ""
if ! systemctl --user is-active --quiet streamdeck-host 2>/dev/null; then
  echo "Installed the matching host as $STREAMDECK_INSTALLED_HOST. If a host runs in a terminal, restart it."
elif ! systemctl --user cat streamdeck-host 2>/dev/null | grep -q "^ExecStart=\"$STREAMDECK_INSTALLED_HOST\""; then
  echo "The PC's login service still runs target/release: run ./scripts/host-autostart.sh once."
elif someone_is_streaming; then
  echo "Someone is streaming, so the PC keeps its host for now. When they are done:"
  echo "  systemctl --user restart streamdeck-host"
else
  systemctl --user restart streamdeck-host
  echo "Restarted the PC's host on the same build."
fi

echo ""
echo "Verifying isolated hardware VA-API decoders, symbols, native libopus & Wi-Fi power save on Steam Deck..."
ssh "${SSH_OPTS[@]}" -- "$DECK_SSH" '
  APP="$HOME/Applications/streamdeck"
  echo "--- Missing shared libs check ---"
  LD_LIBRARY_PATH="$APP/lib" ldd "$APP/gst-plugins/"*.so "$APP/streamdeck-client" 2>/dev/null | grep "not found" || echo "  ALL shared libraries resolved cleanly!"
  echo "--- Hardware VA-API plugins ---"
  LD_LIBRARY_PATH="$APP/lib" GST_PLUGIN_SYSTEM_PATH="" GST_PLUGIN_PATH="$APP/gst-plugins" GST_REGISTRY_1_0="$APP/gst-registry.bin" \
    gst-inspect-1.0 2>/dev/null | grep -E "vaav1dec|vah265dec|vah264dec|vapostproc|av1parse|h265parse" || echo "  WARNING: gst-inspect-1.0 missing or VA-API plugins did not register!"
  ls -la /usr/lib/libopus.so.0 2>/dev/null || echo "  (Note: /usr/lib/libopus.so.0 not found)"
  echo "--- Steam Deck Wi-Fi Power Management ---"
  PS="$(iw dev wlan0 get power_save 2>/dev/null || true)"
  if echo "$PS" | grep -qi "on"; then
    echo "  WARNING: Steam Deck Wi-Fi Power Save is ON ($PS)!"
    echo "  -> On Steam Deck: Settings -> Developer -> Turn OFF \"Enable WiFi Power Management\" to eliminate 20-80ms Wi-Fi lag spikes!"
  elif [[ -n "$PS" ]]; then
    echo "  OK: $PS (lowest Wi-Fi latency!)"
  fi
' || true

echo ""
if [[ "$PAIR_ON_DECK" -eq 1 ]]; then
  echo "Deployed StreamDeck (pair-on-deck mode)!"
  echo "  Next step: Open StreamDeck on your Steam Deck, pick your PC, and enter the 6-digit PIN"
  echo "  shown in the StreamDeck Desktop App on your PC (or in the desktop notification)."
else
  echo "Deployed StreamDeck! Controls in Gaming Mode:"
fi
echo "  Launcher            : D-Pad/Stick:Browse | A:Launch | Y:Quality | LB/RB:Filter | X:Refresh | Menu:Settings | View:Switch PC"
echo "  Back to Launcher    : hold LB + RB + A (in-stream)"
echo "  Cycle HUD           : LB + RB + View (Compact -> Detailed -> Off)"
echo "  Live Max Bitrate    : LB + RB + D-Pad Up / Down (5 / 10 / 15 / 25 / 40 / 65 / 85 / 100 / 120 Mbps)"
echo "  Frame Pacing Mode   : LB + RB + B (Ultra Low-Lag -> Adaptive Smooth -> VSync)"
echo "  Force Clean Refresh : LB + RB + Y"
echo "  Reconnect / Re-race : hold LB + RB + X"
echo "  Shortcuts Guide     : LB + RB + Menu (Start)"
echo "  Quit Cleanly        : hold LB + RB + Menu + View"
echo "  HUD, bitrate and pacing choices are remembered."
echo ""
echo "If both hitch for a few seconds every five minutes, see scripts/wifi-no-scan.sh"
