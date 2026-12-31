#!/bin/bash
# Retire the old tethering helpers so they can never wipe pf or kill Wi-Fi on boot/sleep again.
#
#     sudo scripts/retire-legacy.sh
#
# Asks before every change and writes an exact undo script first:
#   1. com.user.macnat (LaunchDaemon, runs /usr/local/bin/enable-nat.sh at boot: `pfctl -E -f -` with one NAT rule,
#      which replaces the whole pf ruleset and removes the com.apple hooks Internet Sharing and Lanloom need)
#      → `launchctl bootout` + `launchctl disable` (plist and script are left in place, untouched).
#   2. sleepwatcher (Homebrew service, label homebrew.mxcl.sleepwatcher or sh.brew.sleepwatcher) and its
#      ~/.sleep / ~/.wakeup hooks → service disabled, hooks renamed to *.lanloom-retired-<time>.
#   3. AndroidTether (LaunchDaemon com.hakansaglam.android-tether, `android-tether --watch` as root at boot): a second
#      userspace RNDIS driver. It grabs the phone's tethering interface whenever it sees it (at boot, and again right
#      after Lanloom connects), makes its own utun the Mac's route and overrides DNS; while it holds the phone,
#      Lanloom cannot connect and hotspot devices have no internet → `launchctl bootout` + `launchctl disable`
#      (the app and plist are left in place, untouched).
# Nothing else is touched. Undo: sudo <log dir>/undo.sh
# Set ASSUME_YES=1 to confirm every prompt without reading stdin (non-interactive runs).
set -u
[ "$(id -u)" = 0 ] || { echo "run with sudo: sudo $0"; exit 1; }
USER_NAME="${SUDO_USER:-}"
[ -n "$USER_NAME" ] && [ "$USER_NAME" != root ] || { echo "run via sudo from your own account (SUDO_USER is needed)"; exit 1; }
USER_ID="$(id -u "$USER_NAME")"
USER_HOME="$(dscl . -read "/Users/$USER_NAME" NFSHomeDirectory 2>/dev/null | awk '{print $2}')"
[ -n "$USER_HOME" ] || USER_HOME="/Users/$USER_NAME"
TS="$(date +%Y%m%d-%H%M%S)"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LOGDIR="${LANLOOM_LOG_ROOT:-$(cd "$ROOT/.." && pwd)/logs}/retire-legacy-$TS"
mkdir -p "$LOGDIR"
UNDO="$LOGDIR/undo.sh"
UNDO_LINES=""
write_undo() { { printf '#!/bin/bash\n# Undo scripts/retire-legacy.sh run %s (run with sudo). Steps run in reverse order.\nset -u\n' "$TS"; printf '%s\n' "$UNDO_LINES"; echo 'echo "undo done"'; } > "$UNDO"; chmod 755 "$UNDO"; }
add_undo() { UNDO_LINES="$1
$UNDO_LINES"; write_undo; }
write_undo
# Prompts default to No. Set ASSUME_YES=1 (e.g. for a non-interactive shell that can't type at the prompt) to
# confirm every change without asking; the prompt text is still printed so the log records what was confirmed.
ask() {
  if [ "${ASSUME_YES:-}" = 1 ]; then printf '%s [y/N] yes (ASSUME_YES)\n' "$1" | tee -a "$LOGDIR/run.log"; return 0; fi
  local a; printf '%s [y/N] ' "$1"; read -r a || a=""; [ "$a" = y ] || [ "$a" = Y ];
}
say() { echo "$*" | tee -a "$LOGDIR/run.log"; }
changed=0

say "== Lanloom: retire legacy helpers ($TS)"
say "   log + undo: $LOGDIR"

# ---- 1. com.user.macnat
MACNAT_PLIST=/Library/LaunchDaemons/com.user.macnat.plist
if [ -f "$MACNAT_PLIST" ]; then
  if launchctl print-disabled system 2>/dev/null | grep -q '"com.user.macnat" => disabled'; then
    say "1. com.user.macnat: already disabled — nothing to do"
  else
    say "1. com.user.macnat is ENABLED at boot. It runs:"
    sed 's/^/      | /' /usr/local/bin/enable-nat.sh 2>/dev/null | head -30 | tee -a "$LOGDIR/run.log"
    say "   It loads a one-rule pf ruleset (pfctl -f -), which drops the com.apple anchors Internet Sharing needs."
    if ask "   Disable com.user.macnat (bootout now + disable at boot; files kept)?"; then
      loaded=0; launchctl print system/com.user.macnat >/dev/null 2>&1 && loaded=1
      # add_undo prepends: added last = runs first (enable, then bootstrap)
      [ "$loaded" = 1 ] && add_undo "launchctl bootstrap system $MACNAT_PLIST 2>/dev/null || true  # (it runs enable-nat.sh again!)"
      add_undo "launchctl enable system/com.user.macnat"
      [ "$loaded" = 1 ] && launchctl bootout system/com.user.macnat 2>&1 | tee -a "$LOGDIR/run.log"
      launchctl disable system/com.user.macnat
      if launchctl print-disabled system | grep -q '"com.user.macnat" => disabled'; then
        say "   done: com.user.macnat disabled"; changed=1
      else
        say "   !! could not confirm it is disabled"
      fi
    else
      say "   skipped"
    fi
  fi
else
  say "1. com.user.macnat: not installed — nothing to do"
fi

# ---- 2. sleepwatcher (Homebrew service) + hooks
found_sw=0
for label in homebrew.mxcl.sleepwatcher sh.brew.sleepwatcher; do
  for dom in "gui/$USER_ID" system; do
    plist=""
    case "$dom" in
      system) [ -f "/Library/LaunchDaemons/$label.plist" ] && plist="/Library/LaunchDaemons/$label.plist" ;;
      *) [ -f "$USER_HOME/Library/LaunchAgents/$label.plist" ] && plist="$USER_HOME/Library/LaunchAgents/$label.plist" ;;
    esac
    loaded=0; launchctl print "$dom/$label" >/dev/null 2>&1 && loaded=1
    [ -z "$plist" ] && [ "$loaded" = 0 ] && continue
    found_sw=1
    if launchctl print-disabled "$dom" 2>/dev/null | grep -q "\"$label\" => disabled" && [ "$loaded" = 0 ]; then
      say "2. $dom/$label: already disabled"
      continue
    fi
    say "2. sleepwatcher service $dom/$label (plist: ${plist:-none}, loaded: $loaded)"
    if ask "   Disable it (bootout + disable; plist kept)?"; then
      [ "$loaded" = 1 ] && [ -n "$plist" ] && add_undo "launchctl bootstrap $dom '$plist' 2>/dev/null || true"
      add_undo "launchctl enable $dom/$label"
      [ "$loaded" = 1 ] && launchctl bootout "$dom/$label" 2>&1 | tee -a "$LOGDIR/run.log"
      launchctl disable "$dom/$label"
      say "   done"; changed=1
    else
      say "   skipped"
    fi
  done
