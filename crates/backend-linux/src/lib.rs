//! Linux backend (PLAN.md §2.4, M9).
//!
//! The phone link is the kernel's own RNDIS driver (no userspace engine, so `LinkEngine = NoEngine`); the LAN is
//! Lanloom's own bridge with hostapd and dnsmasq; NAT is an nftables table of its own. Only the standard tools are
//! used (`ip`, `bridge`, `iw`, `nft`, `hostapd`, `dnsmasq`), every call through the guard in `cmd`.
//!
//! Pure Rust over `/sys`, `/proc` and those tools, so the crate also builds (and its tests run) on other Unixes.

#![cfg(unix)]

pub mod backend;
pub mod cmd;
pub mod lan;
pub mod link;
pub mod nft;
pub mod sysfs;

pub use backend::{LinuxBackend, Paths};
pub use link::InboxLink;

#[cfg(test)]
mod backend_tests;
