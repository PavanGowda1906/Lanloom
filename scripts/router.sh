#!/bin/bash
# One-command foreground test of the real router: broker (root) + data plane + menu bar app, until Ctrl+C or
# "Stop Routing & Quit" in the menu. Everything it starts is stopped and checked on exit.
#
#     scripts/make-app.sh          # once, as yourself (builds build/Lanloom.app)
#     sudo scripts/router.sh
#
# Options (environment):  PLACEMENT=broker   run the phone-link engine in the root broker instead of the data plane
#
# What it does:
#   1. read-only preflight: pf hooks, TetherSource, Internet Sharing, bridge100, legacy com.user.macnat
#   2. sweeps a feth pair leaked by an earlier phone_link_probe run (ours only, by journal)
#   3. temporary config (unsigned build → client signature check off; the control socket stays owned by you, 0600)
#   4. macOS Application Firewall on → allows lanloom-dataplane (hotspot clients' DNS) for this run only
#   5. starts lanloomd, then the menu bar app as you; prints a status line whenever it changes
#   6. on exit: app quit, broker SIGTERM (full teardown), firewall exception removed, then verifies:
#      no new feth pair, no pf anchor rules, no uplink keys, TetherSource / forwarding / SleepDisabled as before
#      (LANLOOM_CHECK_PORT=enN: also that this wired port has its address back)
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="${LANLOOM_APP:-$ROOT/build/Lanloom.app}"
BIN="$APP/Contents/Resources/bin"
APPBIN="$APP/Contents/MacOS/Lanloom"
ALF="${LANLOOM_ALF:-/usr/libexec/ApplicationFirewall/socketfilterfw}"
PLACEMENT="${PLACEMENT:-dataplane}"
TS="$(date +%Y%m%d-%H%M%S)"
LOGDIR="${LANLOOM_LOG_ROOT:-$(cd "$ROOT/.." && pwd)/logs}/router-$TS"
STATUS_SOCK=/var/run/lanloom/status.sock

[ "$(id -u)" = 0 ] || { echo "run with sudo: sudo $0"; exit 1; }
USER_NAME="${SUDO_USER:-}"
[ -n "$USER_NAME" ] && [ "$USER_NAME" != root ] || { echo "run via sudo from your own account (SUDO_USER is needed)"; exit 1; }
USER_ID="$(id -u "$USER_NAME")"
[ -x "$BIN/lanloomd" ] && [ -x "$BIN/lanloom-dataplane" ] && [ -x "$APPBIN" ] || {
  echo "missing $APP — build it first (as yourself):  scripts/make-app.sh"; exit 1; }
case "$PLACEMENT" in dataplane|broker) ;; *) echo "PLACEMENT must be dataplane or broker"; exit 1 ;; esac
if [ -S "$STATUS_SOCK" ] && "$BIN/lanloomd" --status >/dev/null 2>&1; then
  echo "a Lanloom broker is already running (installed daemon?):"; "$BIN/lanloomd" --status
  echo "stop it first (Lanloom.app --daemon unregister, or launchctl bootout system/dev.lanloom.broker)"; exit 1
fi
mkdir -p "$LOGDIR"
say() { echo "$*" | tee -a "$LOGDIR/router.log"; }

# ---------------------------------------------------------------- 1. preflight (read-only)
svc_line() { networksetup -listallnetworkservices 2>/dev/null | grep -E "^\*?$1\$"; }
ifaddr() { ifconfig "$1" 2>/dev/null | awk '/inet /{print $2; exit}'; }
fethlist() { ifconfig -l 2>/dev/null | tr ' ' '\n' | grep '^feth' | sort | tr '\n' ' '; }
say "== Lanloom live router test ($TS) — logs: $LOGDIR"
say "-- preflight (read-only)"
NAT="$(pfctl -s nat 2>/dev/null)"
RULES="$(pfctl -s rules 2>/dev/null)"
if echo "$NAT" | grep -q 'nat-anchor "com.apple/\*"' && echo "$NAT" | grep -q 'rdr-anchor "com.apple/\*"' \
   && echo "$RULES" | grep -q 'anchor "com.apple/\*"'; then
  say "   pf hooks: present (com.apple/* nat/rdr/filter anchors)"
