//! Broker → data-plane protocol over the inherited socketpair (PLAN.md §2.2). Framing = `ipc::encode`/`Decoder`.
//! The first message (`Init`) carries the fds via SCM_RIGHTS: [dns udp, dns tcp (if `dns_sockets`), link fds…, link
//! control].

use std::net::Ipv4Addr;

use platform::PhoneLinkSpec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DnsInit {
    pub upstreams: Vec<Ipv4Addr>,
    pub phone_fallback: Vec<Ipv4Addr>,
    pub local_domain: String,
    pub local_records: Vec<(String, Ipv4Addr)>,
    pub cache_entries: usize,
    /// LAN subnets allowed to query.
    #[serde(default)]
    pub allowed: Vec<(Ipv4Addr, u8)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Init {
    pub dns: DnsInit,
    /// The first two fds are the DNS udp/tcp sockets. False while the LAN address doesn't exist yet (Internet Sharing
    /// off): the process then carries only the link engine.
    #[serde(default = "yes")]
    pub dns_sockets: bool,
    /// Present when the phone-link engine runs in the data plane (§7 Q6); the last two fds are BPF + control.
    pub link: Option<PhoneLinkSpec>,
    pub drop_privileges: bool,
    pub sandbox: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum DpMsg {
    Init(Init),
    SetPhoneDns { servers: Vec<Ipv4Addr> },
    SetUpstreams { servers: Vec<Ipv4Addr> },
    SetLocalNames { records: Vec<(String, Ipv4Addr)> },
    SetAllowed { nets: Vec<(Ipv4Addr, u8)> },
    Shutdown,
}

/// The `sandbox_init` profile (§5.2, fixed 2026-12-06): port-53 upstreams only, passed fds, optional IOKit USB.
/// Best-effort; verified in M5. SBPL.
pub fn sandbox_profile(usb_engine: bool) -> String {
    let mut p = String::from(
        "(version 1)\n(deny default)\n(allow process-fork (with no-report))\n(deny process-exec)\n\
         (allow signal (target self))\n(allow sysctl-read)\n(allow system-socket)\n\
         (allow network-outbound (remote ip \"*:53\"))\n(allow network-inbound (local ip \"*:53\") (local ip \"*:5354\"))\n\
         (allow file-read* (literal \"/dev/null\") (literal \"/dev/urandom\"))\n(allow file-write* (literal \"/dev/null\"))\n",
    );
    if usb_engine {
        p.push_str(
            "(allow iokit-open (iokit-user-client-class \"IOUSBHostInterfaceUserClient\" \"IOUSBHostDeviceUserClient\"))\n\
             (allow mach-lookup (global-name \"com.apple.iokit.powerdxpc\"))\n(allow file-read* (literal \"/dev/bpf\") (regex #\"^/dev/bpf[0-9]+$\"))\n",
        );
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{Decoder, encode};

    #[test]
    fn roundtrip() {
        let m = DpMsg::SetPhoneDns { servers: vec![Ipv4Addr::new(10, 136, 188, 61)] };
        let mut d = Decoder::default();
        d.feed(&encode(&m).unwrap());
        assert_eq!(d.next_msg::<DpMsg>().unwrap(), Some(m));
    }

    #[test]
    fn profile_has_no_adb_and_usb_only_when_asked() {
        let p = sandbox_profile(false);
        assert!(!p.contains("5037"));
        assert!(!p.contains("iokit"));
        assert!(p.contains("*:53"));
        assert!(sandbox_profile(true).contains("IOUSBHostInterfaceUserClient"));
    }
}
