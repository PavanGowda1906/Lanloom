# Security

Lanloom has a service that runs as root, so security reports are taken seriously.

## Report a problem

Please **do not open a public issue**. Use **Report a vulnerability** on the repository's *Security* tab. If the button
is not there, open an issue that only asks for a private contact, without any details.

Helpful: the version, how you installed it (`install.sh` or DMG), what an attacker needs, and the steps. This is a
small project run in spare time, so there is no promised response time.

Only the latest version gets fixes.

## What Lanloom protects against

- **Programs running as you** cannot change the router's settings or replace its root service. *Only with
  `scripts/install.sh`*, which checks the app by certificate and makes the files belong to root.
- **Hotspot devices** cannot connect to the Mac (unless you allow it) or to the phone's own network.
- **The phone's side** cannot open connections to the Mac or to your devices.
- **Hostile packets and DNS queries** are read in a process without privileges, not in the root service.

## Known limits

- **The DMG on the Releases page lacks the first protection.** Any program running as you can pose as the app, and can
  become root by replacing the service, unless you give the app to root. See [the details](docs/install.md#the-dmg).
- Programs running as you can read the router's status, including the hotspot's name and the connected devices. Other
  accounts on the Mac only see whether the router is up.
- The root service does read the names that hotspot devices give themselves, from the list of addresses macOS hands out.
- Someone with administrator rights on the Mac can do anything. Lanloom does not defend against that.
- Hotspot devices can reach each other, as on any home network.
- The setting `phone.engine_placement = "broker"` moves the phone link into the root service. The default does not.
