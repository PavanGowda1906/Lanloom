#!/bin/bash
# Guided install of Lanloom for daily use (zero sudo afterwards). Run as YOURSELF (not with sudo): it signs in your
# login keychain and asks for sudo only for the steps that need root.
#
#     scripts/install.sh               install / update
#     scripts/install.sh --uninstall   remove the app, daemons, login item and firewall exception (config kept;
#                                      TetherSource stays, disabled — it is never deleted)
#
# Steps (each prints what it does):
#   1. code-signing identity "Lanloom Local Dev" (self-signed, login keychain; created if missing)
#   2. build + sign build/Lanloom.app (scripts/make-app.sh with SIGN_ID)
#   3. pin the app's designated requirement (certificate leaf hash) in the broker config, require_signature = true
#   4. install /Applications/Lanloom.app, "/Library/Application Support/Lanloom/config.toml"
#   5. allow lanloom-dataplane in the Application Firewall (hotspot clients' DNS)
#   6. broker daemon: Path 1 SMAppService (needs your approval in Login Items); if macOS refuses the self-signed
#      daemon, Path 3: admin-installed LaunchDaemon under /Library (same binaries, copied)
#   7. Launch at Login for the app, start it, verify the broker answers and the app holds the lease
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SIGN_ID="${SIGN_ID:-Lanloom Local Dev}"
# LANLOOM_* overrides exist only for the offline dry run (stubbed tools); never needed for a real install.
DEST="${LANLOOM_DEST:-/Applications/Lanloom.app}"
SUP="${LANLOOM_SUP:-/Library/Application Support/Lanloom}"
LD="${LANLOOM_LAUNCHDAEMONS:-/Library/LaunchDaemons}"
MAKE_APP="${LANLOOM_MAKE_APP:-$ROOT/scripts/make-app.sh}"
CONF="$SUP/config.toml"
P3BIN="$SUP/bin"
ALF=/usr/libexec/ApplicationFirewall/socketfilterfw
KC="$HOME/Library/Keychains/login.keychain-db"
TS="$(date +%Y%m%d-%H%M%S)"
LOGDIR="${LANLOOM_LOG_ROOT:-$(cd "$ROOT/.." && pwd)/logs}/install-$TS"

[ "$(id -u)" != 0 ] || { echo "run as yourself (not sudo): $0 — it asks for sudo when needed"; exit 1; }
mkdir -p "$LOGDIR"
say() { echo "$*" | tee -a "$LOGDIR/install.log"; }
die() { say "!! $*"; say "   log: $LOGDIR/install.log"; exit 1; }
ask() { local a; printf '%s [y/N] ' "$1"; read -r a || a=""; [ "$a" = y ] || [ "$a" = Y ]; }
status_ok() { "$1" --status >/dev/null 2>&1; }
quit_app() {
  osascript -e 'tell application id "dev.lanloom.app" to quit' >/dev/null 2>&1
  sleep 1; pkill -x Lanloom 2>/dev/null; true
}
path3_installed() { [ -f "$LD/dev.lanloom.broker.plist" ]; }

# ------------------------------------------------------------------------------------------- uninstall
if [ "${1:-}" = --uninstall ]; then
  say "== Lanloom uninstall ($TS)"
  sudo -v || die "sudo needed"
  quit_app
  if [ -x "$DEST/Contents/MacOS/Lanloom" ]; then
    "$DEST/Contents/MacOS/Lanloom" --login unregister 2>&1 | tee -a "$LOGDIR/install.log"
    "$DEST/Contents/MacOS/Lanloom" --daemon unregister 2>&1 | tee -a "$LOGDIR/install.log"
  fi
  for l in dev.lanloom.broker dev.lanloom.verify-power; do
    if [ -f "$LD/$l.plist" ]; then
      sudo launchctl bootout "system/$l" 2>/dev/null
      sudo rm -f "$LD/$l.plist"
      say "   removed Path 3 daemon $l"
    fi
  done
  for b in "$DEST/Contents/Resources/bin/lanloom-dataplane" "$P3BIN/lanloom-dataplane"; do
    sudo "$ALF" --remove "$b" >/dev/null 2>&1
  done
  sudo rm -rf "$P3BIN" "$DEST"
  say "   removed $DEST and $P3BIN (the broker's stop already disabled TetherSource and restored en11)"
  say "   kept: $CONF and /var/db/lanloom (delete by hand if you want them gone)"
  exit 0
fi

say "== Lanloom install ($TS) — log: $LOGDIR/install.log"
if launchctl print-disabled system 2>/dev/null | grep -q '"com.user.macnat" => enabled'; then
  say "!! com.user.macnat is still enabled at boot: it replaces pf on reboot. Run first:  sudo scripts/retire-legacy.sh"
  ask "   Continue anyway?" || exit 1
fi

# ------------------------------------------------------------------------------------------- 1. identity
say "-- 1. code-signing identity \"$SIGN_ID\""
if security find-identity -p codesigning "$KC" 2>/dev/null | grep -q "\"$SIGN_ID\""; then
  say "   found in your login keychain"
