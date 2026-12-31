# Lanloom — Architecture and Design (v1: macOS)

This is the design reference that code comments point to (`PLAN.md §2.5`, `O-R4`, `§7 Q3`, …). Section numbers
are stable: a section that no longer applies is kept as a short stub so those references still resolve.

Lanloom turns a Mac into a small router whose internet comes from an Android phone's **stock USB tethering**:

- the Mac itself goes online through the phone;
- macOS **Internet Sharing** (Wi-Fi hotspot and/or wired ports) shares that connection with other devices;
- a menu-bar app shows status, devices, data use and speed, and controls everything.

---

## 0. Summary

1. **Uplink = the phone's USB tethering (RNDIS).** macOS has no RNDIS driver, so `backend-macos` carries a small
   userspace driver: `nusb` (USB), a `feth` interface pair and BPF. The result is an ordinary interface (`feth0`)
   with the phone's DHCP address. Linux and Windows have inbox RNDIS drivers and only need to find the interface.
2. **Processes:** a Rust **root broker** (`lanloomd`: pf, routes, Internet Sharing supervision, power) plus an
   **unprivileged data plane** (`lanloom-dataplane`, uid `nobody`: DNS and the phone-link engine), and a SwiftUI
   **menu-bar app** that talks to the broker over a 0600 Unix socket with code-signature peer checks.
3. **Hotspot clients** leave through `pf nat on feth0` from Lanloom's own anchor (`com.apple/400.lanloom`). Lanloom
   never replaces the main pf ruleset and never edits Internet Sharing's anchors.
4. **Reconciliation is level-triggered:** every event re-reads the real state and converges to the desired one, so
   events may be lost or coalesced without harm (§4).
5. **Everything Lanloom changes is journaled first** and undone on Stop, and again after a crash or reboot (§4.4,
   §5.5).

---

## 1. Background (stub)

The project began as an audit of an older tethering setup (a third-party RNDIS helper, boot-time pf scripts and
sleep hooks that replaced the pf ruleset). Its conclusions are folded into the rules below; the audit itself is
machine-specific and not part of this repository.

**Phone-link operating rules (O-R1 … O-R6).** These are hard constraints on `backend-macos/phone_link`:

- **O-R1 Pin before open.** Candidates come from the IORegistry (USB serial number + interface list) **without
  opening any device**. Only the chosen phone (configured serial, or the phone with tethering on when automatic)
  is ever opened. Serials in `phone.never_use` are never opened.
- **O-R2 RNDIS interfaces only.** Claim exactly the RNDIS communications interface (`e0/01/03`, `02/02/ff` or
  `ef/04/01`) and its CDC data interface (`0a/00/00`). Never the adb interface (`ff/42/01`) or any other.
- **O-R3 No whole-device operations.** All RNDIS control traffic goes through the claimed communications
  interface (`SEND_ENCAPSULATED_COMMAND` / `GET_ENCAPSULATED_RESPONSE`). Never device-level control transfers,
  reset, `set_configuration`, kernel-driver detach or re-enumeration. The device open is non-seizing.
- **O-R4 No shell-outs for the link.** `feth` create/peer/destroy, addresses, ARP and route entries all use
  ioctls or `AF_ROUTE`. The guarded command runner (`cmd::Guard`) refuses `route`, `arp` (except `arp -an`),
  `ipconfig`, shells and `adb`, and refuses `ifconfig` on `feth`.
- **O-R5 No System Settings clutter.** No network service is ever created for `feth`. Dynamic-store `State:`
  keys exist only while routing and are removed at Stop. A start-up sweep destroys stale `feth` pairs Lanloom
  created (journal `phone-link.journal`, MAC prefix `02:4f:52`) and never touches others.
- **O-R6 The link module only exposes interface + address.** It never writes global DNS or default routes;
  routing, NAT and DNS belong to the reconciler.

---

## 2. Workspace and the platform boundary

