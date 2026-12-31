# Lanloom

**Turn a Mac into a router.** Lanloom shares a phone's USB-tethered internet, a cable, or the Mac's own Wi-Fi with
everything around it, over a hotspot or any network port, from one menu-bar app.

![Platform: macOS 13+](https://img.shields.io/badge/macOS-13%2B-black) ![Apple Silicon](https://img.shields.io/badge/Apple%20Silicon-tested-black) [![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

macOS cannot use an Android phone's USB tethering: it has no driver for it. Lanloom brings its own, with nothing to
install on the phone and no kernel extension on the Mac. It then keeps macOS Internet Sharing pointed at the right
connection and repairs it when it breaks.

```mermaid
flowchart LR
  P["Android phone<br/>(USB tethering)"] --> L
  E["Cable to a router"] --> L
  W["The Mac's Wi-Fi"] --> L
  L(["Lanloom<br/>on the Mac"]) --> H["Wi-Fi hotspot"]
  L --> N["Ethernet and USB<br/>network ports"]
  L --> M["The Mac itself"]
```

## What it does

- **Phone internet over USB**, for the Mac and for the devices it shares to. It survives short USB drops, such as a
  wiggled cable or tethering switched off and on.
- **Picks the source by itself:** the phone, else a cable to a router, else the Mac's Wi-Fi. Or choose one.
- **Shares to every port macOS offers:** the Wi-Fi hotspot, Ethernet adapters, and boards that show up as a USB network
  port, such as an Arduino UNO Q.
- **Shows who is connected:** names, live speed and data used. Rename a device, block its internet, or reach it as
  `its-name.lan`.
- **Repairs itself** after sleep, a re-plugged phone, or Internet Sharing stopping on its own.
- **Keeps running with the lid closed** while the hotspot is in use, with limits for battery and heat.
- **Power-cut backup** (optional): when the power and your router go at once, the Mac shares the phone's internet, and
  stops again after the power is back.
- **Cleans up after itself:** what it changes while routing is written down first and undone when you stop, also after
  a crash.

## Status

Lanloom is young and has been developed on one Apple Silicon Mac. Expect rough edges on other setups, and please
[report them](../../issues).

| | State |
|---|---|
| macOS 13 or later on Apple Silicon | Works; in daily use on a current macOS |
| Phone over USB (RNDIS tethering) | Works; tested with few phone models |
| Sharing to the hotspot, Ethernet adapters, Arduino UNO Q | Works |
| Sharing to the Thunderbolt Bridge | Offered, not tested yet |
| Intel Macs | Not tested |
| iPhone as the USB phone | Not supported by the phone link |
| Linux, Windows | Not in this version (stubs); see the [roadmap](ROADMAP.md) |

## Install

You need an administrator account, the Xcode Command Line Tools (`xcode-select --install`) and
[Rust](https://rustup.rs) 1.88 or later.

```sh
git clone https://github.com/PavanGowda1906/Lanloom.git
cd Lanloom
scripts/install.sh        # as yourself, not with sudo; it asks for your password when needed
```

Then:

1. Plug the phone in and turn on **USB tethering** on it (Settings › Hotspot & tethering).
2. Click Lanloom in the menu bar and switch **Routing** on.
3. Under **Internet Sharing › To devices using**, tick the ports to share to.

To change the hotspot's name and password from Lanloom, macOS needs one permission from you:
[Full Disk Access for the service](docs/install.md#full-disk-access).

Update with `git pull && scripts/install.sh`. Uninstall with `scripts/install.sh --uninstall`.

> **About the DMGs on the Releases page:** they are not signed by an identified developer or notarized, and they lack
> the protections `install.sh` sets up. Any program running as you could control the router, or replace the service that
> runs as root. Install from source instead; [the details](docs/install.md#the-dmg) explain why.

## Is it safe?

Lanloom changes network settings and has a service that runs as root, so it is fair to ask.

- By default, that service handles no network packets. DNS and the phone link run in a separate process without
  privileges.
- Only the app you built yourself may give it orders: `install.sh` checks for it by code signature.
- Hotspot devices can use the internet but cannot connect to the Mac, unless you allow it.
- No account, no analytics. Names looked up through its DNS are never logged.
- It connects out on its own only for DNS and for a once-a-minute check that the phone has internet, both to the DNS
  servers you choose (by default 1.1.1.1 and 9.9.9.9). The speed test uses Cloudflare
  and runs only when you start it.

[What it changes on your Mac](docs/how-it-works.md#what-it-changes-on-your-mac) lists everything. To report a security
problem, see [SECURITY.md](SECURITY.md).

## Documentation

| | |
|---|---|
| [Install](docs/install.md) | the installer step by step, first set-up, updating, removing |
| [Using Lanloom](docs/guide.md) | the menu, settings, power-cut backup, lid closed |
| [Troubleshooting](docs/troubleshooting.md) | what the messages mean, slow hotspots, reporting a problem |
| [How it works](docs/how-it-works.md) | the parts, and what is changed on your Mac |
| [Development](docs/development.md) | building, testing, releases, repository layout |
| [Design reference](PLAN.md) | the full design, cited by comments in the code |
| [Roadmap](ROADMAP.md) · [Changelog](CHANGELOG.md) | what is planned, what changed |

## Contributing

Bug reports from other Macs and phones help most right now. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT, see [LICENSE](LICENSE). The phone link builds on the design of TetherKitNext, TetherKit and androidtether; credits
and licences are in [NOTICE.md](crates/backend-macos/NOTICE.md).
