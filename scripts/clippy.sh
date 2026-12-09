#!/bin/sh
# Clippy with warnings as errors. If a self-contained toolchain exists under ../.toolchain (keeps ~/.rustup
# untouched on the original dev machine), use it; otherwise the cargo on PATH.
T="$(cd "$(dirname "$0")/../.." && pwd)/.toolchain"
if [ -d "$T/rustup" ] && [ -x "$HOME/.cargo/bin/cargo" ]; then
  export RUSTUP_HOME="$T/rustup" CARGO_HOME="$T/cargo"
  exec "$HOME/.cargo/bin/cargo" +1.100.1 clippy --workspace --all-targets "$@" -- -D warnings
fi
exec cargo clippy --workspace --all-targets "$@" -- -D warnings
