//! Pure parsers for read-only status commands (`pmset`, `networksetup`, `ifconfig`).

use std::net::Ipv4Addr;

/// `pmset -g batt` → (percent, on_ac).
pub fn batt(out: &str) -> (Option<u8>, bool) {
    let on_ac = out.contains("'AC Power'");
    let pct = out
        .lines()
        .find(|l| l.contains("InternalBattery"))
        .and_then(|l| l.split('\t').nth(1).or_else(|| l.split_whitespace().nth(2)))
        .and_then(|f| f.split('%').next())
        .and_then(|n| n.trim().parse::<u8>().ok());
    (pct, on_ac)
}

/// `pmset -g therm` → thermal pressure critical? (CPU speed limit below 50 % or an explicit warning level).
pub fn thermal_critical(out: &str) -> bool {
    let limit = out
        .lines()
        .find_map(|l| l.split_once("CPU_Speed_Limit").map(|(_, r)| r.trim_start_matches([' ', '=', '\t'])))
        .and_then(|v| v.trim().parse::<u32>().ok());
    limit.is_some_and(|l| l < 50) || out.contains("Thermal warning level set to 2") || out.contains("thermal pressure: Critical")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceListing {
    pub name: String,
    pub enabled: bool,
}

/// `networksetup -listallnetworkservices` (first line is a notice; `*` prefix = disabled).
pub fn services(out: &str) -> Vec<ServiceListing> {
    out.lines()
        .skip_while(|l| l.starts_with("An asterisk"))
        .filter(|l| !l.trim().is_empty())
        .map(|l| match l.strip_prefix('*') {
            Some(n) => ServiceListing { name: n.to_owned(), enabled: false },
            None => ServiceListing { name: l.to_owned(), enabled: true },
        })
        .collect()
}

/// `networksetup -getinfo <service>` → IP address.
pub fn service_ip(out: &str) -> Option<Ipv4Addr> {
    out.lines().find_map(|l| l.strip_prefix("IP address: ")).and_then(|v| v.trim().parse().ok())
}

/// `arp -an` → complete entries (interface, IPv4, MAC); incomplete and broadcast/multicast entries are skipped.
/// Line: `? (192.168.2.10) at 3e:21:d1:55:38:1f on bridge100 ifscope [bridge]`.
pub fn arp_an(out: &str) -> Vec<(String, Ipv4Addr, [u8; 6])> {
    let mut v = Vec::new();
    for l in out.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 6 || f[2] != "at" || f[4] != "on" {
            continue;
        }
        let ip = f[1].trim_start_matches('(').trim_end_matches(')').parse::<Ipv4Addr>();
        let mac = loose_mac(f[3]);
        if let (Ok(ip), Some(mac)) = (ip, mac)
            && mac != [0xff; 6]
            && mac[0] & 0x01 == 0
        {
            v.push((f[5].to_owned(), ip, mac));
        }
    }
    v
}

/// `networksetup -listnetworkserviceorder` → (service, hardware port, device, enabled).
pub fn service_order(out: &str) -> Vec<(String, String, String, bool)> {
    let mut v = Vec::new();
    let mut cur: Option<(String, bool)> = None;
    for l in out.lines().map(str::trim) {
        if let Some(rest) = l.strip_prefix('(').and_then(|r| r.split_once(") ")).map(|(_, n)| n)
            && !l.starts_with("(Hardware Port:")
        {
            let (name, enabled) = match rest.strip_prefix('*') {
                Some(n) => (n, false),
                None => (rest, true),
            };
            cur = Some((name.to_owned(), enabled));
        } else if let Some(inner) = l.strip_prefix("(Hardware Port: ").and_then(|r| r.strip_suffix(')'))
            && let Some((hw, dev)) = inner.rsplit_once(", Device: ")
            && let Some((name, enabled)) = cur.take()
        {
            v.push((name, hw.to_owned(), dev.to_owned(), enabled));
        }
    }
    v
}

/// `networksetup -listallhardwareports` → (hardware port, device). Also ports without a network service.
pub fn hardware_ports(out: &str) -> Vec<(String, String)> {
    let mut v = Vec::new();
    let mut name = None;
    for l in out.lines().map(str::trim) {
        if let Some(n) = l.strip_prefix("Hardware Port: ") {
            name = Some(n.to_owned());
        } else if let Some(dev) = l.strip_prefix("Device: ")
            && let Some(n) = name.take()
        {
            v.push((n, dev.to_owned()));
        }
    }
    v
}

