# Lanloom

Lanloom turns a Mac into a router whose internet comes from an Android phone over **USB tethering**.

- The Mac goes online through the phone's USB tethering, without any driver install on the Mac or app on the phone.
- macOS **Internet Sharing** (Wi-Fi hotspot and/or Ethernet ports) shares that connection with your other devices.
- When the phone isn't tethering, it can share the Wi-Fi network the Mac has joined instead (for example to a
  server on an Ethernet cable).
- A menu-bar app shows what is going on and gives you the controls: routing on/off, **Internet Sharing** (on/off,
  where the internet comes from, which ports it is shared to), connected devices (rename, block), live speed and data
  used, a speed test, hotspot settings, Lid-Closed Mode and notifications.

> **Status:** v1 on macOS, tested on Apple Silicon. **Linux** has a backend and a command-line client (see
> [Linux](#linux)); it is new and its hotspot path has not been through the long live tests the Mac has. The
> Windows backend is a stub. Builds published on GitHub Releases are macOS only, **ad-hoc signed and not
> notarized** (see [Install](#install)).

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
- pf: only its own anchor `com.apple/400.lanloom`, with a reference-counted enable. The main ruleset and
  `/etc/pf.conf` are never edited.
- IP forwarding (restored on stop), a stay-awake assertion while routing, and `pmset disablesleep` only while
  Lid-Closed Mode is on.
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
2. On the Mac, once: System Settings › General › Sharing › **Internet Sharing** (ⓘ): share your connection from
   **TetherSource**, and set the Wi-Fi name and password. After that, everything else is in Lanloom's menu.
3. **Full Disk Access for the service (needed for Hotspot Settings).** macOS protects the Wi-Fi settings file even
   from root services, so Lanloom can't read or change the hotspot's name, channel or security without it. System
   Settings › Privacy & Security › **Full Disk Access** › **+** › ⌘⇧G and add
   `/Library/Application Support/Lanloom/bin/lanloomd` (Option A, LaunchDaemon install) or
   `/Applications/Lanloom.app/Contents/Resources/bin/lanloomd` (Login Items install), switched on. Then restart it:
   `sudo launchctl kickstart -k system/dev.lanloom.broker`. Updates keep the permission (same signing certificate).
   The installer says when it created a new certificate (first install, or the first after the move to the
   root-only keychain): then switch the entry off and on (or remove and re-add it) once.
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
  Lid-Closed Mode cutoff, daily data warning.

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

`.github/workflows/ci.yml` checks every pull request on Linux and macOS: tests, clippy, the scripts and the Linux
window, the Linux backend against the real `ip` / `nft` in a network namespace, and a build of the Mac app.

`.github/workflows/release.yml` runs on every push to `main` (Markdown-only changes are skipped): it runs the
tests, builds the app with a date-based version (the app shows `YYYY.M.D`, build number = run number), packs
`Lanloom-YYYY.MM.DD-<run>.dmg` and publishes it as a GitHub Release tagged `vYYYY.MM.DD-<run>`. A second job then
tests and builds the Linux programs and adds `lanloom-linux-x86_64-YYYY.MM.DD-<run>.tar.gz` to that release.

---

## Linux

On Linux the kernel already has the phone's driver (`rndis_host`) and the system's network manager already puts
the machine online through the phone. Lanloom adds the router part: a Wi-Fi hotspot and/or Ethernet ports sharing
that connection, with the same broker, DNS forwarder, device list, blocking and data counters as on the Mac.
In place of the menu-bar app there is a window, `lanloom-panel` (GTK 4 + libadwaita), and `lanloomctl` for the
terminal; both do the same things.

```
Android phone ══ USB (RNDIS) ══▶ kernel rndis_host ──▶ enpXsYuZ (address from the phone, by NetworkManager)
                                                           │
 hotspot / Ethernet clients ──▶ lanloom0 (bridge: hostapd + wired ports, DHCP by dnsmasq)
                                      └──▶ nftables NAT (table ip lanloom) ──▶ phone ──▶ mobile data
```

**Needs:** systemd, `iproute2`, `nftables`, and for the hotspot `iw`, `hostapd` and `dnsmasq`; NetworkManager or
systemd-networkd doing DHCP on the phone's interface (the default on desktop distributions); Rust to build.

```sh
scripts/install-linux.sh          # as yourself; builds, installs a systemd service (lanloom.service), starts it
lanloomctl status
lanloomctl hotspot --ssid "My hotspot" --password-stdin      # type the password, Enter
lanloomctl ports                                             # what can be shared to
lanloomctl sharing on wlan0 enp3s0                           # hotspot on wlan0, and the Ethernet port enp3s0
lanloomctl devices          # also: block/unblock <mac>, name <mac> <name>, source auto|phone|wifi, on, off
```

The installer adds **Lanloom** to the applications menu (a desktop entry under `/usr/local/share`, with the
desktop theme's stock hotspot icon: the Linux app carries no logo or artwork of its own), so
the window opens from your launcher like any other app; nothing has to be started from a terminal. If the service
is stopped, the window offers to start it (the desktop's password dialog asks). It shows the same live: routing switch, phone and speed,
a switch per port to share to, hotspot name / password / channel / security, devices (rename, block), and what
needs attention. It needs `python3-gobject`, GTK 4 and libadwaita 1.5 or newer.

Without building: every release has `lanloom-linux-x86_64-<version>.tar.gz` with the built programs; unpack it
and run its `scripts/install-linux.sh` (same script; it uses the programs in `bin/` instead of compiling).

Uninstall with `scripts/install-linux.sh --uninstall`. Logs: `journalctl -u lanloom`.

**What it touches:** a bridge `lanloom0` and a virtual Wi-Fi interface `lanloomap0` (both exist only while routing
is on); its own nftables table `ip lanloom` (no other table is read or changed); one extra default route with
metric 20 out of the phone's interface; `net.ipv4.ip_forward` (put back on stop); NetworkManager is told to leave
those two interfaces and the shared Ethernet ports alone; with firewalld, the bridge joins the runtime `trusted`
zone; with Docker, the LAN subnet is allowed in Docker's `DOCKER-USER` chain (Docker's forward policy drops it
otherwise). All of it is journaled in `/var/lib/lanloom` and undone on stop, and after a crash at the next start.
The machine's own DNS settings are not changed.

**Good to know**

- The hotspot runs on a second, virtual interface of the Wi-Fi adapter, so the machine can stay connected to a
  Wi-Fi network. Adapters have one radio: while it is connected, the hotspot uses that network's channel (the
  channel you set is used when it is not connected); a 6 GHz connection cannot be shared.
- Who may control it: root, and the user logged in at the machine's own screen (logind's active session on
  seat0). There is no code-signature check on Linux: any program that user runs can ask, as with NetworkManager.
  Over SSH, use `sudo lanloomctl`.
- If another resolver holds port 53 on all addresses, the forwarder uses port 5354 and LAN queries to port 53 are
  redirected to it.
- Lid-Closed Mode and staying awake use `systemd-inhibit` locks that end when the service ends.
- Not on Linux, because they have nothing to act on there: the AirDrop pause, the Full Disk Access step and
  the pf restore button.

To try the system side without root or a phone: `crates/backend-linux/examples/netns_probe.rs` runs the backend
against the real `ip`, `bridge` and `nft` inside a throw-away network namespace.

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
- **Hotspot Settings… greyed out:** the service has no Full Disk Access (see First-time setup, step 3).
- **Ethernet speed:** a 100 Mbit/s USB Ethernet adapter caps a wired device near 94 Mbit/s; use a gigabit adapter
  to get the phone's full speed.

## Repository layout

| Path | What |
|---|---|
| `crates/platform` | the OS boundary (`PlatformBackend` trait) |
| `crates/router-core` | config, settings, reconciler, supervisor, IPC schema, devices, usage, notifications |
| `crates/backend-macos` | macOS implementation, including the userspace RNDIS phone link |
| `crates/net-services` | DNS forwarder and local `.lan` zone |
| `crates/lanloomd` | root broker, and `lanloomctl` (command-line client) |
| `crates/lanloom-dataplane` | unprivileged data plane |
| `crates/backend-linux` | Linux implementation (kernel RNDIS interface, bridge + hostapd + dnsmasq, nftables) |
| `crates/backend-fake`, `-windows` | test backend and stub |
| `macos/Lanloom` | SwiftUI menu-bar app |
| `scripts` | build, install, live test and diagnostics |
| `linux` | the Linux window (`lanloom-panel`) and its desktop entry |
| `deploy` | example configs, daemon plists, systemd unit |

## License

MIT — see [LICENSE](LICENSE). Design credits for the RNDIS phone link are in
[crates/backend-macos/NOTICE.md](crates/backend-macos/NOTICE.md).
