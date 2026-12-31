#!/bin/sh
# Assemble build/Lanloom.app (menu-bar only, bundle id dev.lanloom.app) from the SwiftPM release build plus the Rust
# daemons. Optional: SIGN_ID="Lanloom Local Dev" to codesign everything (T1.6). Touches nothing outside this repo.
#
#   Contents/MacOS/Lanloom                                   menu-bar app (+ `--daemon register|unregister|status`)
#   Contents/Resources/bin/lanloomd, lanloom-dataplane       broker + unprivileged data plane
#   Contents/Library/LaunchDaemons/dev.lanloom.broker.plist          Path 1 (SMAppService.daemon), BundleProgram
#   Contents/Library/LaunchDaemons/dev.lanloom.verify-power.plist    lid-mode crash guard, every 10 min
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PKG="$ROOT/macos/Lanloom"
B="$PKG/.build"
# Half the cores, at low priority: a Mac without a fan gets too hot to touch from a full-speed build, and it may be
# sharing the phone's internet meanwhile. CARGO_BUILD_JOBS=N overrides it.
JOBS="${CARGO_BUILD_JOBS:-$(( ($(sysctl -n hw.ncpu) + 1) / 2 ))}"
export CARGO_BUILD_JOBS="$JOBS"
renice -n 10 -p $$ >/dev/null 2>&1 || true
swift build -j "$JOBS" -c release --package-path "$PKG" --scratch-path "$B" --cache-path "$B/cache" \
  --config-path "$B/config" --security-path "$B/security" -Xswiftc -module-cache-path -Xswiftc "$B/modcache"
cargo build --release --manifest-path "$ROOT/Cargo.toml" -p lanloomd -p lanloom-dataplane
# Also keep the phone-link probe current (scripts/phone-internet.sh, and router.sh's leaked-pair sweep use it).
cargo build --release --manifest-path "$ROOT/Cargo.toml" -p backend-macos --example phone_link_probe
# LANLOOM_BUILD_DIR: build somewhere else (offline checks must never replace the app a live test is running from)
APP="${LANLOOM_BUILD_DIR:-$ROOT/build}/Lanloom.app"
CONF="/Library/Application Support/Lanloom/config.toml"
# LANLOOM_VERSION: the app version (default: today, YYYY.M.D); LANLOOM_BUILD_NUMBER: CFBundleVersion
VERSION="${LANLOOM_VERSION:-$(date -u +%Y.%-m.%-d)}"
BUILD_NUMBER="${LANLOOM_BUILD_NUMBER:-1}"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin" "$APP/Contents/Library/LaunchDaemons"
cp "$B/release/Lanloom" "$APP/Contents/MacOS/Lanloom"
cp "$ROOT/target/release/lanloomd" "$ROOT/target/release/lanloom-dataplane" "$APP/Contents/Resources/bin/"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.lanloom.app</string>
  <key>CFBundleName</key><string>Lanloom</string>
  <key>CFBundleDisplayName</key><string>Lanloom</string>
  <key>CFBundleExecutable</key><string>Lanloom</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$BUILD_NUMBER</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
</dict></plist>
PLIST
# BundleProgram is relative to the bundle root. Without a config file the broker runs on defaults.
cat > "$APP/Contents/Library/LaunchDaemons/dev.lanloom.broker.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.lanloom.broker</string>
  <key>BundleProgram</key><string>Contents/Resources/bin/lanloomd</string>
  <key>ProgramArguments</key><array>
    <string>lanloomd</string>
    <string>--config</string><string>$CONF</string>
  </array>
  <key>AssociatedBundleIdentifiers</key><array><string>dev.lanloom.app</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>/var/log/lanloomd.log</string>
  <key>StandardOutPath</key><string>/var/log/lanloomd.log</string>
</dict></plist>
PLIST
cat > "$APP/Contents/Library/LaunchDaemons/dev.lanloom.verify-power.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.lanloom.verify-power</string>
  <key>BundleProgram</key><string>Contents/Resources/bin/lanloomd</string>
  <key>ProgramArguments</key><array>
    <string>lanloomd</string>
    <string>--verify-power</string>
    <string>--config</string><string>$CONF</string>
  </array>
  <key>AssociatedBundleIdentifiers</key><array><string>dev.lanloom.app</string></array>
  <key>StartCalendarInterval</key><array>
    <dict><key>Minute</key><integer>0</integer></dict>
    <dict><key>Minute</key><integer>10</integer></dict>
    <dict><key>Minute</key><integer>20</integer></dict>
    <dict><key>Minute</key><integer>30</integer></dict>
    <dict><key>Minute</key><integer>40</integer></dict>
    <dict><key>Minute</key><integer>50</integer></dict>
  </array>
  <key>StandardErrorPath</key><string>/var/log/lanloomd.log</string>
</dict></plist>
PLIST
for p in "$APP/Contents/Info.plist" "$APP"/Contents/Library/LaunchDaemons/*.plist; do plutil -lint "$p" >/dev/null; done
# Always produce a *valid* bundle signature: without one (only the linker's ad-hoc signature on the executable)
# macOS silently drops the app's notifications and some services treat it as damaged. No SIGN_ID → ad-hoc.
SIGN="${SIGN_ID:--}"
for f in "$APP/Contents/Resources/bin/lanloomd" "$APP/Contents/Resources/bin/lanloom-dataplane"; do
  codesign -f -s "$SIGN" --options runtime --timestamp=none "$f"
done
codesign -f -s "$SIGN" --options runtime --timestamp=none --identifier dev.lanloom.app "$APP"
codesign --verify --deep --strict "$APP"
if [ -n "${SIGN_ID:-}" ]; then
  # Inside-out: nested binaries first, then the bundle (hardened runtime; no entitlements needed).
  codesign -d -r- "$APP" 2>&1 | sed -n 's/^designated => /designated requirement: /p'
fi
echo "built $APP"
