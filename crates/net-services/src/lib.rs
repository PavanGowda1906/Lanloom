//! DNS forwarder for the LAN and the Mac (PLAN.md §3.6, §7 Q1):
//! - local zone (`<name>.<domain>` → A) answered directly; unknown names in the zone get NXDOMAIN;
//! - everything else: bounded TTL cache, then upstreams in order (configured resolvers first, then the phone's DHCP
//!   DNS as fallback), UDP with TCP retry on truncation;
//! - all failures → SERVFAIL fast; malformed queries are dropped.

pub mod dns;
