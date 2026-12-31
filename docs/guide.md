# Using Lanloom

Everything is in the menu-bar icon.

## The menu

- **Routing** switches everything on or off. Off only stops sharing: the Mac keeps its internet from the phone, unless
  you change that under Settings › This Mac.
- **Internet Sharing**
  - The switch turns sharing on or off.
  - **Share from** picks where the internet comes from. *Automatic* takes the phone while it is tethering, else a cable
    with a router behind it, else the Wi-Fi the Mac has joined.
  - **To devices using** ticks the ports to share to. It lists every port System Settings offers, including boards on
    USB and ports that are not plugged in right now. Untick Wi-Fi to share over cables only.
  - Each change restarts Internet Sharing once, which takes 10 to 30 seconds.
- **Devices on Hotspot** lists who is connected, over Wi-Fi and cable. Rename a device or block its internet.
- **Hotspot Settings…** has the name, password, channel (2.4 GHz: 1–11; 5 GHz: 36–48 and 149–161) and security.
- **Settings…** has the rest, described below.

Two limits come from the Mac's hardware and from networking itself:

- **The Wi-Fi radio does one job at a time.** While it is the hotspot, it cannot also be the source. Sharing the Mac's
  Wi-Fi works to cabled devices only.
- **A port with a router or a tethering phone behind it cannot be shared to.** It would join two networks that both
  hand out addresses. Lanloom refuses it and says why.

## Settings

| Section | What it is for |
|---|---|
| Phone | Which phone to use when there are several, and how long to hold the connection through a USB drop |
| DNS | The DNS servers for the Mac and all devices |
| Wired ports | Ports whose devices have their own fixed addresses, for example a server. Ports ticked in *To devices using* need nothing here |
| Local names | Extra `name.lan` entries. Every device is already reachable under its own name |
| Hotspot without internet | Turn the hotspot off while there is nothing to share |
| Hotspot speed | Pause AirDrop while the hotspot is on. This also pauses Handoff, Universal Control and Sidecar |
| Privacy | Let hotspot devices connect to this Mac (off by default) |
| This Mac | Keep the Mac itself online through the phone while Routing is off |
| Lid closed and sleep | How long to keep running, and at which battery level to stop |
| Power-cut backup | Start sharing by itself in a power cut |
| Mobile data | A warning when today's data passes a limit |

## With the lid closed

While devices use the hotspot, the Mac keeps running with the lid closed. On power there is no time limit. On battery it
goes to sleep when no device has used the hotspot for 30 minutes (adjustable), at the battery limit, or when it gets too
hot.

## Backup for a power cut

There are two ways to have the phone take over when your router is dead. Use one of them.

**Routing on, hotspot only when needed.** Turn on Settings › *Hotspot without internet* and leave Routing on. With no
phone and no router cable plugged in, the Mac is an ordinary device on your Wi-Fi. Plug the phone in and the hotspot
starts; unplug it and the Mac is back on your Wi-Fi about a minute later.

**Routing off, automatic start.** Turn on Settings › *Power-cut backup* and leave Routing off. When the Mac loses its
power and your router's Wi-Fi at the same time, sharing starts by itself. It stops 3 minutes after the power is back.
The phone has to be on USB with tethering on.

For both:

- your router's Wi-Fi needs **Auto-Join** (System Settings › Wi-Fi › Details…), so that the Mac finds its way back;
- the phone needs mobile data. A phone that is only on your router's Wi-Fi has no internet in a power cut either;
- the Mac stays awake while it is on power, to notice the cut. On battery it waits for a source for 10 minutes.

## The config file

Everything you normally need is in Settings. `/Library/Application Support/Lanloom/config.toml` has a few more options,
explained in [the example](../deploy/config.example.toml). The most useful is `phone.never_use`: USB serial numbers of
phones or boards that Lanloom must never open.

Restart the service after editing it: `sudo launchctl kickstart -k system/dev.lanloom.broker`. The service does not start
with a file it cannot read. To check one first:

```sh
"/Applications/Lanloom.app/Contents/Resources/bin/lanloomd" --check-config \
  --config "/Library/Application Support/Lanloom/config.toml" && echo fine
```
