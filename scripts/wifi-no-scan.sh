#!/usr/bin/env bash
# Stops the Wi-Fi scans that freeze a stream for about five seconds every five minutes.
#
# When a network name is seen on several radios (2.4/5/6 GHz of one router count), NetworkManager has the Wi-Fi driver
# look for a better one every 300 s, and the radio leaves the channel to do so. A profile pinned to one radio (BSSID)
# is never scanned for. This adds such a profile next to the existing one, which stays untouched as the fallback for
# when that radio is out of reach.
#
#   wifi-no-scan.sh                 pin to the radio in use now (Wi-Fi drops for a few seconds)
#   wifi-no-scan.sh --bssid <MAC>   pin to a particular one. A stronger signal is not always better: if PC and Deck are
#                                   both on Wi-Fi, different bands beat sharing one, because they do not take turns.
#   wifi-no-scan.sh --status        show the radios and what is in use
#   wifi-no-scan.sh --undo          back to how it was
#
# Run it on the PC if that is on Wi-Fi, and on the Steam Deck (there with sudo). Undone automatically on failure.
set -euo pipefail
export LC_ALL=C

SUFFIX=" (StreamDeck)"
OLD_SUFFIX=" (DeckStream)" # from before the app was renamed
IFACE="$(nmcli -t -f DEVICE,TYPE,STATE dev | awk -F: '$2=="wifi" && $3 ~ /^connected/ {print $1; exit}')"
[[ -n "$IFACE" ]] || { echo "This machine is not on Wi-Fi; nothing to do."; exit 0; }
ACTIVE="$(nmcli -g GENERAL.CONNECTION dev show "$IFACE")"
BASE="${ACTIVE%"$SUFFIX"}"
BASE="${BASE%"$OLD_SUFFIX"}"
PINNED="$BASE$SUFFIX"
OLD_PINNED="$BASE$OLD_SUFFIX"
BASE_UUID="$(nmcli -t -f NAME,UUID connection show | awk -F: -v name="$BASE" '$1==name {print $2; exit}')"
BASE_REF="${BASE_UUID:-$BASE}"
SSID="$(nmcli -g 802-11-wireless.ssid connection show "$BASE_REF" | head -n1)"

radios() { # signal freq bssid, strongest first
  nmcli -t -e no -f SIGNAL,FREQ,BSSID,SSID dev wifi list ifname "$IFACE" --rescan no |
    SSID="$SSID" awk '{
      split($0, f, ":");
      if (length(f[3]) != 2 || length(f[8]) != 2) next;
      bssid = f[3]":"f[4]":"f[5]":"f[6]":"f[7]":"f[8];
      prefix_len = length(f[1]) + 1 + length(f[2]) + 1 + length(bssid) + 1;
      name = substr($0, prefix_len + 1);
      if (name == ENVIRON["SSID"]) { sub(" MHz", "", f[2]); print f[1], f[2], bssid }
    }' |
    sort -rn
}
address() { ip -4 -br addr show "$IFACE" | awk '{print $3}'; }
gateway_answers() {
  local gw
  for _ in 1 2 3 4 5 6 7 8; do
    gw="$(ip route show default dev "$IFACE" | awk '{print $3; exit}')"
    [[ -n "$gw" ]] && ping -c 1 -W 1 "$gw" >/dev/null 2>&1 && return 0
    sleep 1
  done
  return 1
}
undo() {
  nmcli -w 30 connection up "$BASE_REF" ifname "$IFACE" >/dev/null || true
  nmcli connection delete "$PINNED" >/dev/null 2>&1 || true
  nmcli connection delete "$OLD_PINNED" >/dev/null 2>&1 || true
}

BSSID=""
case "${1:-}" in
  --status) echo "In use: $ACTIVE"; iw dev "$IFACE" link | grep -E "Connected|freq|signal" || true; echo "signal freq radio"; radios; exit 0 ;;
  --undo) undo; echo "Back on \"$BASE\"."; exit 0 ;;
  --bssid) BSSID="${2:?--bssid needs an address}" ;;
  "") ;;
  *) echo "Unknown option $1"; exit 1 ;;
esac

if [[ -z "$BSSID" ]]; then
  BSSID="$(iw dev "$IFACE" link | awk '/^Connected to/ {print toupper($3)}')"
fi
[[ "$BSSID" =~ ^([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}$ ]] || { echo "Invalid or unknown BSSID: ${BSSID:-none}"; exit 1; }

BEFORE="$(address)"
PRIORITY="$(nmcli -g connection.autoconnect-priority connection show "$BASE_REF" | head -n1)"
[[ "$PRIORITY" =~ ^-?[0-9]+$ ]] || PRIORITY=0
nmcli connection show "$PINNED" >/dev/null 2>&1 ||
  nmcli connection modify "$OLD_PINNED" connection.id "$PINNED" 2>/dev/null ||
  nmcli connection clone "$BASE_REF" "$PINNED" >/dev/null
# The same hardware address keeps the same IP address.
if ! nmcli connection modify "$PINNED" 802-11-wireless.bssid "$BSSID" 802-11-wireless.band "" \
  802-11-wireless.cloned-mac-address "$(cat "/sys/class/net/$IFACE/address")" \
  connection.autoconnect yes connection.autoconnect-priority "$((PRIORITY + 10))"; then
  undo
  exit 1
fi

if nmcli -w 30 connection up "$PINNED" ifname "$IFACE" >/dev/null && gateway_answers; then
  echo "Pinned \"$SSID\" to $BSSID. Address $BEFORE -> $(address)"
  iw dev "$IFACE" link | grep -E "freq|signal" || true
else
  echo "That radio did not work out; going back."
  undo
  exit 1
fi
