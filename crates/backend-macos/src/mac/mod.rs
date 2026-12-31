//! macOS mechanisms behind `MacBackend`. `cmd`, `pf` and `parse` are pure and compile everywhere.

pub mod cmd;
pub mod events;
pub mod parse;
pub mod pf;

#[cfg(target_os = "macos")]
pub mod backend;
#[cfg(target_os = "macos")]
pub mod counters;
#[cfg(target_os = "macos")]
pub mod hotspot;
#[cfg(target_os = "macos")]
pub mod power;
#[cfg(target_os = "macos")]
pub mod presence;
#[cfg(target_os = "macos")]
pub mod reach;
#[cfg(target_os = "macos")]
pub mod sc;
#[cfg(target_os = "macos")]
pub mod watch;
