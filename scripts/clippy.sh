#!/bin/sh
# Clippy via a self-contained toolchain under ../.toolchain (keeps ~/.rustup untouched).
export RUSTUP_HOME="$(cd "$(dirname "$0")/../.." && pwd)/.toolchain/rustup"
export CARGO_HOME="$(cd "$(dirname "$0")/../.." && pwd)/.toolchain/cargo"
exec "$HOME/.cargo/bin/cargo" +1.100.1 clippy --workspace --all-targets "$@" -- -D warnings
