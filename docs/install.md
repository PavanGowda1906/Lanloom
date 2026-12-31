# Install

## From source (recommended)

```sh
git clone https://github.com/PavanGowda1906/Lanloom.git
cd Lanloom
scripts/install.sh
```

Run it as yourself, not with `sudo`. The first build takes a few minutes. The installer:

1. checks that the build tools are there;
2. creates a code-signing certificate for this Mac, once, in a keychain only root can read. Programs running as you
   cannot sign with it;
3. builds the app and its two services, and signs them with that certificate;
4. checks that the new version can use your config, then installs `/Applications/Lanloom.app` and
   `/Library/Application Support/Lanloom/config.toml`, both owned by root. Only programs signed with that certificate
   may change the router's settings;
5. lets Lanloom's DNS through the macOS firewall, if the firewall is on;
6. registers the background service. macOS may ask you to allow **Lanloom** in System Settings › General › Login Items.
   If macOS refuses a service signed this way, the installer adds it as a system service in `/Library/LaunchDaemons`;
7. sets the app to open at login and starts it.

## First set-up

1. On the phone: plug in the cable and turn on **USB tethering** (Settings › Hotspot & tethering).
2. In System Settings › Sharing there is normally nothing to do: Lanloom sets Internet Sharing up and switches it. Only
   on a Mac whose hotspot was never set up, set its password there once. macOS creates the password's keychain entry
   then, and Lanloom can change it afterwards.
3. Grant Full Disk Access, if you want to change the hotspot's settings from Lanloom (below).
4. Click Lanloom in the menu bar and switch **Routing** on.

### Full Disk Access

macOS protects the hotspot's settings even from services running as root, and only you can lift that. While the
permission is missing, the menu shows **Hotspot Settings: Allow Access…**, which opens the right list and shows the file
to drag in.

By hand: System Settings › Privacy & Security › **Full Disk Access** › **+**, press ⌘⇧G, and add the file that exists on
your Mac:

- `/Library/Application Support/Lanloom/bin/lanloomd`, or
- `/Applications/Lanloom.app/Contents/Resources/bin/lanloomd` if the first one is not there.

The service notices within a minute. Updates keep the permission. If the installer says it made a **new certificate**,
remove the old entry with **−** and add it again: switching it off and on is not enough.

## Update

```sh
git pull
scripts/install.sh
```

Sharing stops for a moment while the service restarts. Your settings are kept, including edits to the installed
`config.toml`. If the config changes, the one before is kept beside it as `config.toml.bak-<time>`.

If the new version does not start, the installer puts the previous one back. It can do this when the service runs from
`/Library/LaunchDaemons`; with a Login Items service, install the older version again (`git checkout <version>`, then
`scripts/install.sh`).

## Remove

```sh
scripts/install.sh --uninstall
```

This removes the app, its services and the firewall exception. Four things stay, for you to delete if you like:

- `/Library/Application Support/Lanloom` (config and signing certificate);
- `/var/db/lanloom` (settings, device names, data use);
- `/var/log/lanloomd.log`;
- the network service **TetherSource**, switched off (System Settings › Network).

## The DMG

Each release has a DMG. It is ad-hoc signed: no Apple Developer ID, not notarized. The way from
DMG to a running service has not been tested from start to end, and it is **less safe** than installing from source:

- the service only checks the app's name, not a certificate, so any program running as you could pose as Lanloom;
- an app you drag to Applications belongs to you, and the service runs as root from inside it. A program running as you
  could replace that service and so become root.

Use it only to look around on a Mac where that does not matter:

1. Drag **Lanloom** to Applications.
2. Give it to root, which closes the second gap: `sudo chown -R root:wheel /Applications/Lanloom.app`
3. macOS blocks the first start. Allow it under System Settings › Privacy & Security, or run
   `sudo xattr -dr com.apple.quarantine /Applications/Lanloom.app`.
4. Register the service, then approve it under Login Items:
   `/Applications/Lanloom.app/Contents/MacOS/Lanloom --daemon register`