done
[ "$found_sw" = 0 ] && say "2. sleepwatcher: no service installed or loaded — nothing to do"

hooks_found=0
for hook in .sleep .wakeup; do
  f="$USER_HOME/$hook"
  if [ -e "$f" ]; then
    hooks_found=1
    say "   hook $f exists:"
    sed 's/^/      | /' "$f" | head -20 | tee -a "$LOGDIR/run.log"
    if ask "   Rename it to $hook.lanloom-retired-$TS (so nothing runs it on sleep/wake)?"; then
      mv "$f" "$f.lanloom-retired-$TS"
      add_undo "mv '$f.lanloom-retired-$TS' '$f'"
      say "   renamed"; changed=1
    fi
  fi
done
[ "$hooks_found" = 0 ] && say "   no ~/.sleep or ~/.wakeup hooks — nothing to do"

# ---- 3. AndroidTether (a second RNDIS driver that takes the phone away from Lanloom)
AT_LABEL=com.hakansaglam.android-tether
AT_PLIST=/Library/LaunchDaemons/$AT_LABEL.plist
at_loaded=0; launchctl print "system/$AT_LABEL" >/dev/null 2>&1 && at_loaded=1
if [ ! -f "$AT_PLIST" ] && [ "$at_loaded" = 0 ]; then
  say "3. AndroidTether: not installed — nothing to do"
elif launchctl print-disabled system 2>/dev/null | grep -q "\"$AT_LABEL\" => disabled" && [ "$at_loaded" = 0 ]; then
  say "3. AndroidTether: already disabled — nothing to do"
else
  say "3. AndroidTether runs at boot as root (loaded: $at_loaded):"
  sed -n '/ProgramArguments/,/<\/array>/p' "$AT_PLIST" 2>/dev/null | sed 's/^/      | /' | tee -a "$LOGDIR/run.log"
  say "   It opens the phone's USB tethering whenever it sees it, so Lanloom cannot keep its link, and it"
  say "   replaces the Mac's route and DNS with its own (utun). Only one program can drive the phone."
  if ask "   Disable AndroidTether (bootout now + disable at boot; app and plist kept)?"; then
    [ "$at_loaded" = 1 ] && add_undo "launchctl bootstrap system $AT_PLIST 2>/dev/null || true"
    add_undo "launchctl enable system/$AT_LABEL"
    [ "$at_loaded" = 1 ] && launchctl bootout "system/$AT_LABEL" 2>&1 | tee -a "$LOGDIR/run.log"
    launchctl disable "system/$AT_LABEL"
    if launchctl print-disabled system | grep -q "\"$AT_LABEL\" => disabled"; then
      say "   done: AndroidTether disabled"; changed=1
      sleep 2
      if netstat -rn -f inet 2>/dev/null | grep -qE '^(0/1|128\.0/1) .*utun'; then
        say "   !! a split default route via utun is still there (AndroidTether's?):"
        netstat -rn -f inet | grep -E '^(0/1|128\.0/1) ' | sed 's/^/      | /' | tee -a "$LOGDIR/run.log"
        say "   unplug and replug the phone, or restart the Mac, to clear it"
      else
        say "   its utun route is gone"
      fi
      # it publishes State:/Network/Service/android-tether/* (global DNS override) while connected
      if printf 'list State:/Network/Service/android-tether/.*\n' | scutil 2>/dev/null | grep -q 'subKey'; then
        say "   !! its DNS/network entries are still published (State:/Network/Service/android-tether/*):"
        say "   unplug and replug the phone, or restart the Mac, to clear them"
      else
        say "   its DNS override is gone"
      fi
    else
      say "   !! could not confirm it is disabled"
    fi
  else
    say "   skipped (Lanloom will show \"The phone is in use by AndroidTether\" whenever it holds the phone)"
  fi
fi

chown -R "$USER_NAME" "$LOGDIR" 2>/dev/null
say ""
if [ "$changed" = 1 ]; then
  say "Retired. Undo everything with:  sudo $UNDO"
else
  say "Nothing changed."
fi
say "pf right now (the com.apple hooks Lanloom needs):"
pfctl -s nat 2>/dev/null | grep -E 'com\.apple' | sed 's/^/   /' | tee -a "$LOGDIR/run.log"
pfctl -s nat 2>/dev/null | grep -q 'nat-anchor "com.apple/\*"' || say "   !! hooks missing (an old script replaced the ruleset). Lanloom's menu › Restore Stock pf Ruleset… fixes it (saves the current one first)."
