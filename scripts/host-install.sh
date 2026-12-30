# Sourced by the other scripts: where the PC's host runs from once installed.
#
# The login service runs this copy, not target/release: building StreamDeck must not change the host that the next
# login or reboot starts, because the Deck's client has to come from the same build. deploy-to-steamdeck.sh replaces
# the copy together with the Deck's client.

STREAMDECK_INSTALLED_HOST="$HOME/.local/lib/streamdeck/streamdeck-host"
STREAMDECK_HOST_LOG="${XDG_STATE_HOME:-$HOME/.local/state}/streamdeck/host.log"
STREAMDECK_OTA_CLIENT="${XDG_DATA_HOME:-$HOME/.local/share}/streamdeck/updates/streamdeck-client"

# stage_ota_client <built client>: atomically installs the client binary for LAN OTA distribution.
stage_ota_client() {
  local dst="$STREAMDECK_OTA_CLIENT"
  mkdir -p "$(dirname "$dst")"
  cp "$1" "$dst.new"
  chmod 755 "$dst.new"
  mv -f "$dst.new" "$dst"

  local search_dir cargo_toml="" version=""
  search_dir="$(cd "$(dirname "$1")" && pwd)"
  while [[ -n "$search_dir" ]]; do
    if [[ -r "$search_dir/Cargo.toml" ]]; then
      cargo_toml="$search_dir/Cargo.toml"
      break
    fi
    [[ "$search_dir" == "/" ]] && break
    search_dir="$(dirname "$search_dir")"
  done
  if [[ -n "$cargo_toml" ]]; then
    version="$(awk '
      /^\[workspace\.package\][[:space:]]*(#.*)?$/ { in_pkg = 1; next }
      /^\[/ { in_pkg = 0 }
      in_pkg && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]+"/ {
        sub(/^[^"]*"/, ""); sub(/".*$/, ""); print; exit
      }
    ' "$cargo_toml")"
  fi
  if [[ -n "$version" ]]; then
    printf '%s\n' "$version" > "${dst}.version.new"
    chmod 644 "${dst}.version.new"
    mv -f "${dst}.version.new" "${dst}.version"
  else
    rm -f "${dst}.version"
  fi
}

# install_host <built host>: replaces the installed copy in one step, so that a host starting meanwhile gets the old
# or the new one, never half of one. The running host keeps its own until it restarts.
install_host() {
  local dst="$STREAMDECK_INSTALLED_HOST"
  mkdir -p "$(dirname "$dst")"
  cp "$1" "$dst.new"
  chmod 755 "$dst.new"
  mv -f "$dst.new" "$dst"

  local sibling_client
  sibling_client="$(dirname "$1")/streamdeck-client"
  if [[ -x "$sibling_client" ]]; then
    stage_ota_client "$sibling_client"
  fi
}

# Whether a Deck is streaming now: the host writes a quality line every five seconds while it does.
someone_is_streaming() {
  local last
  last="$(grep -h "quality:" "$STREAMDECK_HOST_LOG" 2>/dev/null | tail -n 1 | sed -nE 's/^\[([0-9T:-]+)Z.*/\1/p')"
  [[ -n "$last" ]] && (( $(date +%s) - $(date -ud "$last" +%s) < 15 ))
}
