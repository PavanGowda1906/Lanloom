//! macOS backend (PLAN.md §2.4). The phone link (userspace RNDIS: nusb + feth/BPF) is private to this crate:
//! `platform`/`router-core` only ever see the generic phone-link types (§2.5).
//!
//! Design notes and parts of the RNDIS field layout follow TetherKitNext (MIT, Issen Software Group), its upstream
//! TetherKit (MIT), and aarif2/androidtether (MIT). See NOTICE.md.

pub mod mac;
pub mod phone_link;

#[cfg(target_os = "macos")]
pub use mac::backend::{MacBackend, MacLinkEngine, MacPowerFacts, bind_dns_sync};
