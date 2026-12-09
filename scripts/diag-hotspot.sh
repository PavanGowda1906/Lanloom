#!/bin/bash
# Read-only hotspot diagnosis, run in a second terminal while router.sh (or the installed Lanloom) is running with
# Internet Sharing on:
#
#     sudo scripts/diag-hotspot.sh
#
# Dumps every pf anchor (Lanloom's and Internet Sharing's) with per-rule counters, the NAT/state table for hotspot
# clients, tests Lanloom's DNS forwarder, then captures 30 s of traffic while you load a page on the client, and
# dumps the counters again so the rule that drops the client's traffic shows up. Changes nothing.
set -u
[ "$(id -u)" = 0 ] || { echo "run with sudo: sudo $0"; exit 1; }
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TS="$(date +%Y%m%d-%H%M%S)"
OUT="$(cd "$ROOT/.." && pwd)/logs/diag-hotspot-$TS"
mkdir -p "$OUT"
PHONE_IF="$(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"

anchors() { pfctl -s Anchors -v 2>/dev/null | sed 's/^ *//' | grep -v '^$'; }
dump_rules() {
  echo "== main nat"; pfctl -v -s nat 2>/dev/null
  echo "== main rules"; pfctl -v -s rules 2>/dev/null
  for a in $(anchors); do
    echo "== anchor $a nat"; pfctl -v -a "$a" -s nat 2>/dev/null
    echo "== anchor $a rules"; pfctl -v -a "$a" -s rules 2>/dev/null
    echo "== anchor $a tables"
    for t in $(pfctl -a "$a" -s Tables 2>/dev/null); do echo "-- <$t>"; pfctl -a "$a" -t "$t" -T show 2>/dev/null; done
  done
}

echo "== Lanloom hotspot diagnosis ($TS) → $OUT"
{
  echo "== default route via $PHONE_IF"; netstat -rn -f inet
  echo "== sysctl"; sysctl net.inet.ip.forwarding
  echo "== pf info"; pfctl -s info
  echo "== com.apple.nat"; defaults read /Library/Preferences/SystemConfiguration/com.apple.nat
  echo "== bridge100"; ifconfig bridge100
  echo "== arp bridge100"; arp -an -i bridge100
  echo "== lsof :53 / :5354"; lsof -nP -i :53 -i :5354
} > "$OUT/system.txt" 2>&1
dump_rules > "$OUT/rules-before.txt" 2>&1
pfctl -s state 2>/dev/null | grep '192\.168\.2\.' > "$OUT/states-before.txt"

echo "-- DNS forwarder self-test (Lanloom on 192.168.2.1:5354, mDNSResponder on :53):"
for p in 5354 53; do
  r="$(dig +time=3 +tries=1 +short -p $p @192.168.2.1 example.com A 2>&1 | head -2 | tr '\n' ' ')"
  echo "   port $p → ${r:-no answer}" | tee -a "$OUT/system.txt"
done

echo ""
echo ">>> Capturing 30 s. NOW, on the iPhone (connected to the Mac's hotspot): open http://1.1.1.1 and then"
echo ">>> https://example.com in Safari, and pull to refresh a couple of times."
tcpdump -n -i bridge100 -s 200 -U -w "$OUT/bridge100.pcap" 'not port 5353 and not arp' >/dev/null 2>&1 &
c1=$!
[ -n "$PHONE_IF" ] && { tcpdump -n -i "$PHONE_IF" -s 200 -U -w "$OUT/phone-link.pcap" 'not port 5353' >/dev/null 2>&1 & }
c2=$!
for i in 30 25 20 15 10 5; do printf '   %s s…\r' "$i"; sleep 5; done
kill $c1 $c2 2>/dev/null; sleep 1
echo ""
dump_rules > "$OUT/rules-after.txt" 2>&1
pfctl -s state 2>/dev/null | grep '192\.168\.2\.' > "$OUT/states-after.txt"
tcpdump -n -tttt -r "$OUT/bridge100.pcap" > "$OUT/bridge100.txt" 2>/dev/null
[ -f "$OUT/phone-link.pcap" ] && tcpdump -n -tttt -r "$OUT/phone-link.pcap" > "$OUT/phone-link.txt" 2>/dev/null
chown -R "${SUDO_USER:-root}" "$OUT" 2>/dev/null
echo "   client packets seen on bridge100: $(grep -c '192\.168\.2\.[0-9]*\.[0-9]* >' "$OUT/bridge100.txt" 2>/dev/null)"
echo "   hotspot NAT/rdr states: before $(wc -l < "$OUT/states-before.txt" | tr -d ' '), after $(wc -l < "$OUT/states-after.txt" | tr -d ' ')"
echo "== done. Output: $OUT"
