#!/bin/bash
# T-R3 / T-R4 live wrapper (PLAN.md M2R, MORNING_HANDOFF.md step 3). Run ONCE, as:
#
#     sudo scripts/live-tr3-tr4.sh
#
# What it does (each phase can be skipped at its prompt):
#   1. starts `phone_link_probe bringup` (root: feth pair + BPF + in-engine DHCP), waits for Up
#   2. checks feth0, the interface-scoped default route, and that the global default stays on en0
#   3. T-R4: 25 MB Cloudflare download bound to feth0 (as $SUDO_USER)
#   4. T-R3: `adb tcpip 40123` then `adb usb` (as $SUDO_USER, never root), waiting for Holding → Up after each
#   5. prompts you for: tethering OFF→ON, cable re-plug, phone reboot
#   6. continuous pings (1.1.1.1 via the scoped route, and the on-link gateway) with timestamps throughout
# Cleanup (trap EXIT INT TERM HUP): SIGTERM to bringup (destroys the feth pair it created), journal sweep as a
# fallback, kill pings, before/after comparison. Never touches the default route, DNS, pf or network services.
# Logs: ${LANLOOM_LOG_ROOT:-$HOME/lanloom-logs}/tr34-<timestamp>/ (chowned to $SUDO_USER at the end).
set -u

SERIAL="${LANLOOM_PHONE_SERIAL:?set LANLOOM_PHONE_SERIAL to the phone's USB serial}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROBE="$ROOT/target/release/examples/phone_link_probe"
BRINGUP_SECS=1800
TS="$(date +%Y%m%d-%H%M%S)"
LOG="${LANLOOM_LOG_ROOT:-$HOME/lanloom-logs}/tr34-$TS"

die() { echo "ABORT: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run with sudo (bringup needs root for feth + BPF)"
[ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ] || die "run via sudo from your normal account (adb must not run as root)"
[ -x "$PROBE" ] || die "missing $PROBE (cargo build --release -p backend-macos --example phone_link_probe)"
command -v perl >/dev/null || die "perl needed for ms timestamps"

ADB="$(sudo -u "$SUDO_USER" -H bash -lc 'command -v adb' 2>/dev/null)"
[ -n "$ADB" ] || die "adb not found in $SUDO_USER's PATH"
uadb() { sudo -u "$SUDO_USER" -H "$ADB" -s "$SERIAL" "$@"; }   # adb ALWAYS as the user, ALWAYS pinned

mkdir -p "$LOG" || die "mkdir $LOG"
EV="$LOG/events.log"
now() { perl -MTime::HiRes=time -MPOSIX=strftime -e '$t=time; printf "%s.%03dZ", strftime("%H:%M:%S",gmtime($t)), ($t-int($t))*1000'; }
mark() { local m="[$(now)] $*"; echo "$m" | tee -a "$EV"; }

BRING_PID=""; PING1_PID=""; PING2_PID=""; DUMP_PID=""; CLEANED=0
cleanup() {
  [ "$CLEANED" = 1 ] && return; CLEANED=1
  trap - EXIT INT TERM HUP
  echo; mark "cleanup: start"
  [ -n "$PING1_PID" ] && kill "$PING1_PID" 2>/dev/null
  [ -n "$PING2_PID" ] && kill "$PING2_PID" 2>/dev/null
  [ -n "$DUMP_PID" ] && kill "$DUMP_PID" 2>/dev/null
  if [ -n "$BRING_PID" ] && kill -0 "$BRING_PID" 2>/dev/null; then
    kill -TERM "$BRING_PID"
    for _ in $(seq 1 50); do kill -0 "$BRING_PID" 2>/dev/null || break; sleep 0.2; done
    kill -0 "$BRING_PID" 2>/dev/null && { mark "bringup did not exit in 10 s; SIGKILL"; kill -KILL "$BRING_PID"; }
  fi
  wait 2>/dev/null
  "$PROBE" sweep 2>&1 | tee -a "$EV"            # journal-based: destroys only a pair our probe created
  networksetup -listallnetworkservices > "$LOG/services.after" 2>&1
  ifconfig -l > "$LOG/ifaces.after" 2>&1
  route -n get default > "$LOG/default.after" 2>&1
  uadb shell getprop sys.usb.state > "$LOG/usbstate.after" 2>&1
  local ok=1
  if cmp -s "$LOG/services.before" "$LOG/services.after"; then mark "network services: unchanged"; else mark "network services: CHANGED (see services.before/after)"; ok=0; fi
  if tr ' ' '\n' < "$LOG/ifaces.after" | grep -q '^feth'; then mark "feth leftovers: $(tr ' ' '\n' < "$LOG/ifaces.after" | grep '^feth' | tr '\n' ' ')"; ok=0; else mark "feth leftovers: none"; fi
  mark "default route after: $(awk '/interface:/{print $2}' "$LOG/default.after")"
  mark "phone sys.usb.state after: $(cat "$LOG/usbstate.after")"
  [ "$ok" = 1 ] && mark "cleanup: OK" || mark "cleanup: CHECK THE LINES ABOVE"
  chown -R "$SUDO_USER" "$LOG" 2>/dev/null
  echo "logs: $LOG"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# ---- preflight (read-only)
mark "preflight"
networksetup -listallnetworkservices > "$LOG/services.before" 2>&1
ifconfig -l > "$LOG/ifaces.before" 2>&1
route -n get default > "$LOG/default.before" 2>&1
DEF_IF="$(awk '/interface:/{print $2}' "$LOG/default.before")"
mark "default route before: ${DEF_IF:-none}"
case "$DEF_IF" in
  feth*) die "the Mac's main route is already on $DEF_IF (a leftover?); not starting" ;;
  "") mark "note: Wi-Fi has no internet right now; that's fine, the phone link does not need it (pass rule: main route never moves to feth)" ;;
