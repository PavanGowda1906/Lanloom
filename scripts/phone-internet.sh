#!/bin/bash
# Use the phone's internet over USB on this Mac (browser, apps), until Ctrl+C.
#     sudo scripts/phone-internet.sh
# Phone: USB tethering ON (hotspot can be off). Nothing is saved in System Settings; Ctrl+C (or closing the
# window) puts the Mac's internet back exactly as it was. Log: ${LANLOOM_LOG_ROOT:-$HOME/lanloom-logs}/phone-internet-<time>.log
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROBE="$ROOT/target/release/examples/phone_link_probe"
LOG="${LANLOOM_LOG_ROOT:-$HOME/lanloom-logs}/phone-internet-$(date +%Y%m%d-%H%M%S).log"
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
[ -x "$PROBE" ] || { echo "missing $PROBE (cargo build --release -p backend-macos --example phone_link_probe)"; exit 1; }
mkdir -p "$(dirname "$LOG")"
echo "Starting phone internet over USB… (Ctrl+C to stop)"
# Ctrl+C must reach only the probe: tee/grep ignore SIGINT and drain its last lines when it exits, so its teardown
# never writes into a dead pipe (2026-12-08 leak). The script's own handler (not an ignore) is reset on exec.
trap 'true' INT
"$PROBE" online "${LANLOOM_PHONE_SERIAL:?set LANLOOM_PHONE_SERIAL to the USB serial of the phone}" 2>&1 | (trap '' INT; exec tee "$LOG") \
  | (trap '' INT; exec grep --line-buffered -E '>>>|swept|removed|open phone link|needs root|not found|closed|close:')
trap - INT
echo
echo "Stopped. Mac's internet now goes via: $(route -n get default 2>/dev/null | awk '/interface:/{print $2}')"
[ -n "${SUDO_USER:-}" ] && chown "$SUDO_USER" "$LOG"
echo "log: $LOG"
