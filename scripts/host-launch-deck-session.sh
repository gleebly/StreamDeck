#!/usr/bin/env bash
# Optional helper: launches Steam Big Picture inside a native 1280x800@90Hz gamescope window
# (ideal if you want games rendered at exact Steam Deck OLED resolution/refresh on your host).
set -euo pipefail

exec gamescope \
  -W 1280 -H 800 \
  -w 1280 -h 800 \
  -r 90 \
  -e --force-windows-fullscreen \
  -- steam -tenfoot