### 2.1 Repository layout

```
Lanloom/
├── Cargo.toml              # workspace, edition 2024; clippy: unwrap_used / expect_used = deny (tests excepted)
├── crates/
│   ├── platform/           # the PlatformBackend trait + shared types (§2.3). No OS calls.
│   ├── router-core/        # config, settings, faults/state, pure reconciler plan(), supervisor, IPC schema,
│   │                       # devices/presence/usage/notifications, broker↔data-plane messages. No OS calls.
│   ├── net-services/       # DNS forwarder + cache + local `.lan` zone (UDP + TCP)
│   ├── backend-macos/      # mac/: dynamic store, pf anchor, power, hotspot, guarded command runner
│   │                       # phone_link/: nusb + feth/BPF userspace RNDIS, DHCP/ARP engine (§2.5)
│   ├── backend-linux/      # stub (M9)
│   ├── backend-windows/    # stub (M10)
│   ├── backend-fake/       # scriptable in-memory backend for supervisor tests
│   ├── lanloomd/           # root broker: core loop, IPC server, data-plane control, fd passing
│   └── lanloom-dataplane/  # unprivileged data plane (DNS + phone-link engine)
├── macos/Lanloom/          # SwiftUI MenuBarExtra app
├── deploy/                 # config.example.toml, LaunchDaemon plist templates
└── scripts/                # make-app.sh, install.sh, router.sh (live test), diagnostics
```

Dependencies are kept small: `tokio`, `serde`/`serde_json`, `toml`, `thiserror`, `tracing`, `hickory-proto`
(DNS wire format only), `libc`, `core-foundation`/`system-configuration`/`io-kit-sys` and `nusb` (macOS only).
No HTTP stacks.

### 2.2 Process model

```
 ┌──────── user session ────────┐            ┌────────────── root (launchd) ───────────────┐
 │ Lanloom.app (MenuBarExtra)   │  ctl.sock  │ lanloomd (broker)                           │
 │  status, devices, settings,  │──0600────▶ │  PlatformBackend<macOS> · reconciler        │
 │  speed test, lid mode        │ (uid+sig)  │  pf anchor · uplink · Internet Sharing ·    │
 └──────────────────────────────┘            │  power · binds :53 · creates feth + BPF     │
                                             └───────────────┬─────────────────────────────┘
                                                SCM_RIGHTS   │ socketpair (control + fds)
                                             ┌───────────────▼─────────────────────────────┐
                                             │ lanloom-dataplane (uid nobody)              │
                                             │  DNS forwarder · phone-link engine (USB)    │
                                             └─────────────────────────────────────────────┘

phone rndis0 ══USB bulk══▶ engine (RNDIS comm + data interfaces only) ══BPF══▶ feth1 ⇄ feth0 (phone's DHCP address)
hotspot / wired clients (bridge100) ──▶ pf nat on feth0 ──▶ phone ──▶ mobile data
```

- The broker creates the `feth` pair, opens and binds BPF, applies addresses and ARP entries, and owns pf.
- The engine runs in the data plane with the passed fds (default, `engine_placement = "dataplane"`), or in the
  broker (`"broker"`): same code either way, selectable live from the app.
- Untrusted LAN packets and DNS queries are parsed only in the unprivileged process.

### 2.3 `PlatformBackend`

The trait in `crates/platform/src/lib.rs` is the only boundary between the portable core and an OS. It covers:
events (`subscribe`), DNS sockets, IP forwarding, the phone link (`open_phone_link` → `PhoneLinkHandle`, plus a
`LinkEngine` that may run in another process), the uplink, the LAN (Internet Sharing status and repairs, wired
ports), the firewall, hotspot settings, the AirDrop radio, power and crash recovery. New capabilities are added as
default methods so stub backends keep compiling.

### 2.4 How each platform maps

