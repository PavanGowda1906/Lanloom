#!/bin/bash
# Guided install of Lanloom for daily use (zero sudo afterwards). Run as YOURSELF (not with sudo): it signs in your
# login keychain and asks for sudo only for the steps that need root.
#
#     scripts/install.sh               install / update
#     scripts/install.sh --uninstall   remove the app, daemons, login item and firewall exception (config kept;
#                                      TetherSource stays, disabled — it is never deleted)
#
# Steps (each prints what it does):
#   1. code-signing identity "Lanloom Local Dev" (self-signed) in a root-only keychain under
#      "/Library/Application Support/Lanloom/signing" (created if missing). Its private key is never in your login
#      keychain: a program running as you cannot sign as Lanloom and pass the broker's check.
#   2. build build/Lanloom.app (scripts/make-app.sh), then sign it with sudo codesign from that keychain
#   3. pin the app's designated requirement (certificate leaf hash) in the broker config, require_signature = true.
#      An installed config keeps its other settings; the new service checks the file before anything is replaced
#   4. install /Applications/Lanloom.app (owned by root), "/Library/Application Support/Lanloom/config.toml"
#   5. allow lanloom-dataplane in the Application Firewall (hotspot clients' DNS)
#   6. broker daemon: Path 1 SMAppService (needs your approval in Login Items); if macOS refuses the self-signed
#      daemon, Path 3: admin-installed LaunchDaemon under /Library (same binaries, copied)
#   7. Launch at Login for the app, start it, verify the broker answers and the app holds the lease
#
# An update that does not start is undone: the version that was installed before is put back (Path 3 installs).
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
SIGNDIR="${LANLOOM_SIGNDIR:-$SUP/signing}"   # root:wheel 0700
SKC="$SIGNDIR/lanloom-signing.keychain-db"
SKPW="$SIGNDIR/keychain-password"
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
# Root-owned copies: the broker runs these as root, so nothing running as you may be able to replace them.
own_root() { sudo chown -R root:wheel "$1" && sudo chmod -R go-w "$1"; }
# Sign inside-out (as make-app.sh does) with the root-only identity; hardened runtime, no entitlements.
sign_root() {
  local app="$1" kpw
  kpw="$(sudo cat "$SKPW")" && sudo security unlock-keychain -p "$kpw" "$SKC" || return 1
  for f in "$app/Contents/Resources/bin/lanloomd" "$app/Contents/Resources/bin/lanloom-dataplane"; do
    sudo codesign -f -s "$SIGN_ID" --keychain "$SKC" --options runtime --timestamp=none "$f" || return 1
  done
  sudo codesign -f -s "$SIGN_ID" --keychain "$SKC" --options runtime --timestamp=none --identifier dev.lanloom.app "$app" || return 1
  # codesign ran as root: hand the build tree back so the next build can replace it
  sudo chown -R "$(id -u):$(id -g)" "$app"
}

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
  say "   removed $DEST and $P3BIN (the service undid its own network changes when it stopped; TetherSource stays, disabled)"
  say "   kept: $CONF and /var/db/lanloom (delete by hand if you want them gone)"
  exit 0
fi

say "== Lanloom install ($TS) — log: $LOGDIR/install.log"
# What a build needs, checked before anything is asked or changed.
missing=""
need() { say "!! $1"; missing=1; }
[ "$(uname -s)" = Darwin ] || die "this installer is for macOS"
[ "$(uname -m)" = arm64 ] || say "!! Lanloom is only tested on Apple Silicon; this Mac reports $(uname -m)"
[ "$(sw_vers -productVersion | cut -d. -f1)" -ge 13 ] || need "macOS 13 or later is needed (this is $(sw_vers -productVersion))"
xcode-select -p >/dev/null 2>&1 || need "Xcode Command Line Tools are missing:  xcode-select --install"
if command -v cargo >/dev/null 2>&1; then
  RUST_MIN="$(sed -n 's/^rust-version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml")"
  RUST_HAVE="$(cargo --version | awk '{print $2}')"
  [ "$(printf '%s\n%s\n' "$RUST_MIN" "$RUST_HAVE" | sort -V | head -1)" = "$RUST_MIN" ] \
    || need "Rust $RUST_MIN or later is needed (this is $RUST_HAVE):  rustup update stable"
else
  need "Rust is missing: install it from https://rustup.rs, then open a new terminal"
fi
[ -z "$missing" ] || die "nothing was changed; run this again once the above is there"
if launchctl print-disabled system 2>/dev/null | grep -q '"com.user.macnat" => enabled'; then
  say "!! com.user.macnat is still enabled at boot: it replaces pf on reboot. Run first:  sudo scripts/retire-legacy.sh"
  ask "   Continue anyway?" || exit 1
fi

# ------------------------------------------------------------------------------------------- 1. identity
say "-- 1. code-signing identity \"$SIGN_ID\" (root-only keychain $SKC)"
sudo -v || die "sudo needed"
if sudo test -f "$SKC" && sudo test -f "$SKPW"; then
  say "   found"
