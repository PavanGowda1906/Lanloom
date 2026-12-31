# How it works

```
Android phone ══ USB (RNDIS tethering) ══▶ phone link ──▶ feth0 (the phone's address) ──▶ the Mac's own internet
                                                            │
hotspot and cabled devices ──▶ Internet Sharing's bridge ──▶ firewall rules (NAT) ──▶ feth0 ──▶ mobile data
```

1. **Phone link.** macOS has no RNDIS driver, so Lanloom has a small one of its own, outside the kernel. It takes only
   the phone's tethering interfaces, never adb, and connects them to a pair of virtual network interfaces
   (`feth0`/`feth1`). When the phone disappears for a moment, everything is held for up to 30 seconds and usually back
   about half a second after the phone is.
2. **The Mac's own internet.** While the phone is in use, `feth0` is published as the Mac's main network service, the way
   a VPN does it. So the Mac is online through the phone even while its Wi-Fi is the hotspot.
3. **Sharing.** Internet Sharing provides the hotspot, the addresses and the bridge between ports. Lanloom gives it a
   placeholder to share from (**TetherSource**), sends the devices' traffic out of the real source with its own firewall
   rules, and answers their DNS, including `device-name.lan`.
4. **Keeping it that way.** On every change, Lanloom reads the real state of the Mac again and does only what is missing
   to get to what you asked for. A missed event does no harm.
5. **Separate processes.** The service that changes the system runs as root and, by default, handles no network packets.
   DNS and the phone link, which do, run as the user `nobody`. The app talks to the service over a local socket that
   checks the app's code signature.

The full design, with the reasons behind it, is in [PLAN.md](../PLAN.md).

## What it changes on your Mac

| What | While routing | After you stop |
|---|---|---|
| Network service **TetherSource** (on `lo0`) | on | switched off, never deleted |
| Internet Sharing | source kept on TetherSource, NAT-PMP off; on/off and ports as set in the menu | those two settings stay |
| Wired ports with their own network (Settings › Wired ports) | join the sharing bridge | back on their own |
| Firewall (pf) | only its own rules, `com.apple/400.lanloom` | removed |
| IP forwarding on, ICMP redirects off | yes | as before |
| The Mac's main network service | the phone, while it is the source | the phone, unless *Settings › This Mac* is off |
| Sleep | kept awake while sharing; `pmset disablesleep` only to run with the lid closed | as before |
| AirDrop radio | paused, only if you turn that on | back on |

The Mac's main firewall rules and `/etc/pf.conf` are never edited, except when you confirm **Restore stock pf ruleset**
in the app, which it offers if another program has replaced them.

Each change is written down before it is made, so that it can be undone after a crash too.

## What hotspot devices can reach

They get addresses, DNS, local names and the internet. They cannot connect to the Mac itself, unless you allow it in
Settings › Privacy, or to the phone's own network. Nothing on the phone's side can connect to the Mac or to your
devices. Devices on wired ports can reach the Mac.