| Capability | macOS (v1) | Linux (M9) | Windows (M10) |
|---|---|---|---|
| events | `SCDynamicStore`, `SCPreferences`, IOKit power / clamshell / battery | rtnetlink, logind, UPower | IP helper notifications, power settings |
| phone link | userspace RNDIS: `nusb` + `feth` + BPF (§2.5) | inbox `rndis_host` netdev, found by USB serial | inbox RNDIS adapter, found by PnP serial |
| uplink | dynamic-store service `dev.lanloom` with `OverridePrimary` at `feth0`; with the Wi-Fi source, the Mac's own Wi-Fi service stays primary | default route + resolved per-link DNS | route + interface metric |
| sharing control | `com.apple.nat` `NAT.Enabled` / `SharingDevices` via SCPreferences, one restart per change | own bridge membership | hotspot on/off |
| LAN | supervise Internet Sharing (`bridge100`); add wired ports to its bridge | own bridge + hostapd | Mobile Hotspot supervision |
| firewall | anchor `com.apple/400.lanloom`, reference-counted `pfctl -E` / `-X` | own `nft` table | WFP sub-layer |
| power | IOPM assertion; lid mode = `pmset disablesleep`, journaled | logind inhibitors | `SetThreadExecutionState`, powercfg |
| privilege | `SMAppService.daemon`, or an admin-installed LaunchDaemon (§5.2) | systemd unit + polkit | Windows service + pipe DACL |

### 2.5 Phone link (macOS: userspace RNDIS)

**Why:** native CDC-NCM is unreliable on some Android builds, while stock RNDIS tethering starts by itself on
plug-in and is supported inbox on Linux and Windows. The design follows TetherKitNext and androidtether (MIT; see
`crates/backend-macos/NOTICE.md`).

**Bring-up**
1. **Pin before opening** (O-R1, O-R2): hotplug via IOKit, act only on the chosen serial with an RNDIS pair.
2. **Claim and initialise** (O-R3): `INITIALIZE`, query the permanent address (logged only), `SET PACKET_FILTER`,
   keepalive. The host MAC is **fixed per phone** (`02:4f:52:…`, derived from the serial) so the phone hands back
   the same IP after a reconnect.
3. **Interfaces (broker):** create `feth0`/`feth1` (ioctls), set the MAC, open BPF on `feth1` and pass the fd.
4. **Engine:** a pool of queued bulk-IN transfers, RNDIS de-aggregation, batched BPF writes; BPF reads aggregated
   into multi-packet bulk-OUT transfers.
5. **Address:** the engine is the DHCP client (DISCOVER / REQUEST / INIT-REBOOT / RENEW at T1, REBIND at T2) and
   reports `{addr, gateway, mask, dns, lease}`. The broker applies it with `SIOCAIFADDR`. `feth0` has no network
   service, so it can never become primary while idle; while routing, `install_uplink` makes it the Mac's uplink.

**Blink recovery** (USB gone briefly: tethering toggle, cable wiggle, Mac sleep, `adb tcpip`)
1. **Holding** (≤ `hold_grace_secs`, default 30 s): interface, address, uplink and NAT stay; nothing is torn down.
2. **Same serial re-arrives:** claim + RNDIS init.
3. **Gateway verify on the wire:** gratuitous ARP, then an ARP request for the cached gateway, sent over USB.
4. **Reply within `gateway_verify_timeout_ms`:** the broker deletes the stale gateway ARP entry (the phone's MAC
   changes every USB session) and keeps an interface-scoped default route; state `Up { readdressed: false }`.
   Measured: Holding → Up in about 0.5 s.
5. **No reply:** full DHCP; the broker re-addresses `feth0`; the reconciler re-points uplink and NAT;
   `Up { readdressed: true }`.
6. **Grace expires:** everything for the link is removed and the journal cleared → `Absent`.

**Automatic phone choice:** with `usb_serial` empty, the first phone with tethering on is used (never a
`never_use` serial), and Lanloom switches when that phone is unplugged and another one is tethering.