else
  say "   not found: creating a self-signed code-signing certificate (10 years) in a keychain only root can read"
  T="$(mktemp -d)"   # 0700, yours; the private key is deleted with it below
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
  KPW="$(LC_ALL=C tr -dc A-Za-z0-9 </dev/urandom | head -c 32)"
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -keyout "$T/key.pem" -out "$T/cert.pem" -config "$T/cs.cnf" >/dev/null 2>&1 \
    && /usr/bin/openssl pkcs12 -export -inkey "$T/key.pem" -in "$T/cert.pem" -name "$SIGN_ID" -out "$T/id.p12" -passout "pass:$PW" \
    && sudo mkdir -p "$SIGNDIR" && sudo chown root:wheel "$SIGNDIR" && sudo chmod 700 "$SIGNDIR" \
    && printf '%s' "$KPW" | sudo tee "$SKPW" >/dev/null && sudo chmod 600 "$SKPW" \
    && sudo security create-keychain -p "$KPW" "$SKC" \
    && sudo security set-keychain-settings "$SKC" && sudo chmod 600 "$SKC" \
    && sudo security import "$T/id.p12" -k "$SKC" -P "$PW" -T /usr/bin/codesign >/dev/null \
    && sudo security set-key-partition-list -S apple-tool:,apple: -s -k "$KPW" "$SKC" >/dev/null \
    || { rm -rf "$T"; sudo rm -f "$SKC" "$SKPW"; die "could not create the identity"; }
  rm -rf "$T"
  sudo security find-identity -p codesigning "$SKC" | grep -q "\"$SIGN_ID\"" || die "identity not visible after import"
  NEWCERT=1
fi
SIGN_HASH="$(sudo security find-certificate -c "$SIGN_ID" -Z "$SKC" 2>/dev/null | awk '/SHA-1 hash:/{print tolower($3)}')"
[ -n "$SIGN_HASH" ] || die "cannot read the signing certificate from $SKC"

# ------------------------------------------------------------------------------------------- 2. build + sign
say "-- 2. build build/Lanloom.app, sign it from the root-only keychain"
env -u SIGN_ID "$MAKE_APP" >>"$LOGDIR/build.log" 2>&1 || { tail -30 "$LOGDIR/build.log"; die "build failed (log: $LOGDIR/build.log)"; }
APP="${LANLOOM_BUILT_APP:-$ROOT/build/Lanloom.app}"
sign_root "$APP" >>"$LOGDIR/build.log" 2>&1 || { tail -10 "$LOGDIR/build.log"; die "signing failed (log: $LOGDIR/build.log)"; }
codesign --verify --deep --strict "$APP" || die "signature does not verify"
DR="$(codesign -d -r- "$APP" 2>&1 | sed -n 's/^designated => //p')"
case "$DR" in
  *"certificate leaf = H\"$SIGN_HASH\""*) say "   designated requirement: $DR" ;;
  *) die "unexpected designated requirement (not pinned to the root-only certificate $SIGN_HASH): $DR" ;;
esac

# ------------------------------------------------------------------------------------------- 3+4. install
say "-- 3. install $DEST and $CONF (sudo)"
sudo -v || die "sudo needed"
TMPC="$(mktemp)"
# deploy/config.local.toml (not in git: your own serials, never_use, …) wins, then the installed config with your
# edits in it, then the example.
BASECFG="$ROOT/deploy/config.example.toml"
[ -f "$CONF" ] && BASECFG="$CONF"
[ -f "$ROOT/deploy/config.local.toml" ] && BASECFG="$ROOT/deploy/config.local.toml"
/usr/bin/python3 - "$BASECFG" "$TMPC" "$DR" <<'PY'
import sys
src, dst, dr = sys.argv[1:4]
pins = ["client_requirement = '%s'   # pinned by scripts/install.sh" % dr, "require_signature = true"]
# Both lines are taken out wherever they are and written once, right under [ipc].
out = [l for l in open(src).read().splitlines()
       if l.split("=")[0].strip() not in ("client_requirement", "require_signature")]
at = next((i for i, l in enumerate(out) if l.split("#")[0].strip() == "[ipc]"), None)
if at is None:
    out += ["", "[ipc]"]
    at = len(out) - 1
out[at + 1:at + 1] = pins
open(dst, "w").write("\n".join(out) + "\n")
PY
[ -s "$TMPC" ] || die "could not write the new config; nothing was changed"
# The service refuses to start with a config it cannot read, so ask the new one before replacing anything.
"$APP/Contents/Resources/bin/lanloomd" --check-config --config "$TMPC" 2>&1 | tee -a "$LOGDIR/install.log"
[ "${PIPESTATUS[0]}" = 0 ] || { rm -f "$TMPC"; die "the new version cannot use $BASECFG (see above); nothing was changed"; }
say "   config: based on $BASECFG"

