//! Hotspot devices: who is on the LAN bridge right now (its address cache) joined with bootpd's leases (IP, the name
//! the device announced), plus the user's per-device choices (blocked from the internet, custom name), persisted in
//! the state dir. Pure apart from `DevicePrefs::load/save`.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

use platform::LanClient;
use serde::{Deserialize, Serialize};

use crate::ipc::DeviceView;
use crate::leases::LeaseEntry;

/// Devices shown at most (status frames stay small).
pub const MAX_DEVICES: usize = 64;
/// Longest custom / announced name kept.
pub const MAX_NAME: usize = 40;

pub fn mac_str(m: &[u8; 6]) -> String {
    format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
}

/// Accepts `aa:bb:cc:dd:ee:ff` (case-insensitive, 1–2 hex digits per part).
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut n = 0;
    for p in s.trim().split(':') {
        if n == 6 || p.is_empty() || p.len() > 2 {
            return None;
        }
        out[n] = u8::from_str_radix(p, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(out)
}

/// Names come from the devices themselves (DHCP) or the user: keep printable characters only, trimmed and bounded.
pub fn clean_name(s: &str) -> Option<String> {
    let t: String = s.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
    let t = t.trim().to_owned();
    (!t.is_empty()).then_some(t)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevicePrefs {
    /// MAC (lowercase, `mac_str`) → blocked from the internet.
    pub blocked: Vec<String>,
    /// MAC → user-chosen name.
    pub names: BTreeMap<String, String>,
    /// Every MAC ever seen on the hotspot ("new device" notifications).
    pub seen: std::collections::BTreeSet<String>,
}

impl DevicePrefs {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Atomic write (temp file + rename), so a crash never leaves a half-written file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    pub fn is_blocked(&self, mac: &[u8; 6]) -> bool {
        self.blocked.contains(&mac_str(mac))
    }

    pub fn set_blocked(&mut self, mac: &[u8; 6], blocked: bool) {
        let k = mac_str(mac);
        self.blocked.retain(|m| *m != k);
        if blocked {
            self.blocked.push(k);
            self.blocked.sort();
        }
    }

    pub fn set_name(&mut self, mac: &[u8; 6], name: Option<&str>) {
        let k = mac_str(mac);
        match name.and_then(clean_name) {
            Some(n) => {
                self.names.insert(k, n);
            }
            None => {
                self.names.remove(&k);
            }
        }
    }
}

/// The current lease of `mac` on the hotspot subnet: bootpd lists the newest lease first and keeps leases from other
/// subnets (other sharing sessions, VMs) for the same MAC, so filter by subnet and take the latest expiry.
pub fn lease_for<'a>(leases: &'a [LeaseEntry], mac: &[u8; 6], subnet: Option<(Ipv4Addr, u8)>) -> Option<&'a LeaseEntry> {
    leases
        .iter()
        .filter(|e| &e.mac == mac)
        .filter(|e| subnet.is_none_or(|(n, p)| crate::config::network(e.ip, p) == crate::config::network(n, p)))
        .max_by_key(|e| e.expiry)
}

/// What the broker knows about the LAN for naming / addressing devices.
#[derive(Debug, Clone, Default)]
pub struct LanFacts<'a> {
    pub leases: &'a [LeaseEntry],
    /// (mac, ip) from the ARP table: devices with fixed addresses have no lease.
    pub arp: &'a [([u8; 6], Ipv4Addr)],
    /// The hotspot subnet (leases are taken from it).
    pub subnet: Option<(Ipv4Addr, u8)>,
    /// Every LAN subnet (hotspot + own-network wired ports): ARP addresses are accepted from these.
    pub lan_cidrs: &'a [(Ipv4Addr, u8)],
}