else
  say "   pf hooks: MISSING — the hotspot's NAT will be blocked; use the menu › Restore Stock pf Ruleset… (Mac's own internet still works)"
fi
say "   pf: $(pfctl -s info 2>/dev/null | awk '/^Status:/{print $1, $2}')"
TSLINE="$(svc_line TetherSource)"
case "$TSLINE" in
  "") TS_BEFORE=missing; say "   TetherSource: not created yet (the broker creates it, disabled when stopped)" ;;
  \**) TS_BEFORE=disabled; say "   TetherSource: present, disabled (correct while stopped)" ;;
  *) TS_BEFORE=enabled; say "   TetherSource: present, ENABLED ($(networksetup -getinfo TetherSource 2>/dev/null | awk -F': ' '/^IP address/{print $2}'))" ;;
esac
NATPLIST="$(defaults read /Library/Preferences/SystemConfiguration/com.apple.nat NAT 2>/dev/null)"
if echo "$NATPLIST" | grep -q 'Enabled = 1'; then
  say "   Internet Sharing: ON (PrimaryService $(echo "$NATPLIST" | awk -F'= ' '/PrimaryService/{gsub(/[";]/,"",$2); print $2; exit}'))"
else
  say "   Internet Sharing: OFF — the Mac itself still gets the phone's internet; for the hotspot turn it on in"
  say "     System Settings › General › Sharing › Internet Sharing (to Wi-Fi and/or a wired port)"
fi
if ifconfig bridge100 >/dev/null 2>&1; then
  say "   bridge100: present, members: $(ifconfig bridge100 | awk '/member:/{printf "%s ", $2}')"
else
  say "   bridge100: absent (Internet Sharing not running)"
fi
PORT="${LANLOOM_CHECK_PORT:-}"
PORT_BEFORE=""
[ -z "$PORT" ] || { PORT_BEFORE="$(ifaddr "$PORT")"; say "   $PORT: ${PORT_BEFORE:-no IPv4 address}"; }
say "   Mac default route: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
if launchctl print-disabled system 2>/dev/null | grep -q '"com.user.macnat" => enabled'; then
  say "   !! com.user.macnat is still enabled at boot (it replaces pf on the next reboot): run sudo scripts/retire-legacy.sh"
fi
FWD_BEFORE="$(sysctl -n net.inet.ip.forwarding 2>/dev/null)"
SLEEP_BEFORE="$(pmset -g 2>/dev/null | awk '/SleepDisabled/{print $2}')"
AWDL_BEFORE="$(ifconfig awdl0 2>/dev/null | head -1 | grep -q '<UP' && echo up || echo down)"

# ---------------------------------------------------------------- 2. leaked probe pair (ours only)
PROBE="$ROOT/target/release/examples/phone_link_probe"
for j in /tmp/lanloom-probe/phone-link.journal /tmp/omni-router-probe/phone-link.journal; do
  [ -f "$j" ] || continue
  if [ -x "$PROBE" ]; then
    say "-- an earlier phone_link_probe run left a feth pair ($j): $("$PROBE" sweep 2>&1 | tail -1)"
  else
    say "-- note: $j exists (leaked probe pair); build the probe to sweep it: cargo build --release -p backend-macos --example phone_link_probe"
  fi
done
FETH_BEFORE="$(fethlist)"

