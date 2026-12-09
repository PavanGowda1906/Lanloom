#!/bin/bash
# Summarise a Lanloom run for robustness: uptime, any routing drop, phone link blinks/outages with durations,
# sleep/wake and how fast the phone came back, data-plane restarts, DNS self-heals, notices, errors.
#
#     scripts/soak-report.sh                 # newest run under ../logs
#     scripts/soak-report.sh <router-log-dir>
#
# Read-only; works on a run that is still going.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="${1:-$(/bin/ls -td "$(cd "$ROOT/.." && pwd)"/logs/router-* 2>/dev/null | head -1)}"
[ -n "$DIR" ] && [ -f "$DIR/router.log" ] || { echo "no router log dir found (give one as the argument)"; exit 1; }
R="$DIR/router.log"
B="$DIR/broker.log"
strip() { sed 's/\x1b\[[0-9;]*m//g' "$1" 2>/dev/null; }

echo "== Lanloom soak report: $DIR"
first="$(grep -m1 -oE '^\[[0-9:]{8}\]' "$R" | tr -d '[]')"
last="$(grep -oE '^\[[0-9:]{8}\]' "$R" | tail -1 | tr -d '[]')"
echo "   status lines from ${first:-?} to ${last:-?} (a line is written only when something changes)"

# --- routing drops (state=off while the run was not being stopped)
offs="$(grep -E '^\[' "$R" | grep -c 'state=off')"
stopping="$(grep -c -- '-- stopping' "$R")"
echo "   routing off:         $offs time(s)$([ "$offs" = 0 ] && echo ' ✓')"

# --- phone link episodes: holding (USB blink) and absent/tethering-off, with durations
grep -E '^\[' "$R" | awk '
  function secs(t,  a) { split(t, a, ":"); return a[1]*3600 + a[2]*60 + a[3] }
  {
    t = substr($1, 2, 8)
    if ($0 ~ /phone=\[feth[0-9]+ holding\]/) st = "holding"
    else if ($0 ~ /phone=\[feth[0-9]+ [0-9]/) st = "up"
    else if ($0 ~ /PhoneTetheringOff/) st = "tethering-off"
    else if ($0 ~ /state=off/) st = "off"
    else st = "absent"
    if (st != prev) {
      if (prev != "" && prev != "up" && prev != "off") {
        d = secs(t) - secs(since); if (d < 0) d += 86400
        n[prev]++; total++; if (d > mx[prev]) mx[prev] = d
        printf "   phone %-14s %s → %s (%d s)\n", prev, since, t, d
      }
      prev = st; since = t
    }
  }
  END {
    if (prev != "" && prev != "up" && prev != "off") printf "   phone %-14s since %s (still)\n", prev, since
    if (total == 0) print "   phone link:          never down ✓"
    else for (k in n) printf "   phone %-14s %d episode(s), longest %d s\n", k ":", n[k], mx[k]
  }'

# --- sleep / wake
sleeps="$(strip "$B" | grep -c 'system will sleep')"
wakes="$(strip "$B" | grep -c 'system woke')"
echo "   sleep / wake:        $sleeps / $wakes"
strip "$B" | awk '
  function ts(l,  a) { split(substr(l, 12, 8), a, ":"); return a[1]*3600 + a[2]*60 + a[3] }
  /system will sleep/ { down = 0 }
  /phone USB gone|link engine in the data plane is gone|Holding|report: Down/ { down = 1 }
  /system woke/ { if (waiting) report(); w = ts($0); wt = substr($0, 12, 8); waiting = 1; next }
  waiting && /link report: Up|RNDIS up/ { d = ts($0) - w; if (d < 0) d += 86400; printf "     woke %sZ: phone link back after %d s\n", wt, d; waiting = 0 }
  function report() { if (down) printf "     woke %sZ: phone link not back yet\n", wt; else printf "     woke %sZ: phone link stayed up through the sleep ✓\n", wt; waiting = 0 }
  END { if (waiting) report() }'

# --- self-healing events
dp="$(strip "$B" | grep -c 'data plane exited')"
heal="$(strip "$B" | grep -c 'dns udp socket re-created')"
fwd="$(strip "$B" | grep -c 'IP forwarding was switched off')"
echo "   data-plane restarts: $dp$([ "$dp" = 0 ] && echo ' ✓')"
echo "   DNS socket healed:   $heal"
echo "   forwarding re-set:   $fwd (Internet Sharing toggles)"

# --- notices and errors
n="$(strip "$B" | grep -c 'notice:')"
echo "   notifications:       $n"
strip "$B" | grep 'notice:' | sed -E 's/^.*notice: /     /' | tail -15
e="$(strip "$B" | grep -cE ' ERROR |panick')"
echo "   errors:              $e$([ "$e" = 0 ] && echo ' ✓')"
strip "$B" | grep -E ' ERROR |panick' | cut -c1-200 | tail -10 | sed 's/^/     /'
[ "$stopping" -gt 0 ] && grep -A12 -- '-- checks' "$R" | grep -E 'PASS|FAIL|all clean|left behind' | sed 's/^/   /'
exit 0