else
  say "   not found: creating a self-signed code-signing certificate (10 years) in your login keychain"
  T="$(mktemp -d)"
  cat > "$T/cs.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $SIGN_ID
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
EOF
  PW="$(LC_ALL=C tr -dc A-Za-z0-9 </dev/urandom | head -c 24)"
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -keyout "$T/key.pem" -out "$T/cert.pem" -config "$T/cs.cnf" >/dev/null 2>&1 \
    && /usr/bin/openssl pkcs12 -export -inkey "$T/key.pem" -in "$T/cert.pem" -name "$SIGN_ID" -out "$T/id.p12" -passout "pass:$PW" \
    && security import "$T/id.p12" -k "$KC" -P "$PW" -T /usr/bin/codesign >/dev/null \
    || { rm -rf "$T"; die "could not create the identity"; }
  say "   imported. Trusting it for code signing (optional; macOS may ask for your password):"
  security add-trusted-cert -p codeSign -k "$KC" "$T/cert.pem" 2>&1 | tee -a "$LOGDIR/install.log" \
    || say "   (not trusted — fine: the broker pins this exact certificate, not a trust chain)"
  rm -rf "$T"
  security find-identity -p codesigning "$KC" | grep -q "\"$SIGN_ID\"" || die "identity not visible after import"
fi

# ------------------------------------------------------------------------------------------- 2. build + sign
say "-- 2. build and sign build/Lanloom.app"
SIGN_ID="$SIGN_ID" "$MAKE_APP" >>"$LOGDIR/build.log" 2>&1 || { tail -30 "$LOGDIR/build.log"; die "build failed (log: $LOGDIR/build.log)"; }
APP="${LANLOOM_BUILT_APP:-$ROOT/build/Lanloom.app}"
codesign --verify --deep --strict "$APP" || die "signature does not verify"
DR="$(codesign -d -r- "$APP" 2>&1 | sed -n 's/^designated => //p')"
case "$DR" in
  *"certificate leaf = H\""*|*"certificate root = H\""*) say "   designated requirement: $DR" ;;
  *) die "unexpected designated requirement (not pinned to a certificate): $DR" ;;
esac

# ------------------------------------------------------------------------------------------- 3+4. install
say "-- 3. install $DEST and $CONF (sudo)"
sudo -v || die "sudo needed"
quit_app
sudo ditto "$APP" "$DEST" || die "copy to /Applications failed"
codesign --verify --deep --strict "$DEST" || die "installed copy does not verify"
TMPC="$(mktemp)"
# deploy/config.local.toml (not in git: your own serials, never_use, …) wins over the example
BASECFG="$ROOT/deploy/config.example.toml"; [ -f "$ROOT/deploy/config.local.toml" ] && BASECFG="$ROOT/deploy/config.local.toml"
/usr/bin/python3 - "$BASECFG" "$TMPC" "$DR" <<'PY'
import sys
src, dst, dr = sys.argv[1:4]
out = []
for l in open(src).read().splitlines():
    if l.startswith("client_requirement"):
        l = "client_requirement = '%s'   # pinned by scripts/install.sh" % dr
    elif l.startswith("require_signature"):
        l = "require_signature = true"
    out.append(l)
open(dst, "w").write("\n".join(out) + "\n")
PY
sudo mkdir -p "$SUP"
if [ -f "$CONF" ]; then
  sudo cp "$CONF" "$CONF.bak-$TS"
  say "   existing config backed up: $CONF.bak-$TS (your [phone]/[lan] edits: merge them back if you had any)"
fi
sudo install -m 0644 -o root -g wheel "$TMPC" "$CONF" && rm -f "$TMPC"
say "   config: engine in the data plane, mutating IPC only from the app signed with this certificate"

# ------------------------------------------------------------------------------------------- 5. firewall
if "$ALF" --getglobalstate 2>/dev/null | grep -q enabled; then
  sudo "$ALF" --add "$DEST/Contents/Resources/bin/lanloom-dataplane" >/dev/null 2>&1
  sudo "$ALF" --unblockapp "$DEST/Contents/Resources/bin/lanloom-dataplane" >/dev/null 2>&1
  say "-- 5. Application Firewall: lanloom-dataplane allowed (hotspot DNS on 192.168.2.1)"
fi

# ------------------------------------------------------------------------------------------- 6. daemon
BROKERBIN="$DEST/Contents/Resources/bin/lanloomd"
wait_broker() { local i=0; while [ $i -lt "$1" ]; do status_ok "$BROKERBIN" && return 0; sleep 1; i=$((i+1)); done; return 1; }
say "-- 6. broker daemon"
if path3_installed; then
  say "   Path 3 daemon already installed: updating its binaries"
  sudo mkdir -p "$P3BIN" && sudo ditto "$DEST/Contents/Resources/bin" "$P3BIN"
  sudo launchctl kickstart -k system/dev.lanloom.broker >/dev/null 2>&1
  wait_broker 15 || die "broker did not answer after update (sudo tail /var/log/lanloomd.log)"
  [ -x "$ALF" ] && sudo "$ALF" --add "$P3BIN/lanloom-dataplane" >/dev/null 2>&1 && sudo "$ALF" --unblockapp "$P3BIN/lanloom-dataplane" >/dev/null 2>&1
  MODE="Path 3 (LaunchDaemon in /Library)"
