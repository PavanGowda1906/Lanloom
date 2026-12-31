# Scripts

| Script | Who it is for | What it does |
|---|---|---|
| `install.sh` | everyone | installs, updates and (`--uninstall`) removes Lanloom |
| `make-app.sh` | developers | builds `build/Lanloom.app` |
| `clippy.sh` | developers | the linter, warnings count as errors |
| `router.sh` | developers | runs Lanloom without installing, then checks that everything was undone (`sudo`) |
| `diag-hotspot.sh` | troubleshooting | records firewall counters and 30 s of traffic; changes nothing (`sudo`) |
| `soak-report.sh` | developers | summarises a long `router.sh` run |
| `phone-internet.sh` | developers | only the phone link, for this Mac alone, until Ctrl+C (`sudo`) |
| `live-tr3-tr4.sh` | developers | walks through live tests of the phone link: speed, re-plugging, phone restart (`sudo`, adb) |
| `retire-legacy.sh` | a few | switches off other tethering helpers that get in the way: AndroidTether, sleepwatcher hooks, an old `com.user.macnat` job. Asks before each and writes an undo script (`sudo`) |

`phone-internet.sh` and `live-tr3-tr4.sh` need `LANLOOM_PHONE_SERIAL`, the USB serial number of your phone.