# ---------------------------------------------------------------- 3. temporary config
CFGDIR="$(mktemp -d "${LANLOOM_RUNDIR:-/var/run}/lanloom-test.XXXXXX")"
CFG="$CFGDIR/config.toml"
# deploy/config.local.toml (not in git: your own serials, never_use, …) wins over the example
BASECFG="$ROOT/deploy/config.example.toml"; [ -f "$ROOT/deploy/config.local.toml" ] && BASECFG="$ROOT/deploy/config.local.toml"
SIGNED=0
if codesign --verify --strict "$APP" 2>/dev/null && ! codesign -dv "$APP" 2>&1 | grep -q 'Signature=adhoc'; then
  SIGNED=1
  DR="$(codesign -d -r- "$APP" 2>&1 | sed -n 's/^designated => //p')"
fi
{
  sed -e "s/^engine_placement = .*/engine_placement = \"$PLACEMENT\"/" \
      -e 's/^require_signature = .*/require_signature = REQSIG/' \
      "$BASECFG" | sed -e "s/REQSIG/$([ $SIGNED = 1 ] && echo true || echo false)/"
} > "$CFG"
if [ "$SIGNED" = 1 ] && [ -n "${DR:-}" ]; then
  /usr/bin/python3 - "$CFG" "$DR" <<'PY'
import sys
p, dr = sys.argv[1], sys.argv[2]
lines = open(p).read().splitlines()
out = [("client_requirement = '%s'" % dr) if l.startswith("client_requirement") else l for l in lines]
open(p, "w").write("\n".join(out) + "\n")
PY
  say "-- config: engine in the $PLACEMENT; app signature pinned: $DR"
else
  say "-- config: engine in the $PLACEMENT; build is not signed → client signature check OFF for this test"
  say "   (ctl.sock is still owned by $USER_NAME with mode 0600; scripts/install.sh signs and pins it)"
fi
cp "$CFG" "$LOGDIR/config.toml"

# ---------------------------------------------------------------- 4. Application Firewall exception (this run only)
ALF_ADDED=0
if [ -x "$ALF" ] && "$ALF" --getglobalstate 2>/dev/null | grep -q 'enabled'; then
  if ! "$ALF" --listapps 2>/dev/null | grep -q "$BIN/lanloom-dataplane"; then
    "$ALF" --add "$BIN/lanloom-dataplane" >/dev/null 2>&1 && "$ALF" --unblockapp "$BIN/lanloom-dataplane" >/dev/null 2>&1 && ALF_ADDED=1
    say "-- Application Firewall: allowed lanloom-dataplane for this run (hotspot DNS); removed again on exit"
  fi
fi

