#!/usr/bin/env bash
# Checks stream-report.sh against scripts/testdata/host-sample.log: real lines from 2026-12-18 (a Deck and a browser
# streaming, the Wi-Fi stalling from about 15:27 on) plus hand-made ones in the newer browser format and with fields
# missing. Prints the failed checks; exits non-zero if there are any.
set -uo pipefail
export LC_ALL=C

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
report="$here/stream-report.sh"
sample="$here/testdata/host-sample.log"
failures=0

# expect <description> <extended regex> <output>: one line of the output matches.
expect() {
  if grep -qE -- "$2" <<<"$3"; then echo "ok    $1"; else echo "FAIL  $1: no line matches /$2/"; failures=$((failures + 1)); fi
}
refuse() {
  if grep -qE -- "$2" <<<"$3"; then echo "FAIL  $1: a line matches /$2/"; failures=$((failures + 1)); else echo "ok    $1"; fi
}

out="$("$report" --since 15:20 --until 15:45 "$sample")" || { echo "FAIL  the report exited with $?"; exit 1; }
expect "range in the title" '^StreamDeck host log, 2026-12-18 15:20 to 15:45 UTC, buckets of 5 min$' "$out"
# Before the stall: queue a few ms, nothing held back.
expect "deck before the stall" '^15:20 deck +5 +47 +65 +61 +59 +5 +0/1 +20 +0/0$' "$out"
expect "old browser format" '^ +web +5 +16\.6 +49 +1 +1520 +46 +0\.0$' "$out"
# During it: queue around 50 ms, frames held back, the low rate down to 9M.
expect "deck during the stall" '^15:30 deck +5 +47 +59 +57 +9 +51 +40/46 +19 +40/49$' "$out"
# A Deck line without its "longest wait" part, a browser line without rtt and one without the browser's report.
expect "missing deck fields" '^15:35 deck +2 +51 +61 +42 +9 +32 +5/7 +18 +20/20$' "$out"
expect "newer browser format" '^ +web +3 +17\.2 +59 +1 +10 +32 +3\.5 +18\.0 +5$' "$out"
refuse "no empty bucket rows" '^15:(25|40) ' "$out"
expect "reconnects fold into one line" '^15:33:00  web   Browser stream 2 for 192\.168\.4\.26  \(x4 until 15:33:08\)$' "$out"
expect "ends fold too" 'Browser stream 2 ends: replaced or host stopping  \(x3 until 15:33:07\)$' "$out"
expect "host restart" '^15:39:23  host  host started$' "$out"
expect "deck session" '^15:39:29  deck  Authenticated client 192\.168\.4\.36: 1920x1080@90Hz' "$out"
expect "deck leaves" '^15:40:42  deck  Client 192\.168\.4\.36 disconnected cleanly$' "$out"
expect "warning" '^15:36:00  host  Video pipeline stalled' "$out"
refuse "no events before the range" '^15:08' "$out"
refuse "no chatter" 'closed$|Ready for|Listening UDP|pipewiresrc' "$out"
refuse "fits 120 columns" '^.{121}' "$out"

out="$("$report" --since 2026-12-18T15:21 --until 2026-12-18T15:22 --every 1m "$sample")"
expect "ISO times, 1 min buckets" '^15:21 deck +5 ' "$out"
refuse "only that minute" '^15:(20|31|35) ' "$out"

out="$("$report" --since 10:00 --until 11:00 "$sample")"
expect "empty range" '^no quality lines between 2026-12-18 10:00 and 11:00 UTC$' "$out"
expect "no events either" '^events: none$' "$out"

out="$("$report" "$sample")"
expect "default: the last session" '^StreamDeck host log, 2026-12-18 15:35 to 15:36 UTC \(the last session\)' "$out"
expect "default: its rows" '^15:35 deck +2 ' "$out"

if "$report" --every 2x "$sample" >/dev/null 2>&1; then echo "FAIL  --every 2x accepted"; failures=$((failures + 1)); else echo "ok    bad --every refused"; fi
if "$report" --since soon "$sample" >/dev/null 2>&1; then echo "FAIL  --since soon accepted"; failures=$((failures + 1)); else echo "ok    bad --since refused"; fi

if ((failures)); then echo "$failures failed"; exit 1; fi
echo "all passed"
