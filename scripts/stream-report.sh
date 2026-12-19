#!/usr/bin/env bash
# Sums up the host's log so a stream can be judged at a glance: per time bucket one row for the Deck and one for the
# browser, then what happened (sessions, host restarts, warnings) in the same range. Only reads the log.
#
#   stream-report.sh                          the last session (its last hour at most)
#   stream-report.sh --since 14:30 --until 15:45
#   stream-report.sh --since 2026-12-18T14:30 --every 1m [log]
#
# HH:MM is UTC, like the log: the most recent such time that the log reaches (today, or the day before). --until HH:MM
# is the first such time after --since. The range includes --since and ends before --until.
# Medians per bucket; "m/x" columns are median/max; freezes, lost and gave way are sums.
set -euo pipefail
export LC_ALL=C TZ=UTC

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=SCRIPTDIR/host-install.sh
source "$here/host-install.sh"

usage() {
  sed -nE '2,/^set /{/^set /d;s/^# ?//;p}' "${BASH_SOURCE[0]}"
  exit "${1:-0}"
}

since_arg="" until_arg="" every_arg="5m" log=""
while (($#)); do
  case "$1" in
    --since) since_arg="${2:?--since needs a time}"; shift 2 ;;
    --until) until_arg="${2:?--until needs a time}"; shift 2 ;;
    --every) every_arg="${2:?--every needs a duration}"; shift 2 ;;
    --since=*) since_arg="${1#*=}"; shift ;;
    --until=*) until_arg="${1#*=}"; shift ;;
    --every=*) every_arg="${1#*=}"; shift ;;
    -h|--help) usage 0 ;;
    -*) echo "unknown option: $1" >&2; usage 2 >&2 ;;
    *) [[ -z "$log" ]] || { echo "only one log, please" >&2; exit 2; }; log="$1"; shift ;;
  esac
done
log="${log:-$DECKSTREAM_HOST_LOG}"
[[ -r "$log" ]] || { echo "cannot read $log" >&2; exit 1; }

if [[ "$every_arg" =~ ^([0-9]+)([smh]?)$ ]]; then
  every="${BASH_REMATCH[1]}"
  case "${BASH_REMATCH[2]}" in m) every=$((every * 60)) ;; h) every=$((every * 3600)) ;; esac
  ((every >= 5)) || { echo "--every must be at least 5s" >&2; exit 2; }
else
  echo "--every takes e.g. 30s, 5m or 1h" >&2; exit 2
fi

epoch() { date -d "$1" +%s; }
iso() { date -d "@$1" +%Y-%m-%dT%H:%M:%S; }

# The last time stamp in the log (the end of the file is enough), or now for a log without any.
log_end="$(tail -n 200 "$log" | sed -nE 's/^\[([0-9]{4}-[0-9-]{5}T[0-9:]{8})Z.*/\1/p' | tail -n 1)"
log_end_s="$(if [[ -n "$log_end" ]]; then epoch "$log_end"; else date +%s; fi)"

# to_epoch <arg> <reference epoch> <latest|after>: HH:MM[:SS] becomes the latest such time not after the reference,
# or the first one after it; anything else goes to date(1) as UTC (2026-12-18T14:30, "2026-12-18 14:30:05Z", ...).
to_epoch() {
  local arg="$1" ref="$2" how="$3" day t
  if [[ "$arg" =~ ^[0-9]{1,2}:[0-9]{2}(:[0-9]{2})?$ ]]; then
    day="$(date -d "@$ref" +%Y-%m-%d)"
    t="$(epoch "$day $arg")" || { echo "bad time: $arg" >&2; exit 2; }
    if [[ "$how" == latest ]]; then ((t <= ref)) || t=$((t - 86400)); else ((t > ref)) || t=$((t + 86400)); fi
    echo "$t"
  else
    epoch "${arg%Z}" 2>/dev/null || { echo "bad time: $arg (use HH:MM or 2026-12-18T14:30)" >&2; exit 2; }
  fi
}