# ---------------------------------------------------------------- 5. run
BROKER=""
STOP=0
cleanup() {
  trap '' INT TERM
  say ""
  say "-- stopping"
  pkill -TERM -f "$APPBIN" 2>/dev/null
  if [ -n "$BROKER" ] && kill -0 "$BROKER" 2>/dev/null; then
    kill -TERM "$BROKER" 2>/dev/null
    i=0; while kill -0 "$BROKER" 2>/dev/null && [ $i -lt 50 ]; do sleep 0.5; i=$((i+1)); done
    if kill -0 "$BROKER" 2>/dev/null; then
      say "   !! broker did not stop in 25 s; killing it — the next broker start recovers from its journals"
      kill -KILL "$BROKER" 2>/dev/null
    fi
  fi
  pkill -KILL -f "$APPBIN" 2>/dev/null
  if [ -n "$CAPS" ]; then
    kill $CAPS 2>/dev/null; sleep 0.5
    for c in bridge100 phone-link; do
      [ -f "$LOGDIR/$c.pcap" ] && tcpdump -n -tttt -r "$LOGDIR/$c.pcap" > "$LOGDIR/$c.txt" 2>/dev/null
    done
    say "   packet captures decoded: $LOGDIR/bridge100.txt, phone-link.txt ($(wc -l < "$LOGDIR/bridge100.txt" 2>/dev/null | tr -d ' ') LAN packets)"
  fi
  if [ "$ALF_ADDED" = 1 ]; then "$ALF" --remove "$BIN/lanloom-dataplane" >/dev/null 2>&1; say "   firewall exception removed"; fi
  rm -rf "$CFGDIR"
  sleep 1
  say "-- checks"
  fail=0
  check() { if [ "$2" = ok ]; then say "   PASS  $1"; else say "   FAIL  $1 — $2"; fail=1; fi; }
  now="$(fethlist)"; [ "$now" = "$FETH_BEFORE" ] && check "no feth pair left" ok || check "no feth pair left" "before: [$FETH_BEFORE] now: [$now]"
  a="$(pfctl -a com.apple/400.lanloom -s nat 2>/dev/null)$(pfctl -a com.apple/400.lanloom -s rules 2>/dev/null)"
  [ -z "$a" ] && check "pf anchor com.apple/400.lanloom empty" ok || check "pf anchor com.apple/400.lanloom empty" "still has rules"
  k="$(printf 'show State:/Network/Service/dev.lanloom/IPv4\n' | scutil 2>/dev/null)"
  echo "$k" | grep -q 'No such key' && check "no dev.lanloom uplink keys" ok || check "no dev.lanloom uplink keys" "uplink still published"
  case "$(svc_line TetherSource)" in
    "") t=missing ;; \**) t=disabled ;; *) t=enabled ;;
  esac
  if [ "$t" = disabled ] || [ "$t" = "$TS_BEFORE" ]; then check "TetherSource disabled, never deleted ($t)" ok
  else check "TetherSource disabled, never deleted" "now $t (before $TS_BEFORE)"; fi
  if [ -n "$PORT" ]; then
    e="$(ifaddr "$PORT")"
    [ "$e" = "$PORT_BEFORE" ] && check "$PORT address unchanged (${e:-none})" ok || check "$PORT address unchanged" "before ${PORT_BEFORE:-none} now ${e:-none}"
  fi
  f="$(sysctl -n net.inet.ip.forwarding 2>/dev/null)"; [ "$f" = "$FWD_BEFORE" ] && check "ip forwarding restored ($f)" ok || check "ip forwarding restored" "before $FWD_BEFORE now $f"
  s="$(pmset -g 2>/dev/null | awk '/SleepDisabled/{print $2}')"; [ "$s" = "$SLEEP_BEFORE" ] && check "SleepDisabled unchanged (${s:-0})" ok || check "SleepDisabled unchanged" "before $SLEEP_BEFORE now $s"
  w="$(ifconfig awdl0 2>/dev/null | head -1 | grep -q '<UP' && echo up || echo down)"
  if [ "$w" = up ] || [ "$w" = "$AWDL_BEFORE" ]; then check "AirDrop radio given back (awdl0 $w)" ok
  else check "AirDrop radio given back" "awdl0 down (was $AWDL_BEFORE before the run)"; fi
  say "   Mac default route now: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
  [ "$fail" = 0 ] && say "== all clean" || say "== something was left behind (see above); logs: $LOGDIR"
  chown -R "$USER_NAME" "$LOGDIR" 2>/dev/null
}
trap cleanup EXIT
trap 'STOP=1' INT TERM

say "-- starting lanloomd (log: $LOGDIR/broker.log)"
"$BIN/lanloomd" --config "$CFG" >>"$LOGDIR/broker.log" 2>&1 &
BROKER=$!
i=0
until "$BIN/lanloomd" --status --config "$CFG" >/dev/null 2>&1; do
  sleep 0.5; i=$((i+1))
  if ! kill -0 "$BROKER" 2>/dev/null || [ $i -ge 30 ]; then
    say "!! broker did not come up; last log lines:"; tail -20 "$LOGDIR/broker.log" | tee -a "$LOGDIR/router.log"; exit 1
  fi