impl LanFacts<'_> {
    /// A device's IP: the address it is using now. That is its current lease on the hotspot subnet, unless the ARP
    /// table shows it on a different LAN address and not on the leased one: then the lease is left over from an
    /// earlier DHCP run (e.g. a server that got a lease once, then switched to a fixed address) and the ARP entry
    /// wins. Devices with a fixed address and no lease get their ARP entry.
    pub fn ip_of(&self, mac: &[u8; 6]) -> Option<Ipv4Addr> {
        let in_lan = |ip: &Ipv4Addr| {
            self.lan_cidrs.iter().any(|(n, p)| crate::config::network(*ip, *p) == crate::config::network(*n, *p))
        };
        let live: Vec<Ipv4Addr> = self.arp.iter().filter(|(m, ip)| m == mac && in_lan(ip)).map(|(_, ip)| *ip).collect();
        match lease_for(self.leases, mac, self.subnet) {
            Some(l) if live.is_empty() || live.contains(&l.ip) => Some(l.ip),
            _ => live.first().copied(),
        }
    }

    /// The name the device announced (DHCP).
    pub fn announced(&self, mac: &[u8; 6]) -> Option<String> {
        lease_for(self.leases, mac, self.subnet).and_then(|l| l.name.as_deref()).and_then(clean_name)
    }
}

/// A DNS label from a device name: "Alex's iPhone" → "alexs-iphone". `None` if nothing usable remains.
pub fn dns_label(name: &str) -> Option<String> {
    let mut out = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if (c == '-' || c == ' ' || c == '_' || c == '.') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        // anything else (apostrophes, emoji, …) is dropped
    }
    let out: String = out.trim_matches('-').chars().take(63).collect();
    let out = out.trim_end_matches('-').to_owned();
    (!out.is_empty()).then_some(out)
}

/// Local names for the forwarder: the user's names (Settings) first, then one per device from its custom or
/// announced name (`name.lan`). The first name for a label wins; devices without an IP are skipped.
pub fn local_names(user: &[(String, Ipv4Addr)], devices: &[DeviceView]) -> Vec<(String, Ipv4Addr)> {
    let mut out: Vec<(String, Ipv4Addr)> = Vec::new();
    for (n, ip) in user {
        if !out.iter().any(|(m, _)| m == n) {
            out.push((n.clone(), *ip));
        }
    }
    for d in devices {
        let Some(ip) = d.ip.as_deref().and_then(|s| s.parse::<Ipv4Addr>().ok()) else { continue };
        if d.name.starts_with("Device at ") || d.name == "Unknown device" {
            continue;
        }
        if let Some(label) = dns_label(&d.name)
            && !out.iter().any(|(m, _)| *m == label)
        {
            out.push((label, ip));
        }
    }
    out
}

/// IPs to block: the current lease of every blocked MAC (a device that changes IP is followed on the next pass).
pub fn blocked_ips(lan: &LanFacts<'_>, prefs: &DevicePrefs) -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = prefs.blocked.iter().filter_map(|m| parse_mac(m)).filter_map(|m| lan.ip_of(&m)).collect();
    v.sort();
    v.dedup();
    v
}

/// Is a device seen on this bridge member on a wired port (not the Wi-Fi access point)? Same rule as the menu's.
fn is_wired(via: &str) -> bool {
    !via.starts_with("ap")
}

/// IPs of the devices on wired ports now (e.g. a server): they may reach the Mac while hotspot devices may not.
pub fn wired_ips(clients: &[LanClient], lan: &LanFacts<'_>) -> Vec<Ipv4Addr> {
    let bridge_ip = lan.subnet.map(|(a, _)| a);
    let mut v: Vec<Ipv4Addr> =
        clients.iter().filter(|c| is_wired(&c.via)).filter_map(|c| lan.ip_of(&c.mac)).filter(|ip| Some(*ip) != bridge_ip).collect();
    v.sort();
    v.dedup();
    v
}

