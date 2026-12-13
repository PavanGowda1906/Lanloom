#!/bin/sh
# Install Lanloom on Linux: builds the daemons, installs them with a systemd service and starts it.
# Run as yourself (not with sudo); it asks for sudo when it needs it.
#
#   scripts/install-linux.sh              build + install + start
#   scripts/install-linux.sh --uninstall  stop and remove (settings in /var/lib/lanloom are kept)
set -eu
cd "$(dirname "$0")/.."

LIBEXEC=/usr/local/libexec/lanloom
UNIT=/etc/systemd/system/lanloom.service

if [ "$(id -u)" = 0 ]; then
  echo "Run this as yourself, not as root: it builds as you and asks for sudo to install." >&2
  exit 1
fi

if [ "${1:-}" = "--uninstall" ]; then
  sudo systemctl disable --now lanloom.service 2>/dev/null || true
  sudo rm -f "$UNIT" /usr/local/bin/lanloomctl /usr/local/bin/lanloom-panel /usr/local/share/applications/dev.lanloom.Panel.desktop
  sudo rm -rf "$LIBEXEC"
  sudo systemctl daemon-reload
  echo "Lanloom removed. Settings stay in /var/lib/lanloom and /etc/lanloom (delete them to forget everything)."
  exit 0
fi

# ---- what it needs at run time
missing=""
for tool in ip bridge nft; do
  command -v "$tool" >/dev/null 2>&1 || [ -x "/usr/sbin/$tool" ] || [ -x "/sbin/$tool" ] || missing="$missing $tool"
done
if [ -n "$missing" ]; then
  echo "Missing:$missing  (packages: iproute2 / iproute, nftables)" >&2
  exit 1
fi
for tool in iw hostapd dnsmasq; do
  command -v "$tool" >/dev/null 2>&1 || [ -x "/usr/sbin/$tool" ] || [ -x "/sbin/$tool" ] ||
    echo "Note: $tool is not installed; it is needed for $( [ "$tool" = dnsmasq ] && echo "DHCP on the shared network" || echo "the Wi-Fi hotspot" )."
done
[ -d /run/systemd/system ] || { echo "This installer needs systemd." >&2; exit 1; }

# A release archive carries the built programs in bin/; a source checkout builds them.
if [ -x bin/lanloomd ] && [ -x bin/lanloom-dataplane ] && [ -x bin/lanloomctl ]; then
  BIN=bin
else
  command -v cargo >/dev/null 2>&1 || { echo "Rust is needed to build: https://rustup.rs" >&2; exit 1; }
  echo "Building…"
  cargo build --release --locked -p lanloomd -p lanloom-dataplane
  BIN=target/release
fi

echo "Installing (sudo)…"
sudo install -d -m 0755 "$LIBEXEC" /etc/lanloom
sudo install -m 0755 "$BIN/lanloomd" "$BIN/lanloom-dataplane" "$LIBEXEC/"
sudo install -m 0755 "$BIN/lanloomctl" /usr/local/bin/lanloomctl
# the window (GTK4 + libadwaita through PyGObject; lanloomctl does the same without them)
sudo install -m 0755 linux/lanloom-panel /usr/local/bin/lanloom-panel
sudo install -d -m 0755 /usr/local/share/applications
sudo install -m 0644 linux/dev.lanloom.Panel.desktop /usr/local/share/applications/dev.lanloom.Panel.desktop
# so launchers and app menus pick the new entry up at once
command -v update-desktop-database >/dev/null 2>&1 && sudo update-desktop-database -q /usr/local/share/applications 2>/dev/null || true
python3 -c 'import gi; gi.require_version("Gtk", "4.0"); gi.require_version("Adw", "1")' 2>/dev/null ||
  echo "Note: the Lanloom window needs python3-gobject, GTK 4 and libadwaita (1.5 or newer)."
CFG=deploy/config.linux.example.toml
[ -f deploy/config.local.toml ] && CFG=deploy/config.local.toml
[ -f /etc/lanloom/config.toml ] || sudo install -m 0644 "$CFG" /etc/lanloom/config.toml
sudo install -m 0644 deploy/lanloom.service "$UNIT"
# SELinux: binaries copied from a home directory keep its label; give them the system one
command -v restorecon >/dev/null 2>&1 && sudo restorecon -R "$LIBEXEC" /usr/local/bin/lanloomctl /usr/local/bin/lanloom-panel "$UNIT" 2>/dev/null || true
sudo systemctl daemon-reload
sudo systemctl enable lanloom.service
sudo systemctl restart lanloom.service

if pgrep -x hostapd >/dev/null 2>&1; then
  echo "Note: another hostapd is running. One Wi-Fi radio hosts one access point: stop the other hotspot before"
  echo "      sharing to Wi-Fi with Lanloom."
fi

cat <<'MSG'

Lanloom is running. Next:
  1. Phone: plug in the cable and switch on USB tethering.
  2. lanloomctl status
  3. Hotspot:   lanloomctl hotspot --ssid "My hotspot" --password-stdin   (type the password, Enter)
                lanloomctl ports                    (what can be shared to)
                lanloomctl sharing on wlan0         (your Wi-Fi interface; add Ethernet ports to share to them too)
Or open "Lanloom" from your applications menu / launcher and do all of that in its window.
Logs: journalctl -u lanloom -f
MSG