/// Is this hardware port a wired Ethernet port (not Wi-Fi, a bridge, loopback, or a phone's tether port)?
pub fn is_ethernet_port(hw: &str, dev: &str) -> bool {
    let h = hw.to_ascii_lowercase();
    dev.starts_with("en") && (h.contains("ethernet") || h.contains("lan") || h.contains("thunderbolt ethernet"))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeInfo {
    pub members: Vec<String>,
    pub addrs: Vec<(Ipv4Addr, u8)>,
    /// Learned client MACs from the bridge's address cache: (mac, member interface, seconds until expiry).
    pub cache: Vec<([u8; 6], String, u32)>,
    /// Address-cache timeout (`timeout N` in the bridge configuration), seconds.
    pub cache_timeout: u32,
}

/// `3a:b2:7:44:c1:5e` (unpadded hex, as ifconfig prints it) → bytes.
pub fn loose_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut n = 0;
    for p in s.split(':') {
        if n == 6 || p.is_empty() || p.len() > 2 {
            return None;
        }
        out[n] = u8::from_str_radix(p, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(out)
}

/// `ifconfig bridge100` → members and IPv4 addresses.
pub fn bridge(out: &str) -> BridgeInfo {
    let mut b = BridgeInfo { cache_timeout: 1200, ..Default::default() };
    let mut in_cache = false;
    for l in out.lines().map(str::trim) {
        if l == "Address cache:" {
            in_cache = true;
            continue;
        }
        if in_cache {
            // "3a:b2:7:44:c1:5e Vlan1 ap1 1167 flags=0<>"
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 4
                && f[1].starts_with("Vlan")
                && let (Some(mac), Ok(secs)) = (loose_mac(f[0]), f[3].parse::<u32>())
            {
                b.cache.push((mac, f[2].to_owned(), secs));
                continue;
            }
            in_cache = false;
        }
        if let Some(i) = l.find("timeout ")
            && let Some(t) = l[i + 8..].split_whitespace().next().and_then(|t| t.parse().ok())
        {
            b.cache_timeout = t;
        }
        if let Some(rest) = l.strip_prefix("member: ") {
            if let Some(m) = rest.split_whitespace().next() {
                b.members.push(m.to_owned());
            }
        } else if let Some(rest) = l.strip_prefix("inet ") {
            let mut it = rest.split_whitespace();
            let ip = it.next().and_then(|s| s.parse::<Ipv4Addr>().ok());
            let mask = it
                .skip_while(|t| *t != "netmask")
                .nth(1)
                .and_then(|m| u32::from_str_radix(m.trim_start_matches("0x"), 16).ok());
            if let (Some(ip), Some(m)) = (ip, mask) {
                b.addrs.push((ip, m.leading_ones() as u8));
            }
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset() {
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=12345)\t95%; charged; 0:00 remaining present: true\n";
        assert_eq!(batt(ac), (Some(95), true));
        let bat = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t18%; discharging; 1:02 remaining present: true\n";
        assert_eq!(batt(bat), (Some(18), false));
        assert_eq!(batt("Now drawing from 'AC Power'\n"), (None, true), "desktop");
        assert!(!thermal_critical("Note: No thermal warning level has been recorded\nCPU_Speed_Limit \t= 100\n"));
        assert!(thermal_critical("CPU_Speed_Limit \t= 30\n"));
    }

    #[test]
    fn networksetup() {
        let out = "An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nV2437 2\n*TetherSource\nTailscale\n";
        let s = services(out);
        assert_eq!(s.len(), 4);
        assert_eq!(s[2], ServiceListing { name: "TetherSource".into(), enabled: false });
        assert_eq!(service_ip("Manual Configuration\nIP address: 172.20.42.42\nSubnet mask: 255.255.255.255\n"), Some(Ipv4Addr::new(172, 20, 42, 42)));
    }

    #[test]
    fn ifconfig_bridge() {
        let out = "bridge100: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tinet 192.168.2.1 netmask 0xffffff00 broadcast 192.168.2.255\n\tinet 192.168.5.2 netmask 0xffffff00 broadcast 192.168.5.255\n\tConfiguration:\n\tmember: ap1 flags=3<LEARNING,DISCOVER>\n\tmember: en11 flags=3<LEARNING,DISCOVER>\n";
        let b = bridge(out);
        assert_eq!(b.members, vec!["ap1", "en11"]);
        assert_eq!(b.addrs, vec![(Ipv4Addr::new(192, 168, 2, 1), 24), (Ipv4Addr::new(192, 168, 5, 2), 24)]);
        assert_eq!(bridge("").members.len(), 0);
    }

    #[test]
    fn arp_entries() {
        let out = "? (10.136.188.61) at 7a:11:9b:22:0:3c on feth0 ifscope [ethernet]\n? (192.168.2.10) at 3e:21:d1:55:38:1f on bridge100 ifscope [bridge]\n? (192.168.2.11) at (incomplete) on bridge100 ifscope [bridge]\n? (192.168.2.255) at ff:ff:ff:ff:ff:ff on bridge100 ifscope [bridge]\n? (224.0.0.251) at 1:0:5e:0:0:fb on bridge100 ifscope permanent [ethernet]\n";
        let v = arp_an(out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[1], ("bridge100".into(), Ipv4Addr::new(192, 168, 2, 10), [0x3e, 0x21, 0xd1, 0x55, 0x38, 0x1f]));
    }

    #[test]
    fn service_order_and_ethernet_ports() {
        let out = "An asterisk (*) denotes that a network service is disabled.\n(1) Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)\n\n(2) V2437\n(Hardware Port: V2437, Device: en9)\n\n(3) Portncs 100Mbps\n(Hardware Port: USB 10/100 LAN, Device: en11)\n\n(4) Thunderbolt Bridge\n(Hardware Port: Thunderbolt Bridge, Device: bridge0)\n\n(5) Ethernet Adapter (en5)\n(Hardware Port: Ethernet Adapter (en5), Device: en5)\n\n(6) *TetherSource\n(Hardware Port: Loopback, Device: lo0)\n";
        let s = service_order(out);
        assert_eq!(s.len(), 6);
        assert_eq!(s[2], ("Portncs 100Mbps".into(), "USB 10/100 LAN".into(), "en11".into(), true));
        assert_eq!(s[5], ("TetherSource".into(), "Loopback".into(), "lo0".into(), false));
        let eth: Vec<&str> = s.iter().filter(|(_, h, d, _)| is_ethernet_port(h, d)).map(|(_, _, d, _)| d.as_str()).collect();
        assert_eq!(eth, vec!["en11", "en5"], "no Wi-Fi, phone tether port, bridge or loopback");
    }

    #[test]
    fn hardware_ports_with_and_without_a_service() {
        let out = "\nHardware Port: Ethernet Adapter (en3)\nDevice: en3\nEthernet Address: 02:00:00:00:00:03\n\nHardware Port: UNO Q\nDevice: en13\nEthernet Address: 02:55:4e:4f:51:02\n\nVLAN Configurations\n===================\n";
        let want = [("Ethernet Adapter (en3)", "en3"), ("UNO Q", "en13")].map(|(n, d)| (n.to_owned(), d.to_owned()));
        assert_eq!(hardware_ports(out), want);
        assert!(hardware_ports("Device: en1\nHardware Port: x\n").is_empty());
    }

    #[test]
    fn bridge_address_cache() {
        let out = "bridge100: flags=8a63<UP> mtu 1500\n\tinet 192.168.2.1 netmask 0xffffff00 broadcast 192.168.2.255\n\tConfiguration:\n\t\tid 0:0:0:0:0:0 priority 0 hellotime 0 fwddelay 0\n\t\tmaxage 0 holdcnt 0 proto stp maxaddr 256 timeout 1200\n\tmember: ap1 flags=3<LEARNING,DISCOVER>\n\t        ifmaxaddr 0 port 10 priority 0 path cost 0\n\tAddress cache:\n\t\t3e:44:fc:12:56:a3 Vlan1 ap1 806 flags=0<>\n\t\t3a:b2:7:44:c1:5e Vlan1 ap1 1167 flags=0<>\n\tnd6 options=201<PERFORMNUD,DAD>\n\tmedia: autoselect\n";
        let b = bridge(out);
        assert_eq!(b.cache_timeout, 1200);
        assert_eq!(b.cache.len(), 2);
        assert_eq!(b.cache[1], ([0x3a, 0xb2, 0x07, 0x44, 0xc1, 0x5e], "ap1".to_string(), 1167));
        assert_eq!(b.members, vec!["ap1"]);
        assert_eq!(loose_mac("1:2:3:4:5"), None);
        assert_eq!(loose_mac("1:2:3:4:5:fff"), None);
    }
}