done
say "-- starting the menu bar app as $USER_NAME"
# Through LaunchServices (`open`), like a normal app launch: notifications and Login Items rely on it.
launchctl asuser "$USER_ID" sudo -u "$USER_NAME" /usr/bin/open -n "$APP" >>"$LOGDIR/app.log" 2>&1
say ""
say ">>> Lanloom is running. Use the menu bar icon (Routing, Repair, Lid-Closed Mode, Stop Routing & Quit)."
say ">>> Phone: USB tethering ON. Ctrl+C here (or Quit in the menu) stops everything and checks the Mac is clean."
say ""
# Proof that the Mac's internet really goes over the USB cable (not Wi-Fi): which interface the default route uses,
# then a 10 MB download through normal routing, counting the bytes that arrive on each interface.
ibytes() { netstat -I "$1" -b 2>/dev/null | awk 'NR==2{print $7}'; }
proof() {
  local ifn="$1" def wifi f0 w0 f1 w1 res df dw
  def="$(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
  wifi="$(networksetup -listallhardwareports 2>/dev/null | awk '/Wi-Fi/{getline; print $2; exit}')"; wifi="${wifi:-en0}"
  say "   PROOF  Mac default route → ${def:-none} (phone link is $ifn, Wi-Fi is $wifi)"
  f0="$(ibytes "$ifn")"; w0="$(ibytes "$wifi")"
  res="$(sudo -u "$USER_NAME" curl -s -o /dev/null --max-time 40 -w '%{http_code} %{size_download} %{speed_download}' \
        'https://speed.cloudflare.com/__down?bytes=10000000' 2>/dev/null)"
  f1="$(ibytes "$ifn")"; w1="$(ibytes "$wifi")"
  df=$(( (${f1:-0} - ${f0:-0}) / 1000000 )); dw=$(( (${w1:-0} - ${w0:-0}) / 1000000 ))
  set -- $res
  if [ "${1:-000}" = 200 ]; then
    say "   PROOF  10 MB download: HTTP 200 at $(( ${3%.*} * 8 / 1000000 )) Mbit/s; bytes in: $ifn ${df} MB, $wifi ${dw} MB"
  else
    say "   PROOF  10 MB download FAILED (curl: ${res:-no response}); bytes in: $ifn ${df} MB, $wifi ${dw} MB"
  fi
  if [ "$def" = "$ifn" ] && [ "$df" -ge 9 ] && [ "$dw" -le 1 ]; then
    say "   PROOF  ✅ the Mac's internet is the USB cable ($ifn), not Wi-Fi"
  elif [ "$dw" -ge 9 ]; then
    say "   PROOF  ❌ the download came over Wi-Fi ($wifi), not USB"
  else
    say "   PROOF  ? inconclusive (see numbers above)"
  fi
}