/// The device list for the menu: everyone the bridge sees now, plus blocked devices that are away (so they can be
/// unblocked). Online first (most recently active first), then by name.
pub fn list(clients: &[LanClient], lan: &LanFacts<'_>, prefs: &DevicePrefs, online: &dyn Fn(&[u8; 6]) -> bool) -> Vec<DeviceView> {
    let bridge_ip = lan.subnet.map(|(a, _)| a);
    let mut out: Vec<DeviceView> = Vec::new();
    let mut seen: Vec<[u8; 6]> = Vec::new();
    let mut push = |mac: [u8; 6], online: bool, idle: u32, via: &str| {
        if seen.contains(&mac) {
            return;
        }
        seen.push(mac);
        let k = mac_str(&mac);
        let announced = lan.announced(&mac);
        let ip = lan.ip_of(&mac).filter(|ip| Some(*ip) != bridge_ip);
        let fallback = match ip {
            Some(ip) => format!("Device at {ip}"),
            None => "Unknown device".into(),
        };
        out.push(DeviceView {
            name: prefs.names.get(&k).cloned().or(announced.clone()).unwrap_or(fallback),
            announced_name: announced,
            custom_name: prefs.names.contains_key(&k),
            ip: ip.map(|i| i.to_string()),
            online,
            idle_secs: idle,
            wired: is_wired(via),
            blocked: prefs.blocked.contains(&k),
            mac: k,
        });
    };
    for c in clients {
        push(c.mac, online(&c.mac), c.idle_secs, &c.via);
    }
    for m in prefs.blocked.iter().filter_map(|m| parse_mac(m)) {
        push(m, false, 0, "ap");
    }
    out.sort_by(|a, b| b.online.cmp(&a.online).then(a.idle_secs.cmp(&b.idle_secs)).then(a.name.cmp(&b.name)));
    out.truncate(MAX_DEVICES);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(name: &str, ip: [u8; 4], mac: [u8; 6]) -> LeaseEntry {
        LeaseEntry { name: Some(name.into()), ip: Ipv4Addr::from(ip), mac, expiry: u64::from(ip[3]) }
    }
    const LAN: Option<(Ipv4Addr, u8)> = Some((Ipv4Addr::new(192, 168, 2, 1), 24));

    #[test]
    fn lease_choice_ignores_file_order_and_other_subnets() {
        // as on this Mac: newest first, plus a stale lease for the same MAC on another subnet
        let text = "{\n\tname=new\n\tip_address=192.168.2.19\n\thw_address=1,9e:b1:d:3c:4e:a7\n\tlease=0x6b1803a6\n}\n\
                    {\n\tname=old\n\tip_address=192.168.2.5\n\thw_address=1,9e:b1:d:3c:4e:a7\n\tlease=0x6a000000\n}\n\
                    {\n\tname=vm\n\tip_address=192.168.64.13\n\thw_address=1,9e:b1:d:3c:4e:a7\n\tlease=0x7fffffff\n}\n";
        let l = crate::leases::parse(text);
        let mac = [0x9e, 0xb1, 0x0d, 0x3c, 0x4e, 0xa7];
        let e = lease_for(&l, &mac, LAN).unwrap();
        assert_eq!((e.ip, e.name.as_deref()), (Ipv4Addr::new(192, 168, 2, 19), Some("new")));
        assert_eq!(lease_for(&l, &mac, None).unwrap().name.as_deref(), Some("vm"), "without a subnet: latest expiry");
    }
    const IPHONE: [u8; 6] = [0x3a, 0xb2, 0x07, 0x44, 0xc1, 0x5e];
    const MOTO: [u8; 6] = [0x9e, 0xa8, 0xf6, 0xdf, 0x2e, 0x2e];

    #[test]
    fn list_joins_cache_with_leases_and_keeps_blocked_offline_devices() {
        let leases = vec![
            lease("example-iphone", [192, 168, 2, 17], IPHONE), // newest first, as bootpd writes; latest expiry wins
            lease("old-name", [192, 168, 2, 5], IPHONE),
            lease("motorola-edge-50", [192, 168, 2, 16], MOTO),
        ];
        let clients = vec![LanClient { mac: IPHONE, via: "ap1".into(), idle_secs: 30 }];
        let mut prefs = DevicePrefs::default();
        prefs.set_blocked(&MOTO, true);
        prefs.set_name(&IPHONE, Some("  Alex\u{7}'s phone "));
        let facts = LanFacts { leases: &leases, subnet: LAN, ..Default::default() };
        let l = list(&clients, &facts, &prefs, &|_| true);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].name, "Alex's phone");
        assert!(l[0].custom_name && l[0].online && !l[0].blocked && !l[0].wired);
        assert_eq!(l[0].ip.as_deref(), Some("192.168.2.17"));
        assert_eq!(l[0].announced_name.as_deref(), Some("example-iphone"));
        assert_eq!(l[1].name, "motorola-edge-50");
        assert!(!l[1].online && l[1].blocked, "blocked devices stay listed while away");
        assert_eq!(blocked_ips(&facts, &prefs), vec![Ipv4Addr::new(192, 168, 2, 16)]);
    }

    #[test]
    fn only_wired_devices_may_reach_the_mac() {
        const DEB: [u8; 6] = [0x02, 0x5a, 0x11, 0x22, 0x33, 0x44];
        let leases = vec![
            LeaseEntry { name: Some("deb".into()), ip: Ipv4Addr::new(192, 168, 2, 250), mac: DEB, expiry: 10 },
            LeaseEntry { name: Some("iPhone".into()), ip: Ipv4Addr::new(192, 168, 2, 17), mac: IPHONE, expiry: 10 },
        ];
        let cidrs = [(Ipv4Addr::new(192, 168, 2, 1), 24)];
        let lan = LanFacts { leases: &leases, arp: &[], subnet: Some((Ipv4Addr::new(192, 168, 2, 1), 24)), lan_cidrs: &cidrs };
        let clients = vec![
            LanClient { mac: DEB, via: "en11".into(), idle_secs: 1 },
            LanClient { mac: IPHONE, via: "ap1".into(), idle_secs: 1 },
        ];
        assert_eq!(wired_ips(&clients, &lan), vec![Ipv4Addr::new(192, 168, 2, 250)]);
    }

    #[test]
    fn fixed_address_devices_get_their_ip_from_arp_and_can_be_blocked() {
        const DEB: [u8; 6] = [0x02, 0x5a, 0x11, 0x22, 0x33, 0x44];
        let arp = [(DEB, Ipv4Addr::new(192, 168, 5, 10)), (IPHONE, Ipv4Addr::new(10, 136, 188, 5))];
        let cidrs = [(Ipv4Addr::new(192, 168, 2, 0), 24), (Ipv4Addr::new(192, 168, 0, 0), 16)];
        let facts = LanFacts { leases: &[], arp: &arp, subnet: LAN, lan_cidrs: &cidrs };
        let clients = vec![LanClient { mac: DEB, via: "en11".into(), idle_secs: 1 }];
        let mut prefs = DevicePrefs::default();
        let l = list(&clients, &facts, &prefs, &|_| true);
        assert_eq!(l[0].ip.as_deref(), Some("192.168.5.10"));
        assert_eq!(l[0].name, "Device at 192.168.5.10");
        assert!(l[0].wired);
        assert_eq!(facts.ip_of(&IPHONE), None, "ARP entries outside the LAN (the phone link) are ignored");
        prefs.set_blocked(&DEB, true);
        assert_eq!(blocked_ips(&facts, &prefs), vec![Ipv4Addr::new(192, 168, 5, 10)]);
    }

    #[test]
    fn a_left_over_lease_loses_to_the_address_the_device_is_using() {
        const DEB: [u8; 6] = [0x02, 0x5a, 0x11, 0x22, 0x33, 0x44];
        let cidrs = [(Ipv4Addr::new(192, 168, 2, 0), 24)];
        let leases = vec![lease("deb", [192, 168, 2, 12], DEB)];
        // got .12 from DHCP once, now runs on a fixed .250
        let arp = [(DEB, Ipv4Addr::new(192, 168, 2, 250))];
        let facts = LanFacts { leases: &leases, arp: &arp, subnet: LAN, lan_cidrs: &cidrs };
        assert_eq!(facts.ip_of(&DEB), Some(Ipv4Addr::new(192, 168, 2, 250)));
        assert_eq!(facts.announced(&DEB).as_deref(), Some("deb"), "its announced name is still used");
        // the lease is in use (ARP has it too, plus an old entry): the lease wins
        let arp2 = [(DEB, Ipv4Addr::new(192, 168, 2, 250)), (DEB, Ipv4Addr::new(192, 168, 2, 12))];
        let facts2 = LanFacts { leases: &leases, arp: &arp2, subnet: LAN, lan_cidrs: &cidrs };
        assert_eq!(facts2.ip_of(&DEB), Some(Ipv4Addr::new(192, 168, 2, 12)));
        // nothing in ARP yet (just joined): the lease
        let facts3 = LanFacts { leases: &leases, arp: &[], subnet: LAN, lan_cidrs: &cidrs };
        assert_eq!(facts3.ip_of(&DEB), Some(Ipv4Addr::new(192, 168, 2, 12)));
    }

    #[test]
    fn automatic_local_names() {
        assert_eq!(dns_label("Alex's iPhone").as_deref(), Some("alexs-iphone"));
        assert_eq!(dns_label("POCO-M3").as_deref(), Some("poco-m3"));
        assert_eq!(dns_label("  --Galaxy  J6--").as_deref(), Some("galaxy-j6"));
        assert_eq!(dns_label("🙂"), None);
        let dev = |name: &str, ip: &str| DeviceView { name: name.into(), ip: Some(ip.into()), ..Default::default() };
        let names = local_names(
            &[("deb".into(), Ipv4Addr::new(192, 168, 5, 10))],
            &[dev("Alex's iPhone", "192.168.2.17"), dev("deb", "192.168.2.99"), dev("Device at 192.168.2.40", "192.168.2.40")],
        );
        assert_eq!(
            names,
            vec![("deb".into(), Ipv4Addr::new(192, 168, 5, 10)), ("alexs-iphone".into(), Ipv4Addr::new(192, 168, 2, 17))],
            "the user's name wins; unnamed devices get no name"
        );
    }

    #[test]
    fn prefs_roundtrip_and_unblock() {
        let dir = std::env::temp_dir().join(format!("lanloom-devices-{}", std::process::id()));
        let p = dir.join("devices.json");
        let mut prefs = DevicePrefs::default();
        prefs.set_blocked(&IPHONE, true);
        prefs.set_blocked(&IPHONE, true);
        assert_eq!(prefs.blocked.len(), 1, "no duplicates");
        prefs.set_name(&MOTO, Some("Moto"));
        prefs.save(&p).unwrap();
        let back = DevicePrefs::load(&p);
        assert_eq!(back, prefs);
        let mut back = back;
        back.set_blocked(&IPHONE, false);
        back.set_name(&MOTO, Some("   "));
        assert!(back.blocked.is_empty() && back.names.is_empty(), "blank name = back to the announced one");
        assert_eq!(DevicePrefs::load(&dir.join("missing.json")), DevicePrefs::default());
        std::fs::write(&p, "{ not json").unwrap();
        assert_eq!(DevicePrefs::load(&p), DevicePrefs::default(), "a corrupt file never breaks routing");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn macs_and_names() {
        assert_eq!(parse_mac("3A:B2:7:44:C1:5E"), Some(IPHONE));
        assert_eq!(parse_mac("1c:e2:09:66:f1"), None);
        assert_eq!(parse_mac("3a:b2:07:44:c1:5e:00"), None);
        assert_eq!(mac_str(&IPHONE), "3a:b2:07:44:c1:5e");
        assert_eq!(clean_name("\u{0}\n"), None);
        assert_eq!(clean_name(&"x".repeat(100)).map(|s| s.len()), Some(MAX_NAME));
        let many: Vec<LanClient> =
            (0..100u8).map(|i| LanClient { mac: [2, 0, 0, 0, 0, i], via: "ap1".into(), idle_secs: 0 }).collect();
        let facts = LanFacts { subnet: LAN, ..Default::default() };
        assert_eq!(list(&many, &facts, &DevicePrefs::default(), &|_| true).len(), MAX_DEVICES);
    }
}