# Seconds since 1970 from a log time stamp (2026-12-18T15:28:09), without gawk's mktime.
awk_time='
function days(y, m, d,   era, yoe, doy) {
  y -= (m <= 2); era = int((y >= 0 ? y : y - 399) / 400); yoe = y - era * 400
  doy = int((153 * (m + (m > 2 ? -3 : 9)) + 2) / 5) + d - 1
  return era * 146097 + yoe * 365 + int(yoe / 4) - int(yoe / 100) + doy - 719468
}
function ep(ts) {
  return days(substr(ts, 1, 4) + 0, substr(ts, 6, 2) + 0, substr(ts, 9, 2) + 0) * 86400 \
    + substr(ts, 12, 2) * 3600 + substr(ts, 15, 2) * 60 + substr(ts, 18, 2)
}'

note=""
if [[ -n "$since_arg" ]]; then
  since_s="$(to_epoch "$since_arg" "$log_end_s" latest)"
  if [[ -n "$until_arg" ]]; then until_s="$(to_epoch "$until_arg" "$since_s" after)"; else until_s=$((log_end_s + 1)); fi
elif [[ -n "$until_arg" ]]; then
  until_s="$(to_epoch "$until_arg" "$log_end_s" latest)"
  since_s=$((until_s - 3600))