---

## 3. Data plane

The data plane carries the phone-link engine (§2.5) and DNS (§3.6). Packet forwarding for hotspot clients is done
by the macOS kernel (`ip.forwarding` + pf NAT); Lanloom never copies LAN traffic through userspace except across
the USB link itself.

Sections 3.1–3.5 described an adb-stream relay fallback (utun + userspace TCP/IP); it is **not part of v1**
(§7 Q2).

### 3.6 DNS

- The forwarder (`net-services`) listens on the hotspot's router address, port 53, UDP + TCP.
- **Local zone `.lan`:** every device is reachable as `its-name.lan` (from the name it announces), plus names
  configured in Settings; `router.lan` / `mac.lan` → the Mac.
- **Upstreams** (§7 Q1): configurable, default `1.1.1.1` and `9.9.9.9`, sent out `feth0`; the phone's DHCP DNS is
  the fallback. TCP is used on truncation.
- Cache: 2048 entries, TTL-honouring, negative caching. **Names are never logged.**
- The Mac itself uses the uplink's DNS through the dynamic-store service.

---

## 4. Control plane and reconciliation

### 4.1 Model

Every event only marks the reconciler dirty. One pass reads the **actual** state of every subsystem, compares it
with the **desired** state and runs the minimal ordered list of idempotent actions (`reconcile::plan`, pure and
unit-tested). A failed action becomes a fault and is retried on the next pass; repeatable repairs are
rate-limited so a fix that does not stick cannot loop. A 60 s safety pass re-checks pf and power.

### 4.2 Facts

Phone link state, Internet Sharing / bridge state and members, TetherSource health, pf anchor presence and
integrity, VPN-primary, DNS socket, power (battery, AC, thermal, clamshell), the AirDrop radio.

### 4.3 States (user-visible)

`Off` → `Starting` → `Running`, with `Degraded(faults)` when something needs attention and `Stopping` on the way
back. Faults are typed (`PhoneAbsent`, `PhoneTetheringOff`, `PhoneLinkHolding` (informational), `SharingOff`,
`SharingNeedsReselect`, `CarrierMissing`, `MemberMissing`, `FirewallTampered`, `FirewallHooksMissing`,
`DnsPortBusy`, `VpnActive` (informational), …). The Mac's own internet is independent of LAN health: phone up and
LAN broken still means "Mac online, LAN degraded".

### 4.4 Playbooks

**Start:** crash recovery → TetherSource carrier (Internet Sharing's upstream placeholder: re-enabled, fixed in
place, recreated only if macOS pruned it) → wired ports → IP forwarding → phone link → data plane (DNS + engine) →
uplink (the Mac regains internet first) → pf anchor (NAT, isolation, loop guard) → stay-awake assertion. A failed
step does not block independent ones.

**Wake:** re-read everything and re-assert what was applied (uplink, anchor, forwarding, carrier).

**Stop (reverse order, idempotent):** DNS and data plane → uplink → anchor (flush only ours, release our pf
token) → phone link (release USB, destroy only our `feth` pair) → forwarding restored → power assertions and lid
mode → wired ports → TetherSource **disabled, never deleted** → AirDrop radio given back.

**Internet source** (`phone.uplink_source`): `auto` uses the phone while it is `Up` or `Holding` (a blink never
flips to another source), then an Ethernet port with a router behind it, then the Mac's Wi-Fi when it has a client
address that does not overlap a LAN subnet; `phone` / `ethernet` / `wifi` force one (`NoEthernetUplink` / `NoWifiUplink`
when the forced one is absent). With Ethernet or Wi-Fi in use there is no uplink override, the anchor NATs out of that
interface (with `rtable` to it) and phone faults are not shown. A port with a router behind it is never a LAN port.

