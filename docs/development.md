# Development

You need the Xcode Command Line Tools and Rust 1.88 or later.

## Build

```sh
scripts/make-app.sh          # build/Lanloom.app, ad-hoc signed
```

It uses half the processor cores; `CARGO_BUILD_JOBS=8` changes that. `LANLOOM_VERSION=2026.12.31` sets the version
(default: today).

## Test

```sh
cargo test --workspace
scripts/clippy.sh
swift test --package-path macos/Lanloom
```

None of these need root, and none change the Mac's network: they run against a model of it (`crates/backend-fake`). For
that reason they say nothing about the real Internet Sharing, USB or Wi-Fi.

The normal run includes short simulations. After bigger changes, run longer ones:

```sh
STORM_SEEDS=20 cargo test -p lanloomd --test storm -- --nocapture --test-threads=2   # power cuts, sleep, crashes
CABLE_SEEDS=90 cargo test -p backend-macos --lib any_bad_cable                       # USB drops, lost and doubled data
GARBAGE_ROUNDS=1000000 cargo test -p backend-macos -p router-core --test garbage     # damaged and hostile data
GARBAGE_ROUNDS=400000 cargo test -p net-services --lib damaged                       # the same for DNS
```

How to replay one storm is at the top of `crates/lanloomd/tests/storm.rs`.

The app (Swift) and the service (Rust) check the same message samples, in `macos/Lanloom/Tests/LanloomTests/Contract`.
After changing a message on purpose, run both test suites once with `UPDATE_CONTRACT=1`.

## Try it on the real Mac without installing

```sh
scripts/make-app.sh
sudo scripts/router.sh
```

This runs everything in the foreground with a temporary config and prints a line whenever something changes. Ctrl+C stops
it and checks that the Mac is as it was before. Quit an installed Lanloom first. Logs go to `../logs` next to the
repository, or to `$LANLOOM_LOG_ROOT`.

The other scripts are described in [scripts/README.md](../scripts/README.md).

## Your own settings

Put values for your machine in `deploy/config.local.toml`. Git ignores it, and `install.sh` and `router.sh` use it
instead of `config.example.toml`. While it exists, it also wins over edits to the installed config.

## Continuous integration

- `ci.yml` runs the tests, the linter and a build on every pull request and on `main`. It publishes nothing.
- `release.yml` publishes a release, and runs only when a maintainer starts it (Actions › release › *Run workflow*, or
  `gh workflow run release.yml`). It does the same checks, then publishes `main` as `Lanloom-YYYY.MM.DD-<run>.dmg`.

## Repository layout

| Path | What |
|---|---|
| `crates/platform` | the boundary to the operating system (`PlatformBackend`) |
| `crates/router-core` | settings, decisions, messages, devices, data use; no system calls |
| `crates/backend-macos` | macOS: Internet Sharing, firewall, power, the phone link |
| `crates/net-services` | DNS forwarder and `.lan` names |
| `crates/lanloomd` | the root service |
| `crates/lanloom-dataplane` | the process without privileges |
| `crates/backend-fake` | the model of a Mac that tests use |
| `crates/backend-linux`, `-windows` | stubs |
| `macos/Lanloom` | the menu-bar app (SwiftUI) |
| `scripts`, `deploy` | build, install, diagnostics; example config |

Comments in the code cite [PLAN.md](../PLAN.md) by section, so its section numbers must not change.
