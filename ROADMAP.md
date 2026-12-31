# Roadmap

What comes next, in order of importance. There are no dates: this is a spare-time project. The design behind it is in
[PLAN.md](PLAN.md).

## 1. Safe to install for everyone

- [ ] A download that is as safe as installing from source. This needs an Apple Developer ID (99 US dollars a year) for
      signing and notarizing. Until then, installing from source is the recommended way.
- [ ] Ship the licence texts of the libraries Lanloom uses inside the download.
- [ ] Test installing, updating and removing on a Mac that has never had Lanloom.

## 2. Known to work on more than one Mac

- [ ] Reports from other Apple Silicon Macs, macOS versions and phones, collected in a compatibility table.
- [ ] Intel Macs: build and test.
- [ ] Sharing to the Thunderbolt Bridge: test.
- [ ] macOS in other languages, where the name of the Wi-Fi port may be translated: test.
- [ ] Two users logged in at once: *Stop Sharing & Quit* only works for the one who opened Lanloom first.
- [ ] Long runs on real hardware, over days with sleep and power cuts.

## 3. Easier to use

- [ ] An app icon, and screenshots in the README.
- [ ] A first-start guide in the app: phone, permissions, ports.
- [ ] A "copy report" button that leaves out names and addresses.
- [ ] Settings › Wired ports and *Share from › Ethernet* recognise every adapter. Today they go by its name, which has to
      contain "Ethernet" or "LAN".

## 4. Other systems

- [ ] Linux: proposed in [pull request #1](https://github.com/PavanGowda1906/Lanloom/pull/1), not reviewed yet.
- [ ] Windows: not started.

## Not planned

- An app on the phone, or anything that needs adb.
- Editing the Mac's main firewall rules without asking.
- Getting around a mobile provider's limits on tethering.
