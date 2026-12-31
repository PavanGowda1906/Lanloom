# Troubleshooting

## What the menu says

**"Waiting for the phone" with tethering on.** Another phone may be tethering too (pick one in Settings › Phone), or the
phone is listed under `never_use` in your [config file](guide.md#the-config-file). Lanloom needs a phone that offers
RNDIS tethering, which most Android phones do. iPhones do not.

**"The phone is in use by …".** Another program holds the phone's USB tethering, and only one can. Quit it. Lanloom
connects a few seconds after it lets go.

**"The phone is connected but has no internet".** Nothing comes back through the phone. Check its signal, mobile data
and balance, then switch USB tethering off and on. Some networks answer in the internet's place when the balance is used
up; Lanloom does not notice that.

**"… is connected to a router or a tethering phone".** That port brings internet in, so it cannot also be shared to. Use
it as the source instead: *Share from › Ethernet*.

**"Starting…" for a long time.** Internet Sharing stopped on its own, which can happen after sleep. Lanloom restarts it
after 25 seconds, then at growing intervals up to 10 minutes. **Repair Connections** tries at once.

**"Hotspot Settings: Allow Access…".** The service has no [Full Disk Access](install.md#full-disk-access).

## Something does not work as expected

**A device cannot reach this Mac** (File Sharing, Screen Sharing, AirPlay). By default hotspot devices only get the
internet, DNS and `.lan` names. Turn on Settings › Privacy › *Hotspot devices may connect to this Mac*. Devices on wired
ports can always reach it.

**The hotspot is slow on 2.4 GHz.** Wi-Fi and Bluetooth share one chip in the Mac, so Bluetooth audio takes radio time
away. Use a 5 GHz channel, pause AirDrop in Settings, or connect over a cable. On 2.4 GHz, only channels 1, 6 and 11 do
not overlap.

**A cable to a router is not used as the source.** Lanloom recognises an adapter as Ethernet by its name in System
Settings › Network, which has to contain "Ethernet" or "LAN". For another adapter, please
[report its name](../../../issues/new/choose).

**A cabled device stays below 100 Mbit/s.** That is the limit of a 100 Mbit/s USB adapter. Use a gigabit one.

**The Mac does not go to sleep.** With Routing on, a Mac on power stays awake to keep sharing, also with the lid closed.
Turn Routing off, or change Settings › Lid closed and sleep.

## Look closer

One line with the state of everything, without any password:

```sh
"/Applications/Lanloom.app/Contents/Resources/bin/lanloomd" --status
```

The service's log, readable by root only:

```sh
sudo tail -100 /var/log/lanloomd.log
```

`sudo scripts/diag-hotspot.sh` records firewall counters and 30 seconds of traffic while a device fails to load a page.
It changes nothing. **Its output contains your devices' addresses and traffic; do not post it publicly.**

## Put the Mac back to normal

Switching Routing off undoes what Lanloom changed. After a crash, the service does it at its next start. If the network
still looks wrong, restart the Mac: the firewall rules, routes and interfaces Lanloom adds do not outlive a restart.

## Report a problem

Open an [issue](../../../issues/new/choose) with your Mac model, macOS version, phone model, what the menu says and the
`--status` line. Look through log lines before posting: they can contain device names and addresses. Report security
problems [privately](../SECURITY.md).
