//! Private phone link: userspace RNDIS. Nothing outside `backend-macos` sees these types (PLAN.md §2.5).
//! Pure layers (codec, wire, dhcp, link, control, engine) compile on every OS so their tests run everywhere;
//! the nusb adapter and the feth/BPF/AF_ROUTE syscalls are macOS-only.

pub mod control;
pub mod dhcp;
pub mod engine;
pub mod link;
/// Who holds the phone when we cannot claim it (pure naming + a read-only IORegistry lookup on macOS).
pub mod owner;
pub mod rndis;
pub mod wire;

/// Read-only discovery and serial pinning from the IORegistry via nusb (never opens a device).
#[cfg(target_os = "macos")]
pub mod discover;
/// feth / BPF / AF_ROUTE / address syscalls (root at runtime; layouts unit-tested).
#[cfg(target_os = "macos")]
pub mod sys;
/// nusb transports for the engine.
#[cfg(target_os = "macos")]
pub mod usb;
/// Broker side: feth pair + BPF + journal, applies engine reports.
#[cfg(target_os = "macos")]
pub mod host;