else
  # The last session: the last run of quality lines without a gap over two minutes, at most its last hour.
  read -r first last < <(grep -a 'quality: ' "$log" | sed -nE 's/^\[([0-9T:-]{19})Z.*/\1/p' |
    awk "$awk_time"'
      { e = ep($0); if (!n++ || e - prev > 120) first = e; prev = e }
      END { if (n) print first, prev; else print "", "" }') || true
  if [[ -n "${last:-}" ]]; then
    until_s=$((last + 60))
    since_s="$first"
    if ((last - first > 3600)); then
      since_s=$(((last - 3600) / every * every))
      note="last hour of the session since $(date -d "@$first" +%H:%M); --since $(date -d "@$first" +%H:%M) for all of it"
    else
      note="the last session"
    fi
  else
    until_s=$((log_end_s + 1)); since_s=$((until_s - 3600)); note="the last hour"
  fi
fi
((since_s < until_s)) || { echo "the range is empty: --since must come before --until" >&2; exit 2; }

awk -v since="$(iso "$since_s")" -v until="$(iso "$until_s")" -v since_s="$since_s" -v until_s="$until_s" \
    -v every="$every" -v note="$note" "$awk_time"'
function ymd(e,   z, era, doe, yoe, y, doy, mp, d, m) {
  z = int(e / 86400) + 719468; era = int((z >= 0 ? z : z - 146096) / 146097); doe = z - era * 146097
  yoe = int((doe - int(doe / 1460) + int(doe / 36524) - int(doe / 146096)) / 365); y = yoe + era * 400
  doy = doe - (365 * yoe + int(yoe / 4) - int(yoe / 100)); mp = int((5 * doy + 2) / 153)
  d = doy - int((153 * mp + 2) / 5) + 1; m = mp + (mp < 10 ? 3 : -9); y += (m <= 2)
  return sprintf("%04d-%02d-%02d", y, m, d)
}
function hm(e) { return sprintf("%02d:%02d", int((e % 86400) / 3600), int((e % 3600) / 60)) }
function hms(e) { return sprintf("%s:%02d", hm(e), e % 60) }

# The number in the first match of pat (a pattern whose fixed words have no digits), or "" without one.
function num(pat,   s) {
  if (!match(line, pat)) return ""
  s = substr(line, RSTART, RLENGTH); gsub(/[^0-9.]/, "", s); return s
}
function add(src, f, v,   k) {
  if (v == "") return
  k = b SUBSEP src SUBSEP f; vals[k, ++cnt[k]] = v + 0
}
function sorted(k, a,   n, i, j, t) {
  n = cnt[k]
  for (i = 1; i <= n; i++) {
    t = vals[k, i]
    for (j = i - 1; j >= 1 && a[j] > t; j--) a[j + 1] = a[j]
    a[j + 1] = t
  }
  return n
}
# med, max or sum of a field in the current bucket, formatted with dec decimals; "" when no line had it.
function stat(src, f, how, dec,   k, a, n, i, v) {
  k = b SUBSEP src SUBSEP f; n = cnt[k] + 0
  if (!n) return ""
  n = sorted(k, a)
  if (how == "max") v = a[n]
  else if (how == "sum") { v = 0; for (i = 1; i <= n; i++) v += a[i] }
  else v = (n % 2) ? a[(n + 1) / 2] : (a[n / 2] + a[n / 2 + 1]) / 2
  return sprintf("%." dec "f", v)
}
function mx(src, f,   m) { m = stat(src, f, "med", 0); return m == "" ? "" : m "/" stat(src, f, "max", 0) }

function event(src, msg,   key) {
  gsub(/\[::ffff:/, "", msg); gsub(/\]:[0-9]+/, "", msg)                 # [::ffff:1.2.3.4]:5 -> 1.2.3.4
  sub(/, which decodes .*/, "", msg); sub(/ session=[0-9]+/, "", msg); sub(/ \(Some\(.*/, "", msg); sub(/ +$/, "", msg)
  key = src " " msg; gsub(/[0-9]+/, "#", key)
  ne++; ev_t[ne] = t; ev_src[ne] = src; ev_msg[ne] = msg; ev_key[ne] = key
}

BEGIN { ts_re = "^\\[[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9]Z" }
{
  line = $0
  if (line !~ ts_re) next
  ts = substr(line, 2, 19)
  if (ts < since) next
  if (ts >= until) exit
  t = ep(ts); msg = line; sub(/^\[[^]]*\] /, "", msg)
  if (msg ~ /^Browser stream [0-9]+ quality: /) {
    b = int(t / every) * every; seen[b] = 1; n[b, "web"]++; quality++
    add("web", "sent", num("sent [0-9.]+ Mbps")); add("web", "fps", num("browser [0-9.]+ fps"))
    add("web", "freezes", num("[0-9]+ freezes")); add("web", "lost", num("[0-9]+ lost"))
    add("web", "buffer", num("buffer [0-9.]+ ms")); add("web", "rtt", num("rtt [0-9.]+ ms"))
    add("web", "rate", num("rate [0-9.]+ Mbps")); add("web", "gave", num("gave way [0-9.]+ s"))
  } else if (msg ~ /^quality: /) {
    b = int(t / every) * every; seen[b] = 1; n[b, "deck"]++; quality++
    add("deck", "game", num("game [0-9.]+ fps")); add("deck", "stream", num("stream [0-9.]+ fps"))
    add("deck", "target", num("target [0-9.]+M")); add("deck", "low", num("low [0-9.]+M"))
    add("deck", "queue", num("queue [0-9.]+ ms")); add("deck", "silent", num("[0-9]+ silent"))
    add("deck", "gpu", num("GPU [0-9.]+ ms")); add("deck", "held", num("[0-9]+ held back"))
  } else if (msg ~ /^=== DeckStream Host ===/) event("host", "host started")
  else if (msg ~ /^Shutdown signal received/) event("host", "host stopping")
  else if (msg ~ /^(Authenticated client|Client .* (disconnected|timed out))|different DeckStream build/) event("deck", msg)
  else if (msg ~ /^Browser (stream [0-9]+ (for|ends:) |server: )/) event("web", msg)
  else if (msg ~ /^Launching Steam game|is already running|Video pipeline stalled|self-healed/) event("host", msg)
  else if (line ~ /^\[[^ ]+ (WARN|ERROR) /) event("host", msg)
}

function flush_events(all,   i, j, k, more) {
  # Prints the group: each key once, in order of first appearance, with how often and until when it came again.
  # A line stays within 120 columns: 16 for time and source, the rest for the message and the repeats.
  for (i = 1; i <= gn; i++) {
    k = gk[i]
    if (all || i == 1) {
      day_line(ev_t[gfirst[k]])
      more = gcount[k] > 1 ? sprintf("  (x%d until %s)", gcount[k], hms(ev_t[glast[k]])) : ""
      printf "%s  %-4s  %s%s\n", hms(ev_t[gfirst[k]]), ev_src[gfirst[k]], \
        substr(ev_msg[gfirst[k]], 1, 104 - length(more)), more
    }
  }
  if (all) { for (i = 1; i <= gn; i++) { delete gcount[gk[i]]; delete gfirst[gk[i]]; delete glast[gk[i]] }; gn = 0; grep = 0 }
  else {
    delete gcount[gk[1]]; delete gfirst[gk[1]]; delete glast[gk[1]]
    for (j = 1; j < gn; j++) gk[j] = gk[j + 1]
    gn--
  }
}
function day_line(e,   d) {
  if (!multiday) return
  d = ymd(e); if (d != lastday) { printf "%s\n", d; lastday = d }
}

END {
  multiday = ymd(since_s) != ymd(until_s - 1)
  from = ymd(since_s) " " hm(since_s); to = (multiday ? ymd(until_s) " " : "") hm(until_s) " UTC"
  printf "DeckStream host log, %s to %s%s, buckets of %s\n", from, to, note != "" ? " (" note ")" : "", \
    every % 3600 == 0 ? every / 3600 " h" : every % 60 == 0 ? every / 60 " min" : every " s"
  if (!quality) printf "\nno quality lines between %s and %s\n", from, to
  else {
    printf "medians; m/x = median/max; freezes, lost and gave way are sums over the bucket\n\n"
    fmt = "%-5s %-4s %4s %10s %10s %10s %10s %10s %10s %10s %10s\n"
    printf fmt, "UTC", "deck", "n", "game fps", "strm fps", "target M", "low M", "queue ms", "silent m/x", "GPU ms", "held m/x"
    printf fmt, "", "web", "n", "sent Mb/s", "fps", "freezes", "lost", "buffer ms", "rtt ms", "rate Mb/s", "gave way s"
    lastday = ""
    for (b = int(since_s / every) * every; b < until_s; b += every) {
      if (!(b in seen)) continue
      if (multiday && ymd(b) != lastday) { lastday = ymd(b); printf "%s\n", lastday }
      tlabel = hm(b)
      if (n[b, "deck"]) {
        printf fmt, tlabel, "deck", n[b, "deck"], stat("deck", "game", "med", 0), stat("deck", "stream", "med", 0), \
          stat("deck", "target", "med", 0), stat("deck", "low", "med", 0), stat("deck", "queue", "med", 0), \
          mx("deck", "silent"), stat("deck", "gpu", "med", 0), mx("deck", "held")
        tlabel = ""
      }
      if (n[b, "web"]) {
        printf fmt, tlabel, "web", n[b, "web"], stat("web", "sent", "med", 1), stat("web", "fps", "med", 0), \
          stat("web", "freezes", "sum", 0), stat("web", "lost", "sum", 0), stat("web", "buffer", "med", 0), \
          stat("web", "rtt", "med", 1), stat("web", "rate", "med", 1), stat("web", "gave", "sum", 0)
      }
    }
  }

  printf "\nevents%s\n", ne ? "" : ": none"
  # Repeats (a browser reconnecting every few seconds, a host restarting in a loop) fold into one line per kind:
  # a group holds up to three kinds of event that keep coming back with less than a minute between them.
  lastday = ""; gn = 0; grep = 0
  for (i = 1; i <= ne; i++) {
    k = ev_key[i]
    if (gn && ev_t[i] - glast_t > 60) flush_events(1)
    if (k in gcount) { gcount[k]++; glast[k] = i; grep = 1 }
    else {
      if (grep) flush_events(1)
      else if (gn == 3) flush_events(0)
      gk[++gn] = k; gcount[k] = 1; gfirst[k] = i; glast[k] = i
    }
    glast_t = ev_t[i]
  }
  if (gn) flush_events(1)
}' "$log" | sed -E "s/ +\$//"
