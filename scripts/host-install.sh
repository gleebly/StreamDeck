# Sourced by the other scripts: where the PC's host runs from once installed.
#
# The login service runs this copy, not target/release: building StreamDeck must not change the host that the next
# login or reboot starts, because the Deck's client has to come from the same build. deploy-to-steamdeck.sh replaces
# the copy together with the Deck's client.

STREAMDECK_INSTALLED_HOST="$HOME/.local/lib/streamdeck/streamdeck-host"
STREAMDECK_HOST_LOG="${XDG_STATE_HOME:-$HOME/.local/state}/streamdeck/host.log"

# install_host <built host>: replaces the installed copy in one step, so that a host starting meanwhile gets the old
# or the new one, never half of one. The running host keeps its own until it restarts.
install_host() {
  local dst="$STREAMDECK_INSTALLED_HOST"
  mkdir -p "$(dirname "$dst")"
  cp "$1" "$dst.new"
  chmod 755 "$dst.new"
  mv -f "$dst.new" "$dst"
}

# Whether a Deck is streaming now: the host writes a quality line every five seconds while it does.
someone_is_streaming() {
  local last
  last="$(grep -h "quality:" "$STREAMDECK_HOST_LOG" 2>/dev/null | tail -n 1 | sed -nE 's/^\[([0-9T:-]+)Z.*/\1/p')"
  [[ -n "$last" ]] && (( $(date +%s) - $(date -ud "$last" +%s) < 15 ))
}