# Hotspot diagnostics (while Internet Sharing is on): one health line whenever it changes, a full pf / sharing dump
# and packet captures on bridge100 + the phone link, decoded into the log dir at exit.
CAPS=""
lan_health() {
  local fwd pf ours st dns cl natp
  fwd="$(sysctl -n net.inet.ip.forwarding 2>/dev/null)"
  pf="$(pfctl -s info 2>/dev/null | awk '/^Status:/{print $2}')"
  ours="$(pfctl -a com.apple/400.lanloom -s nat 2>/dev/null | grep -c '^nat')"
  st="$(pfctl -s state 2>/dev/null | grep -c '192\.168\.2\.')"
  dns="$(lsof -nP -iUDP@192.168.2.1:53 2>/dev/null | awk 'NR==2{print $1}')"
  cl="$(arp -an -i bridge100 2>/dev/null | grep -vc incomplete)"
  # packets the Lanloom NAT rule has translated out the phone link (0 while clients browse = traffic not reaching it)
  natp="$(pfctl -v -a com.apple/400.lanloom -s nat 2>/dev/null | awk '/^nat /{getline; for(i=1;i<=NF;i++) if($i=="Packets:") print $(i+1); exit}')"
  echo "fwd=$fwd pf=$pf lanloom_nat_rules=$ours hotspot_pkts_via_phone=${natp:-0} client_states=$st dns53=${dns:-none} clients=$cl"
}
lan_dump() {
  local f="$LOGDIR/lan-dump-$(date +%H%M%S).txt" a
  {
    echo "== com.apple.nat"; defaults read /Library/Preferences/SystemConfiguration/com.apple.nat 2>&1
    echo "== ifconfig bridge100"; ifconfig bridge100 2>&1
    echo "== netstat -rn -f inet"; netstat -rn -f inet 2>&1
    echo "== sysctl"; sysctl net.inet.ip.forwarding net.inet.ip.redirect 2>&1
    echo "== pfctl -s info"; pfctl -s info 2>&1
    echo "== pfctl -s nat"; pfctl -s nat 2>&1
    echo "== pfctl -s rules"; pfctl -s rules 2>&1
    echo "== anchors"; pfctl -s Anchors -v 2>&1
    for a in $(pfctl -s Anchors -v 2>/dev/null | grep '^  *com\.apple/'); do
      echo "== anchor $a nat"; pfctl -a "$a" -s nat 2>&1
      echo "== anchor $a rules"; pfctl -a "$a" -s rules 2>&1
    done
    echo "== lsof :53"; lsof -nP -i :53 2>&1
    echo "== arp bridge100"; arp -an -i bridge100 2>&1
    echo "== dhcpd_leases"; cat /var/db/dhcpd_leases 2>&1
  } > "$f" 2>&1
  say "   LAN    dump written: $f"
}
start_caps() {
  [ -n "$CAPS" ] && return
  tcpdump -n -i bridge100 -s 200 -U -c 20000 -w "$LOGDIR/bridge100.pcap" 'not port 5353 and not arp' >/dev/null 2>&1 &
  CAPS="$!"
  tcpdump -n -i "$1" -s 200 -U -c 20000 -w "$LOGDIR/phone-link.pcap" 'not port 5353' >/dev/null 2>&1 &
  CAPS="$CAPS $!"
  say "   LAN    capturing packets on bridge100 and $1 (saved in the log dir)"
}

last=""
proved=""
lastlan=""
sleep 2
while [ "$STOP" = 0 ]; do
  if ! kill -0 "$BROKER" 2>/dev/null; then say "!! broker exited (see broker.log)"; break; fi
  line="$("$BIN/lanloomd" --status --config "$CFG" 2>/dev/null)"
  if ! pgrep -f "$APPBIN" >/dev/null 2>&1; then
    # "Stop Routing & Quit" → the broker stops: finish and check. "Close Menu Icon" → routing keeps running.
    case "$line" in
      state=off*) say "-- routing stopped from the menu"; break ;;
      *) [ -z "${app_gone:-}" ] && say "-- menu icon closed; routing keeps running (Ctrl+C here to stop)"; app_gone=1 ;;
    esac
  fi
  if [ "$line" != "$last" ]; then say "[$(date +%H:%M:%S)] $line"; last="$line"; fi
  # Prove it each time the phone uplink (re)appears.
  case "$line" in
    *"mac_uplink=phone"*)
      ifn="$(echo "$line" | sed -n 's/.*phone=\[\([a-z0-9]*\) .*/\1/p')"
      if [ -n "$ifn" ] && [ "$proved" != "$ifn" ]; then sleep 2; proof "$ifn"; proved="$ifn"; fi ;;
    *) proved="" ;;
  esac
  case "$line" in
    *"bridge up"*)
      ifn="$(echo "$line" | sed -n 's/.*phone=\[\([a-z0-9]*\) .*/\1/p')"
      start_caps "${ifn:-feth0}"
      h="$(lan_health)"
      if [ "$h" != "$lastlan" ]; then
        say "   LAN    $h"
        [ -z "$lastlan" ] && lan_dump
        lastlan="$h"
      fi ;;
    *) lastlan="" ;;
  esac
  sleep 2 &
  wait $! 2>/dev/null
done
exit 0