esac
if tr ' ' '\n' < "$LOG/ifaces.before" | grep -q '^feth'; then
  "$PROBE" sweep | tee -a "$EV"
  ifconfig -l | tr ' ' '\n' | grep -q '^feth' && die "a feth interface exists that is not ours; not touching it"
fi
pgrep -fl android-tether >/dev/null && die "AndroidTether is running; stop it first"
uadb get-state >/dev/null 2>&1 || die "adb does not see $SERIAL"
mark "phone sys.usb.state before: $(uadb shell getprop sys.usb.state 2>&1)"
"$PROBE" list > "$LOG/list.before" 2>&1
[ "$(grep -c 'CANDIDATE' "$LOG/list.before")" = 1 ] || die "expected exactly 1 RNDIS candidate; see $LOG/list.before"

# ---- 1. bringup
mark "bringup start ($BRINGUP_SECS s cap)"
RUST_LOG=info "$PROBE" bringup "$SERIAL" "$BRINGUP_SECS" > "$LOG/bringup.log" 2>&1 &
BRING_PID=$!
UPS() { grep -c ' Up {' "$LOG/bringup.log" 2>/dev/null || true; }
HOLDS() { grep -c ' Holding' "$LOG/bringup.log" 2>/dev/null || true; }
wait_up_after() {  # $1 = Up count before the event, $2 = timeout s
  local n0="$1" t="$2" i=0
  while [ "$i" -lt $((t * 10)) ]; do
    kill -0 "$BRING_PID" 2>/dev/null || { mark "bringup EXITED unexpectedly (see bringup.log)"; return 2; }
    [ "$(UPS)" -gt "$n0" ] && { mark "Up: $(grep ' Up {' "$LOG/bringup.log" | tail -1)"; return 0; }
    sleep 0.1; i=$((i + 1))
  done
  mark "TIMEOUT ($t s) waiting for Up; last state: $(grep -E '^\[' "$LOG/bringup.log" | tail -1)"; return 1
}
wait_up_after 0 60 || exit 1
IFN="$(grep -m1 'feth host side:' "$LOG/bringup.log" | awk '{print $4}')"
IFN="${IFN:-feth0}"
LASTUP="$(grep ' Up {' "$LOG/bringup.log" | tail -1)"
GW="$(echo "$LASTUP" | sed -n 's/.*gateway: \([0-9.]*\).*/\1/p')"
ADDR="$(echo "$LASTUP" | sed -n 's/.*addr: \([0-9.]*\).*/\1/p')"
mark "host side $IFN addr $ADDR gateway $GW"