**Routing off** (`phone.keep_mac_online`, on by default): only sharing stops; the phone link and the uplink stay, with a
guard-only rule set in the anchor, so the Mac keeps its internet.

**Hotspot only with internet** (`phone.stop_without_source`, off by default; `router-core/src/follow.rs`): with Routing on,
the hotspot stops 60 s after phone and cable are gone and starts again when one is there.

**Power-cut backup** (`power.power_cut_backup`, off by default; `router-core/src/backup.rs`): with Routing off, losing the
power and the router's Wi-Fi within 3 minutes of each other counts as a power cut. Routing then runs while the phone is
there, and stops when the power has been back for 3 minutes.

**Staying awake** (`router-core/src/lid.rs`): only while something is shared. On power without limit; on battery above the
cutoff and while a device used the hotspot within `power.idle_sleep_minutes`. Never when too hot. With `power.auto_lid`
the same rule holds with the lid closed.

**Internet Sharing control:** `SetSharing { enabled, ports }` writes `NAT.SharingDevices` / `NAT.Enabled` and
restarts sharing once, in a background task so status keeps flowing (`sharing_applying`, then `sharing_error`).
Sharing off is informational: the Mac stays online, and the LAN steps that cannot succeed are not "starting".

**Lifetime:** routing runs until the user stops it; it does not depend on the app staying open (a missed
heartbeat never tears routing down).

**Crash / reboot:** `recover_from_crash` replays the journals (lid mode, pf anchor/token, uplink keys, stale
`feth` pairs, TetherSource, wired members, forwarding, AirDrop radio) before anything else.

---

## 5. Security model

### 5.1 IPC

- **Control socket** `/var/run/lanloom/ctl.sock`, mode 0600, owned by the console user.
- **Peer check on every connection:** `getpeereid` uid ∈ {console user, root}, then the peer's audit token →
  `SecCodeCopyGuestWithAttributes` → `SecCodeCheckValidity` against `ipc.client_requirement`.
  - `scripts/install.sh` pins `identifier "dev.lanloom.app" and certificate leaf = H"<hash>"` (the local signing
    certificate).
  - The built-in default is `identifier "dev.lanloom.app"` only, which an ad-hoc signed program can also claim;
    install with `install.sh` for the pinned check.
- **Status socket** `/var/run/lanloom/status.sock` (0666) is read-only.
- **Protocol:** u32 little-endian length + JSON, ≤ 64 KiB, versioned. Mutating requests are closed enums with
  validated fields. **No rule text, interface names, shell strings or file paths cross the IPC boundary.**
- Broker ↔ data plane uses an inherited socketpair only.

### 5.2 Daemon registration and signing

- The app bundle embeds `dev.lanloom.broker` (and `dev.lanloom.verify-power`) as `SMAppService` daemons.
- No Apple Developer certificate is required: `install.sh` creates a local self-signed identity, **"Lanloom Local
  Dev"**, signs the app and both daemons with the hardened runtime, and pins it.
- **Path 1:** `SMAppService.daemon(...).register()` with user approval in System Settings › Login Items.
  **Path 3:** if macOS refuses a self-signed daemon, an admin-installed LaunchDaemon under `/Library` (same
  binaries). Never sudoers edits.
- The data plane drops to `nobody` after receiving its fds and applies a best-effort sandbox profile.

### 5.3 pf isolation

- Lanloom's rules live only in `com.apple/400.lanloom`; `/etc/pf.conf` and the main ruleset are never modified in
  normal operation. Enable is reference-counted (`pfctl -E` token, released with `pfctl -X`). Forbidden by the
  command guard: `pfctl -d`, flushing outside our anchor, loading the main ruleset.
- If the `com.apple/*` hook lines are missing (something replaced the ruleset), the state is
  `Degraded(FirewallHooksMissing)` and the app offers a **user-confirmed** "Restore stock pf ruleset" (the
  as-found ruleset is saved first). Never automatic (§7 Q3).
