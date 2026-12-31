# Changelog

Versions are dates. Changes that only concern the code are left out.

## Unreleased

**New**

- *To devices using* offers every port macOS offers: boards on USB such as an Arduino UNO Q, the Thunderbolt Bridge, and
  ports that are not plugged in. Only a port with a router or a tethering phone behind it is refused, with the reason.
- A cable to a router as the internet source (*Share from › Ethernet*), also picked automatically.
- Power-cut backup (off by default).
- Hotspot only while there is internet to share (off by default).
- Automatic lid-closed mode replaces the switch, with limits for battery and idle time.
- With Routing off, the Mac stays online through the phone.
- A notice when the phone is connected but has no internet.

**Fixed and hardened**

- Internet Sharing is restarted by itself when it stops, and pointed back at the right source.
- Hotspot devices get their addresses reliably; the firewall rules stay in place while there is no source.
- Virtual machines' network bridges are left alone, and sharing works next to them.
- Settings and journals survive a crash or power loss while being written.
- Damaged data from the phone, the network or files can no longer stop a service.
- The app reconnects after the service restarts.
- New installs no longer get a wired port (`en11`) and a local name (`deb`) they never set.
- The Mac can sleep again after a crash, even if the config file cannot be read.
- The daily data warning also comes with Routing or the hotspot off.
- Very long DNS answers reach devices that cannot take them in one piece.
- Another user on the same Mac can no longer keep the app from connecting.
- Lanloom says so when the Routing switch cannot be saved, for example with a full disk.
- ICMP redirects are switched back on when you stop.

**Installer**

- Checks the build tools first, and that the new version can use your config before anything is replaced.
- Keeps your edits to the installed config when updating.
- Puts the previous version back if an update does not start.

## 2026.12.13

- The menu names the program that holds the phone.
- Hotspot devices can no longer connect to the Mac by default.
- The signing key moved to a keychain only root can read.

## 2026.12.10

- The app can connect right after a restart of the Mac.

## 2026.12.09

- First public version: phone tethering over USB, Internet Sharing from the menu, the Mac's Wi-Fi as a source, devices,
  speed and data use.