# What is installed now, kept until the new version runs.
PREV="$SUP/previous"
sudo rm -rf "$PREV"
if path3_installed && [ -d "$DEST" ] && [ -d "$P3BIN" ]; then
  sudo mkdir -p "$PREV" && sudo chmod 700 "$PREV" && sudo ditto "$DEST" "$PREV/Lanloom.app" \
    && sudo ditto "$P3BIN" "$PREV/bin" || die "could not keep a copy of the installed version; nothing was changed"
  if [ -f "$CONF" ]; then sudo cp "$CONF" "$PREV/config.toml" || die "could not keep a copy of $CONF; nothing was changed"; fi
fi
put_back() {
  sudo test -d "$PREV/bin" || return 1
  say "   putting the version that was installed before back"
  sudo rm -rf "$DEST" "$P3BIN"
  sudo ditto "$PREV/Lanloom.app" "$DEST" && sudo ditto "$PREV/bin" "$P3BIN" || return 1
  if sudo test -f "$PREV/config.toml"; then sudo install -m 0644 -o root -g wheel "$PREV/config.toml" "$CONF" || return 1; fi
  sudo launchctl kickstart -k system/dev.lanloom.broker >/dev/null 2>&1
  open "$DEST"
  wait_broker 15
}
# For every failure from here on: "nothing was changed" is no longer true.
fail_update() {
  if put_back; then sudo rm -rf "$PREV"; die "$1 — the previous version is back and running"; fi
  if sudo test -d "$PREV"; then die "$1 — the previous version is kept in $PREV"; fi
  die "$1"
}
BROKERBIN="$DEST/Contents/Resources/bin/lanloomd"
wait_broker() { local i=0; while [ $i -lt "$1" ]; do status_ok "$BROKERBIN" && return 0; sleep 1; i=$((i+1)); done; return 1; }

quit_app
sudo ditto "$APP" "$DEST" && own_root "$DEST" || fail_update "copy to /Applications failed"
if ! codesign --verify --deep --strict "$DEST" 2>/dev/null; then
  # a file the new version no longer has is still there from the old one: copy into an empty place
  sudo rm -rf "$DEST" && sudo ditto "$APP" "$DEST" && own_root "$DEST" || fail_update "copy to /Applications failed"
  codesign --verify --deep --strict "$DEST" || fail_update "installed copy does not verify"
fi
sudo mkdir -p "$SUP"
if [ -f "$CONF" ] && ! cmp -s "$TMPC" "$CONF"; then
  sudo cp "$CONF" "$CONF.bak-$TS"
  say "   the config changed; the one before is $CONF.bak-$TS"
fi
sudo install -m 0644 -o root -g wheel "$TMPC" "$CONF" || fail_update "could not write $CONF"
rm -f "$TMPC"
say "   config: changes over IPC only from programs signed with this certificate (its key is root-only)"

# ------------------------------------------------------------------------------------------- 5. firewall
if "$ALF" --getglobalstate 2>/dev/null | grep -q enabled; then
  sudo "$ALF" --add "$DEST/Contents/Resources/bin/lanloom-dataplane" >/dev/null 2>&1
  sudo "$ALF" --unblockapp "$DEST/Contents/Resources/bin/lanloom-dataplane" >/dev/null 2>&1
  say "-- 5. Application Firewall: lanloom-dataplane allowed (hotspot DNS on 192.168.2.1)"
fi

# ------------------------------------------------------------------------------------------- 6. daemon
say "-- 6. broker daemon"
if path3_installed; then
  say "   Path 3 daemon already installed: updating its binaries"
  sudo mkdir -p "$P3BIN" && sudo ditto "$DEST/Contents/Resources/bin" "$P3BIN" && own_root "$P3BIN" || fail_update "copy binaries failed"
  sudo launchctl kickstart -k system/dev.lanloom.broker >/dev/null 2>&1
  wait_broker 15 || fail_update "the new version did not start (sudo tail /var/log/lanloomd.log)"
  sudo rm -rf "$PREV"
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
    sudo mkdir -p "$P3BIN" && sudo ditto "$DEST/Contents/Resources/bin" "$P3BIN" && own_root "$P3BIN" || die "copy binaries failed"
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
if [ "${NEWCERT:-0}" = 1 ]; then
  say ""
  say "   New signing certificate: macOS ties Full Disk Access to it. Grant it to the service once more"
  say "   (docs/install.md › Full Disk Access), or Hotspot Settings stays greyed out."
fi
if security find-identity -p codesigning "$KC" 2>/dev/null | grep -q "\"$SIGN_ID\""; then
  say ""
  say "   Your login keychain still holds the old \"$SIGN_ID\" identity. Any program running as you can sign with it;"
  say "   the broker no longer accepts it, but it has no use left."
  if ask "   Delete it from your login keychain?"; then
    security delete-identity -c "$SIGN_ID" "$KC" && say "   deleted" || say "   !! could not delete it (Keychain Access › login › My Certificates)"
  fi
fi