- Anchor contents: `nat on feth0 from <lan> -> (feth0)`; blocks from the LAN to the phone's tether subnet; a
  routing-loop guard for configured phone Wi-Fi MACs; a `pass … rtable <feth0>` for hotspot clients (Internet
  Sharing otherwise binds forwarded traffic to its placeholder upstream); per-device internet blocking; global
  IPv6 from the bridge refused (the link is IPv4-only, so clients fall back at once).

### 5.4 Phone-side trust

The USB cable is the trust boundary. Lanloom does not use adb and installs nothing on the phone.

### 5.5 Crash safety for system changes

Journal first, then change: lid mode (`disablesleep`), the pf anchor and token, TetherSource, wired members, IP
forwarding, the phone link and the AirDrop radio. Revert triggers: Stop, battery at the cutoff, thermal pressure,
SIGTERM, and at the next broker start after a crash. A `verify-power` job every 10 minutes reverts a stale lid
journal if the broker is not running.

---

## 6. Milestones

| Milestone | Scope | Status |
|---|---|---|
| M1 | Workspace, trait, fake backend, signing spike | done |
| M2R | Phone link: userspace RNDIS, blink recovery | done (live-tested) |
| M2, M3 | adb relay fallback, utun + userspace TCP/IP | deferred (§7 Q2) |
| M4 | LAN: Internet Sharing supervision, pf, DNS | done |
| M5 | Privilege separation, IPC, SwiftUI app (memory budget 30 MB combined: not met by the app alone) | done |
| M6 | Power: stay awake, lid-closed mode | done |
| M7 | Reconciliation hardening, soak | ongoing |
| M8 | Migration off a previous tethering setup | machine-specific (stub) |
| M9 | Linux backend | planned |
| M10 | Windows backend | planned |

Test IDs in comments (`T0.x`, `T-R0`, `T-R3`, …) name live verification steps from development; their outcomes
are summarised where they matter in this document.

---

## 7. Decisions (formerly open questions)

- **Q1 DNS:** upstreams `1.1.1.1` + `9.9.9.9` out the phone link, the phone's DNS as fallback, configurable.
- **Q2 v1 is zero-adb:** tethering off → `Degraded(PhoneTetheringOff)`. The relay fallback is post-v1.
- **Q3 pf hook restore:** always user-confirmed, never automatic; declined → LAN blocked, Mac still online.
- **Q4** (an integration with another app) — dropped.
- **Q5** The phone's default USB mode is tethering.
- **Q6 Engine placement:** the bounded RNDIS + ARP/DHCP engine may run in the data plane (default) or in the
  broker; DNS parsing always stays in the data plane.

## 8. Decisions log (summary)

- Primary uplink = stock USB tethering (RNDIS) through an in-process Rust module; native NCM rejected.
- No Apple Developer certificate: local self-signed identity; SMAppService first, admin LaunchDaemon second.
- TetherSource is disabled, never deleted, on stop and cleanup.
- Routing does not depend on the app's lease; only an explicit Stop ends it.
- Hotspot routing overrides Internet Sharing's `rtable` binding for client traffic.
- Generalised setup: automatic phone choice, Internet Sharing's live bridge/subnet followed, wired ports and
  local names as settings.
- AirDrop radio pausing while the hotspot is on: opt-in setting (it also stops Handoff, Universal Control and
  Sidecar).
- Internet Sharing is controlled from the menu (on/off, "To devices using"); the internet source is automatic
  (phone, else a cable to a router, else the Mac's Wi-Fi) or forced.
- "To devices using" offers every port macOS offers; one is refused only for what is behind it (a router or a tethering
  phone), never for its name.
- A device's IP is the one it uses now: a left-over DHCP lease loses to a different live ARP entry.
- The broker needs Full Disk Access to read/write the hotspot's Wi-Fi settings (macOS returns EPERM to root
  otherwise).