# Name lookups go to the phone's DNS (on-link over feth0), so tests work with Wi-Fi off / no system DNS.
DNS1="$(echo "$LASTUP" | sed -n 's/.*dns: \[\([0-9.]*\).*/\1/p')"; DNS1="${DNS1:-$GW}"
resolve_via_phone() { dig +short +time=3 +tries=2 @"$DNS1" "$1" A 2>/dev/null | grep -E '^[0-9.]+$' | head -1; }
fcurl() {  # $1 = https URL, rest = extra curl args. curl bound to the phone link, name resolved by the phone.
  local url="$1"; shift; local host ip; host="$(echo "$url" | sed -E 's#https?://([^/:]+).*#\1#')"
  ip="$(resolve_via_phone "$host")"
  [ -n "$ip" ] || { echo "DNS via phone ($DNS1) failed for $host"; return 1; }
  sudo -u "$SUDO_USER" curl -s --interface "$IFN" --resolve "$host:443:$ip" "$@" "$url"
}

# ---- 2. checks
check_routes() {  # $1 = label
  local sc def
  sc="$(netstat -rn -f inet | awk -v i="$IFN" '$1=="default" && $4==i')"
  def="$(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
  mark "[$1] scoped default on $IFN: ${sc:-MISSING}"
  local verdict
  if [ "$def" = "$DEF_IF" ]; then verdict="OK (unchanged)"
  elif [ "${def#feth}" != "$def" ]; then verdict="MOVED TO PHONE LINK !!"
  else verdict="changed by macOS (was ${DEF_IF:-none}), not by us"; fi
  mark "[$1] Mac's main route: ${def:-none} $verdict"
  { echo "== [$1] $(now)"; arp -an -i "$IFN"; echo "-- route -n get -ifscope $IFN 1.1.1.1"
    route -n get -ifscope "$IFN" 1.1.1.1; echo "-- netstat ($IFN)"; netstat -rnl -f inet | grep -E "$IFN|^Dest"
    echo "-- gateway MAC per engine: $(grep 'GatewayMac' "$LOG/bringup.log" | tail -1 | sed 's/.*mac: //')"; echo
  } >> "$LOG/diag-arp-routes.txt" 2>&1
}
wan_hold() {  # $1 = label, $2 = seconds: count 1.1.1.1 vs gateway replies while nothing else happens
  local a0 g0 a1 g1; a0=$(grep -c 'bytes from' "$LOG/ping-1.1.1.1.log"); g0=$(grep -c 'bytes from' "$LOG/ping-gw.log" 2>/dev/null)
  sleep "$2"; check_routes "$1+${2}s"
  a1=$(grep -c 'bytes from' "$LOG/ping-1.1.1.1.log"); g1=$(grep -c 'bytes from' "$LOG/ping-gw.log" 2>/dev/null)
  mark "[$1] hold ${2}s: 1.1.1.1 replies +$((a1 - a0)), gateway replies +$((g1 - g0)) $( [ $((a1 - a0)) -lt $(( (g1 - g0) / 2 )) ] && echo '← WAN BLACKHOLE' || echo OK)"
}
{ ifconfig "$IFN"; echo; netstat -rn -f inet | grep -E "^default|$IFN"; } > "$LOG/checks-initial.txt" 2>&1
check_routes initial
grep -q 'flags=.*UP' "$LOG/checks-initial.txt" && mark "$IFN is UP" || mark "$IFN NOT UP"
mark "PROOF: public IP seen through the USB link: $(fcurl https://ifconfig.me/ip --max-time 10 2>&1 | head -c 80)"
mark "       Mac's normal internet (not via phone until Step 6): $(curl -s --max-time 5 https://ifconfig.me/ip 2>/dev/null | head -c 80 || true)$( [ -z "$DEF_IF" ] && echo '(none: Wi-Fi off, as expected)')"