else
  MODE=""
  say "   Path 1: SMAppService (the daemon runs the signed binary inside /Applications/Lanloom.app)"
  if "$DEST/Contents/MacOS/Lanloom" --daemon status 2>&1 | grep -q 'broker.plist: .*status: enabled'; then
    # Update: the running broker still executes the old bundle's binary.
    sudo launchctl kickstart -k system/dev.lanloom.broker >/dev/null 2>&1
  fi
  "$DEST/Contents/MacOS/Lanloom" --daemon register 2>&1 | tee -a "$LOGDIR/install.log"
  if "$DEST/Contents/MacOS/Lanloom" --daemon status 2>&1 | grep -q requiresApproval; then
    say "   → approve \"Lanloom\" in System Settings › General › Login Items › Allow in the Background"
    open "x-apple.systempreferences:com.apple.LoginItems-Settings.extension" 2>/dev/null
    printf '   press Enter after approving… '; read -r _ || true
  fi
  if "$DEST/Contents/MacOS/Lanloom" --daemon status 2>&1 | grep -q 'broker.plist: .*status: enabled' && wait_broker 20; then
    MODE="Path 1 (SMAppService)"
  else
    say "   Path 1 did not bring the broker up. launchd says:"
    log show --last 3m --style compact --predicate 'process == "launchd" OR process == "smd" OR subsystem == "com.apple.xpc.launchd"' 2>/dev/null \
      | grep -i lanloom | tail -8 | sed 's/^/     /' | tee -a "$LOGDIR/install.log"
    say "   Falling back to Path 3 (admin-installed LaunchDaemon)."
    "$DEST/Contents/MacOS/Lanloom" --daemon unregister >/dev/null 2>&1
    sudo mkdir -p "$P3BIN" && sudo ditto "$DEST/Contents/Resources/bin" "$P3BIN" || die "copy binaries failed"
    sudo /bin/bash -c "cat > '$LD/dev.lanloom.broker.plist'" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.lanloom.broker</string>
  <key>ProgramArguments</key><array>
    <string>$P3BIN/lanloomd</string><string>--config</string><string>$CONF</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>/var/log/lanloomd.log</string>
  <key>StandardOutPath</key><string>/var/log/lanloomd.log</string>
</dict></plist>
EOF
    sudo /bin/bash -c "cat > '$LD/dev.lanloom.verify-power.plist'" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.lanloom.verify-power</string>
  <key>ProgramArguments</key><array>
    <string>$P3BIN/lanloomd</string><string>--verify-power</string><string>--config</string><string>$CONF</string>
  </array>
  <key>StartCalendarInterval</key><array>
    <dict><key>Minute</key><integer>0</integer></dict><dict><key>Minute</key><integer>10</integer></dict>
    <dict><key>Minute</key><integer>20</integer></dict><dict><key>Minute</key><integer>30</integer></dict>
    <dict><key>Minute</key><integer>40</integer></dict><dict><key>Minute</key><integer>50</integer></dict>
  </array>
  <key>StandardErrorPath</key><string>/var/log/lanloomd.log</string>
</dict></plist>
EOF
    for l in dev.lanloom.broker dev.lanloom.verify-power; do
      sudo chown root:wheel "$LD/$l.plist" && sudo chmod 644 "$LD/$l.plist"
      plutil -lint "$LD/$l.plist" >/dev/null || die "bad plist $l"
      sudo launchctl bootstrap system "$LD/$l.plist" 2>&1 | tee -a "$LOGDIR/install.log"
    done
    if "$ALF" --getglobalstate 2>/dev/null | grep -q enabled; then
      sudo "$ALF" --add "$P3BIN/lanloom-dataplane" >/dev/null 2>&1; sudo "$ALF" --unblockapp "$P3BIN/lanloom-dataplane" >/dev/null 2>&1
    fi
    wait_broker 20 || die "broker did not start under Path 3 either (sudo tail /var/log/lanloomd.log)"
    MODE="Path 3 (LaunchDaemon in /Library)"
  fi
fi
say "   broker running via $MODE"

# ------------------------------------------------------------------------------------------- 7. app
say "-- 7. Launch at Login + start the app"
"$DEST/Contents/MacOS/Lanloom" --login register 2>&1 | tee -a "$LOGDIR/install.log"
open "$DEST"
i=0; held=0
while [ $i -lt 15 ]; do
  "$BROKERBIN" --status 2>/dev/null | grep -q 'lease=held' && { held=1; break; }
  sleep 1; i=$((i+1))
done
say "   $("$BROKERBIN" --status 2>&1)"
[ "$held" = 1 ] || say "   !! the app has not taken the lease yet (menu bar icon: 'broker offline'? signature mismatch shows as Unauthorized in the Status window)"
say ""
say "== Installed: $DEST, broker via $MODE, Launch at Login on."
say "   Daily use needs no sudo: the menu bar icon controls everything; after a reboot the broker starts at boot and"
say "   the app at login, then routing resumes on its own. Uninstall: scripts/install.sh --uninstall"
