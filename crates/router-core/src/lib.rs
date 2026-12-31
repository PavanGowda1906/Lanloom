//! lanloom core: everything that decides, nothing that touches the OS (PLAN.md §2.1, §4).

pub mod backup;
pub mod config;
pub mod devices;
pub mod dp;
pub mod faults;
pub mod files;
pub mod follow;
pub mod hotspot;
pub mod internet;
pub mod ipc;
pub mod lease;
pub mod leases;
pub mod lid;
pub mod notify;
pub mod presence;
pub mod reconcile;
pub mod settings;
pub mod supervisor;
pub mod usage;