# full-run capture on the host side: link-layer headers show which gateway MAC each echo request uses
tcpdump -e -n -i "$IFN" -s 128 -U -w "$LOG/feth0.pcap" 'icmp or arp' > "$LOG/tcpdump.stderr" 2>&1 & DUMP_PID=$!

# continuous pings, timestamped (UTC, same clock as bringup's @…Z stamps)
TZ=UTC ping --apple-time -i 0.2 -b "$IFN" 1.1.1.1 > "$LOG/ping-1.1.1.1.log" 2>&1 & PING1_PID=$!
[ -n "$GW" ] && { TZ=UTC ping --apple-time -i 0.2 -b "$IFN" "$GW" > "$LOG/ping-gw.log" 2>&1 & PING2_PID=$!; }
sleep 3
mark "ping 1.1.1.1 replies so far: $(grep -c 'bytes from' "$LOG/ping-1.1.1.1.log")  gateway: $(grep -c 'bytes from' "$LOG/ping-gw.log" 2>/dev/null)"

ask() {  # $1 = prompt; returns 0 = do, 1 = skip; q quits
  local a; echo; read -r -p ">>> $1  [Enter = go, s = skip, q = quit] " a < /dev/tty
  case "$a" in q|Q) exit 0 ;; s|S) mark "skipped: $1"; return 1 ;; *) return 0 ;; esac
}

# ---- 3. T-R4 throughput
if ask "T-R4: 25 MB download over $IFN (mobile data)"; then
  mark "T-R4 start"
  R="$(fcurl 'https://speed.cloudflare.com/__down?bytes=25000000' --max-time 120 -o /dev/null \
        -w '%{http_code} %{size_download} %{time_total} %{speed_download}' 2>&1)"
  mark "T-R4 raw: $R"
  echo "$R" | awk '{ if ($1==200) printf "T-R4: %.1f MB in %.1f s = %.1f Mbit/s\n", $2/1e6, $3, $4*8/1e6; else print "T-R4 FAILED: " $0 }' | tee -a "$EV"
fi

blink() {  # $1 = label, $2 = timeout, rest = command (or "" for manual)
  local label="$1" t="$2"; shift 2
  local u0 h0; u0="$(UPS)"; h0="$(HOLDS)"
  mark "BLINK $label: begin"
  if [ "$#" -gt 0 ]; then "$@" 2>&1 | sed 's/^/    /' | tee -a "$EV"; mark "BLINK $label: command returned"; fi
  if wait_up_after "$u0" "$t"; then
    [ "$(HOLDS)" -gt "$h0" ] && mark "BLINK $label: saw Holding → Up" || mark "BLINK $label: Up again (no Holding logged)"
    sleep 2; check_routes "$label"
  fi
}

# ---- 4. T-R3 automatic blinks (adb as the user)
if ask "T-R3a: adb tcpip 40123 (restarts adbd → USB re-enumerates)"; then
  blink "adb-tcpip" 60 uadb tcpip 40123
  mark "adb after tcpip: $(uadb get-state 2>&1)"
fi
if ask "T-R3b: adb usb (restores USB-only adb; another blink)"; then
  for _ in $(seq 1 30); do uadb get-state >/dev/null 2>&1 && break; sleep 1; done
  blink "adb-usb" 60 uadb usb
  for _ in $(seq 1 30); do uadb get-state >/dev/null 2>&1 && break; sleep 1; done
  mark "adb after usb: $(uadb get-state 2>&1)"
