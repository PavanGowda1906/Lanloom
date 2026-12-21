# Lanloom

Lanloom turns a Mac into a router whose internet comes from an Android phone over **USB tethering**.

- The Mac goes online through the phone's USB tethering, without any driver install on the Mac or app on the phone.
- macOS **Internet Sharing** (Wi-Fi hotspot and/or Ethernet ports) shares that connection with your other devices.
- When the phone isn't tethering, it can share the Wi-Fi network the Mac has joined instead (for example to a
  server on an Ethernet cable).
- A menu-bar app shows what is going on and gives you the controls: routing on/off, **Internet Sharing** (on/off,
  where the internet comes from, which ports it is shared to), connected devices (rename, block), live speed and data
  used, a speed test, hotspot settings and notifications.
- **Routing off only stops sharing:** this Mac keeps its internet from the phone (Settings › This Mac).
- **Lid closed, automatically:** while devices use the hotspot the Mac keeps running with the lid closed; on power
  without limit, on battery until no hotspot device has been on it for 30 min (adjustable), at the battery cutoff,
  or when it gets too hot. No switch to remember (Settings › Lid closed and sleep).

> **Status:** v1, macOS only, tested on Apple Silicon. Linux and Windows backends are stubs. Builds published on
> GitHub Releases are **ad-hoc signed and not notarized** (see [Install](#install)).

---

## How it works

```
Android phone ══ USB (RNDIS tethering) ══▶ Lanloom phone-link engine ──▶ feth0 (phone's DHCP address)
                                                                           │
            the Mac's own traffic ◀── uplink (feth0 becomes the Mac's internet)
                                                                           │
   hotspot / Ethernet clients ──▶ bridge100 (Internet Sharing) ──▶ pf NAT on feth0 ──▶ phone ──▶ mobile data
```

1. **Phone link.** macOS has no RNDIS driver, so Lanloom carries a small userspace one: it claims only the phone's
   RNDIS USB interfaces (never adb), creates a virtual Ethernet pair (`feth0`/`feth1`) and moves packets between
   USB and the pair through BPF. It runs its own DHCP client on that link, and survives USB "blinks" (tethering
   toggled, cable wiggled, Mac asleep) by holding everything for up to 30 s and re-verifying the gateway in about
   half a second.
2. **Uplink.** While routing is on, `feth0` is published as the Mac's primary network service (like a VPN does),
   so the Mac itself is online through the phone even while its Wi-Fi is acting as a hotspot.
3. **Sharing.** Internet Sharing provides the hotspot, DHCP and the bridge. Lanloom gives it an upstream
   placeholder service (`TetherSource`), routes the clients out of the phone link with its own pf anchor
   (`com.apple/400.lanloom`: NAT, isolation from the phone's subnet, per-device blocking) and serves DNS, including
   automatic `device-name.lan` names.
4. **Internet source.** *Automatic* uses the phone while it is tethering and otherwise the Wi-Fi network the Mac
   has joined (only possible while the Wi-Fi isn't the hotspot); *Phone* or *This Mac's Wi-Fi* force one. The pf
   anchor NATs out of whichever is in use.
5. **Reconciler.** A root broker (`lanloomd`) re-reads the real state on every event and converges to what you
   asked for. Everything it changes on the system is journaled first, undone when you stop routing, and undone
   again after a crash or reboot.
6. **Privilege split.** The broker runs as root but parses no network input. DNS and the USB engine run in a
   separate process as `nobody`. The app talks to the broker over a local socket that checks the app's code
   signature.

The full design is in [PLAN.md](PLAN.md).

### What it touches on your Mac

- A network service named **TetherSource** (on `lo0`): enabled while routing, **disabled (never deleted)** when
  stopped.
- Internet Sharing's bridge (`bridge100`): wired ports you add in Settings join it while routing.
- Internet Sharing's settings (`com.apple.nat`): "Share your connection from" is kept on TetherSource and NAT-PMP
  (port mapping for hotspot devices) off; both stay that way after Lanloom stops. The menu switches sharing on/off
  and picks the ports it shares to.
- pf: only its own anchor `com.apple/400.lanloom`, with a reference-counted enable. Hotspot devices get DHCP, DNS, mDNS and the internet,
  but no connections to the Mac itself (TCP or UDP, IPv4 or IPv6) unless Settings › Privacy allows it; nothing on
  the phone's side may open connections to the Mac or reach hotspot devices directly. The main ruleset and
  `/etc/pf.conf` are never edited.
- IP forwarding (restored on stop), a stay-awake assertion while the hotspot is in use (see above), and `pmset
  disablesleep` only while it keeps running with the lid closed. Released on battery once the hotspot is idle; if the
  lid is already closed then (and no external display is in use, nobody is typing) the Mac is put to sleep.
- Optionally the AirDrop radio (`awdl0`), paused while the hotspot is on (Settings › Hotspot speed, off by
  default).

---

## Requirements

- A Mac with Apple Silicon running macOS 13 or later (developed on a current macOS release).
- An Android phone that offers **USB tethering** (RNDIS), and a USB data cable.
- Admin rights on the Mac (to install the background service once).
- To build from source: Xcode Command Line Tools (`xcode-select --install`) and Rust (`rustup`, stable).

---

## Install

### Option A — from source with the guided installer (recommended, tested)

```sh
git clone https://github.com/PavanGowda1906/Lanloom.git
cd Lanloom
scripts/install.sh            # run as yourself, not with sudo; it asks for sudo when needed
```

The installer:

1. creates a local self-signed code-signing identity, **Lanloom Local Dev**, once, in a keychain only root can read
   (`/Library/Application Support/Lanloom/signing`): programs running as you cannot sign with it;
2. builds the app and both daemons, then signs them with that identity (`sudo codesign`);
3. pins that certificate in the broker's config, so only programs signed with it can change the router's settings;
4. installs `/Applications/Lanloom.app` and `/Library/Application Support/Lanloom/config.toml`, owned by root (the
   service runs as root, so nothing running as you may be able to replace its files);
5. allows the data plane in the macOS Application Firewall (hotspot clients need its DNS);
6. registers the background service (approve **Lanloom** in System Settings › General › Login Items when asked;
   if macOS refuses a self-signed service, it installs a LaunchDaemon instead, with your admin password);
7. sets the app to launch at login and starts it.

Uninstall with `scripts/install.sh --uninstall` (TetherSource is left disabled, never deleted).

### Option B — DMG from GitHub Releases (not yet verified end to end)

Every push to `main` publishes a DMG at **Releases**. Those builds are **ad-hoc signed** (no Apple Developer ID,
not notarized), so:

1. Open the DMG and drag **Lanloom** to Applications.
2. macOS will refuse to open it the first time. Either right-click › **Open**, or run
   `xattr -dr com.apple.quarantine /Applications/Lanloom.app`.
3. Register the background service and approve it in System Settings › General › Login Items:
   `/Applications/Lanloom.app/Contents/MacOS/Lanloom --daemon register`

Without `install.sh` the broker runs on built-in defaults, where the control socket only checks the app's bundle
identifier, not a pinned certificate: any program you run as yourself could claim to be Lanloom. The dragged-in app
is also owned by you, and the service runs as root from inside it, so a program running as you could replace it.
Option A is the safer install; with Option B at least run `sudo chown -R root:wheel /Applications/Lanloom.app`.

### First-time setup

1. On the phone: plug in the cable and turn on **USB tethering** (Settings › Hotspot & tethering).
2. Nothing to set up in System Settings › Sharing: Lanloom points Internet Sharing at **TetherSource** itself (and
   puts it back whenever something else changes it), and the menu switches sharing on and off. Only on a Mac whose
   hotspot was never set up at all, set its password once there: macOS creates the password's keychain entry then,
   and Lanloom changes it from Hotspot Settings afterwards.
3. **Full Disk Access for the service (needed for Hotspot Settings).** macOS protects the Wi-Fi settings file even
   from root services, and only you can grant this (no program may grant it to itself, even as root). The menu shows
   **Hotspot Settings: Allow Access…** while it is missing: it opens the list and shows the file to drag in.
   By hand: System Settings › Privacy & Security › **Full Disk Access** › **+** › ⌘⇧G and add
   `/Library/Application Support/Lanloom/bin/lanloomd` (Option A, LaunchDaemon install) or
   `/Applications/Lanloom.app/Contents/Resources/bin/lanloomd` (Login Items install), switched on. No restart
   needed: the running service notices within a minute. Updates keep the permission (same signing certificate).
   The installer says when it created a new certificate (first install, or the first after the move to the
   root-only keychain): then **remove the old entry with − and add it again**. Switching the old entry off and on
   is not enough: it stays tied to the old certificate while still showing as on.
4. Open Lanloom from the menu bar and switch **Routing** on.

### Using it

- **Internet Sharing** menu: the switch turns sharing on/off; **Share from** picks Automatic, Phone or This Mac's
  Wi-Fi; **To devices using** ticks the ports to share to (untick Wi-Fi to turn the hotspot off and keep sharing
  over Ethernet). Each change restarts Internet Sharing once (10–30 s); the menu shows "turning on/off…" until it
  is done.
- **Devices on Hotspot**: who is connected (Wi-Fi and wired, including fixed-address devices), rename or block
  their internet.
- **Hotspot Settings…**: name, password, channel (2.4 GHz 1–11, 5 GHz 36–48 and 149–161) and security.
- **Settings…**: phone choice, DNS, wired ports with their own network, local `.lan` names, AirDrop pause,
  keeping this Mac online with Routing off, lid closed and sleep, daily data warning.

---

## Build

```sh
scripts/make-app.sh                    # → build/Lanloom.app (ad-hoc signed)
SIGN_ID="My Identity" scripts/make-app.sh          # signed with an identity from your keychain (development)
LANLOOM_VERSION=2026.12.9 scripts/make-app.sh      # set the app version (default: today)
```

`make-app.sh` builds the SwiftUI app with SwiftPM and the two Rust daemons with Cargo (release), assembles the
bundle (`Contents/MacOS/Lanloom`, `Contents/Resources/bin/lanloomd` and `lanloom-dataplane`, the embedded
LaunchDaemon plists) and signs it.

Checks:

```sh
cargo test --workspace
scripts/clippy.sh
```

### Try it without installing

```sh
scripts/make-app.sh
sudo scripts/router.sh
```

`router.sh` runs the broker, data plane and app in the foreground with a temporary config, prints a status line
whenever something changes, and on Ctrl+C stops everything and verifies the Mac is exactly as before (no leftover
interfaces, pf rules, routes, TetherSource state, forwarding, sleep setting or AirDrop radio state). Logs go to
`../logs` next to the repository, or to `$LANLOOM_LOG_ROOT`.

### Your own settings

Put machine-specific values (for example `phone.never_use`: USB serials of other phones or boards that Lanloom
must never open) in `deploy/config.local.toml`. It is ignored by git, and `install.sh` / `router.sh` use it instead
of `deploy/config.example.toml` when it exists. Everything else is set from the app's Settings window.

### Releases

`.github/workflows/release.yml` runs on every push to `main` (Markdown-only changes are skipped): it runs the
tests, builds the app with a date-based version (the app shows `YYYY.M.D`, build number = run number), packs
`Lanloom-YYYY.MM.DD-<run>.dmg` and publishes it as a GitHub Release tagged `vYYYY.MM.DD-<run>`.

---

## Tips

- **Slow hotspot on 2.4 GHz?** The Mac's Wi-Fi and Bluetooth share one chip. Bluetooth audio (earbuds) and other
  Bluetooth devices take a large share of the 2.4 GHz radio away from the hotspot. Use 5 GHz for devices that
  support it, wired or USB-receiver peripherals, or pause AirDrop in Settings.
- **Channels:** 1, 6 and 11 are the non-overlapping 2.4 GHz channels. 5 GHz channels 36–48 and 149–161 also work
  with Internet Sharing.
- **"Phone has no internet":** if the link is up but nothing loads, check that the phone itself has mobile data,
  and toggle USB tethering off and on.
- **"Waiting for the phone" with tethering on:** the phone may be on `phone.never_use` in your config (it is never
  opened then), or another phone is tethering too (pick one in Settings › Phone).
- **A hotspot device can't reach this Mac** (File Sharing, Screen Sharing, AirPlay to the Mac): by default hotspot
  devices get the internet, DNS and `.lan` names only. Devices on wired ports (e.g. a server) can always reach the
  Mac. To let hotspot devices in too: Settings › Privacy › **Hotspot devices may connect to this Mac**.
- **"The phone is in use by …":** another program on the Mac (for example AndroidTether, or another tethering
  helper) holds the phone's USB tethering. Only one program can drive the phone; while the other one has it,
  hotspot devices have no internet. Quit it, or disable it for good with `sudo scripts/retire-legacy.sh` (asks
  before each change and writes an undo script). Lanloom connects on its own a few seconds after it lets go.
- **"Hotspot Settings: Allow Access…" in the menu:** the service has no Full Disk Access (see First-time setup,
  step 3).
- **Internet Sharing stopped on its own** (a wake, the phone re-plugged, its upstream changed in System Settings):
  Lanloom points it back at TetherSource and restarts it after 25 s, then with backoff (45 s, 90 s, 3 min, 5 min,
  every 10 min); the menu says "starting…" meanwhile. **Repair Connections** retries at once.
- **Ethernet speed:** a 100 Mbit/s USB Ethernet adapter caps a wired device near 94 Mbit/s; use a gigabit adapter
  to get the phone's full speed.

## Repository layout

| Path | What |
|---|---|
| `crates/platform` | the OS boundary (`PlatformBackend` trait) |
| `crates/router-core` | config, settings, reconciler, supervisor, IPC schema, devices, usage, notifications |
| `crates/backend-macos` | macOS implementation, including the userspace RNDIS phone link |
| `crates/net-services` | DNS forwarder and local `.lan` zone |
| `crates/lanloomd` | root broker |
| `crates/lanloom-dataplane` | unprivileged data plane |
| `crates/backend-fake`, `-linux`, `-windows` | test backend and stubs |
| `macos/Lanloom` | SwiftUI menu-bar app |
| `scripts` | build, install, live test and diagnostics |
| `deploy` | example config and daemon plists |

## License

MIT — see [LICENSE](LICENSE). Design credits for the RNDIS phone link are in
[crates/backend-macos/NOTICE.md](crates/backend-macos/NOTICE.md).