fi

# ---- 4b. T-R3f: repeated Conduit-style blinks with idle holds (diagnoses the adb-usb WAN blackhole of run 2)
if ask "T-R3f: 3 cycles of [adb tcpip 40123 → hold 40 s → adb usb → hold 40 s]; do nothing else meanwhile (≈5 min)"; then
  for i in 1 2 3; do
    blink "f$i-tcpip" 60 uadb tcpip 40123; wan_hold "f$i-tcpip" 40
    for _ in $(seq 1 30); do uadb get-state >/dev/null 2>&1 && break; sleep 1; done
    blink "f$i-usb" 60 uadb usb; wan_hold "f$i-usb" 40
    for _ in $(seq 1 30); do uadb get-state >/dev/null 2>&1 && break; sleep 1; done
  done
fi

# ---- 5. manual blinks
u0="$(UPS)"   # sampled BEFORE the prompt: the user may act before pressing Enter
if ask "T-R3c: on the phone turn USB tethering OFF now, then press Enter"; then
  mark "tethering OFF (user)"
  read -r -p ">>> now turn USB tethering back ON, then press Enter " _ < /dev/tty
  mark "tethering ON (user)"
  wait_up_after "$u0" 90 && { sleep 2; check_routes tether-toggle; }
fi
u0="$(UPS)"
if ask "T-R3d: unplug the USB cable now, wait ~3 s, plug it back in, then press Enter"; then
  mark "cable replugged (user)"
  wait_up_after "$u0" 90 && { sleep 2; check_routes replug; }
  mark "adb after replug: $(uadb get-state 2>&1)"
fi
u0="$(UPS)"
if ask "T-R3e: reboot the phone now (expect readdressed if the subnet changes), then press Enter"; then
  mark "phone reboot started (user)"
  echo ">>> if USB tethering does not come back by itself after boot, turn it on"
  wait_up_after "$u0" 300 && { sleep 2; check_routes reboot; }
  mark "adb after reboot: $(uadb get-state 2>&1)"
fi

# ---- summary
mark "states seen:"; grep -E '^\[ *[0-9.]+s' "$LOG/bringup.log" | tee -a "$EV"
mark "Holding → Up durations (USB gone → link Up):"
grep -E '^\[ *[0-9.]+s' "$LOG/bringup.log" | awk '{match($0,/[0-9.]+s/); t=substr($0,RSTART,RLENGTH-1)+0} / Holding /{h=t} / Up /{ if (h!="") { printf "    %.3f s (Holding at %.3f s)\n", t-h, h; h="" } }' | tee -a "$EV"
mark "ping outage gaps > 0.5 s (1.1.1.1):"
awk '/bytes from/{ split($1,a,":"); t=a[1]*3600+a[2]*60+a[3]; if (p!="" && t-p>0.5) printf "    %.2f s gap ending %s\n", t-p, $1; p=t }' "$LOG/ping-1.1.1.1.log" | tee -a "$EV"
mark "ping 1.1.1.1: $(grep -c 'bytes from' "$LOG/ping-1.1.1.1.log") replies; gateway: $(grep -c 'bytes from' "$LOG/ping-gw.log" 2>/dev/null) replies"
kill "$DUMP_PID" 2>/dev/null; DUMP_PID=""; sleep 0.5
tcpdump -e -n -tttt -r "$LOG/feth0.pcap" > "$LOG/feth0.pcap.txt" 2>/dev/null
mark "decoded capture: $LOG/feth0.pcap.txt ($(wc -l < "$LOG/feth0.pcap.txt") packets)"
read -r -p ">>> done. Press Enter to tear down (feth destroyed, pings stopped) " _ < /dev/tty
exit 0
