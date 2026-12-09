//! Parser for bootpd's `/var/db/dhcpd_leases` (Internet Sharing). Used only to map the *configured* phone Wi-Fi
//! MACs to IPs for the routing-loop guard (§5.3, revised: no default-deny, no adb lookup).

use std::net::Ipv4Addr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseEntry {
    pub name: Option<String>,
    pub ip: Ipv4Addr,
    pub mac: [u8; 6],
    /// `lease=0x…` (expiry, Unix seconds); 0 if absent. bootpd writes the newest lease *first*, and a MAC can have
    /// leases on several subnets, so pick by subnet and expiry, never by position.
    pub expiry: u64,
}

/// bootpd writes `hw_address=1,a:b:c:d:e:f` with non-zero-padded hex; normalise.
fn parse_hw(v: &str) -> Option<[u8; 6]> {
    let mac = v.split_once(',').map(|(_, m)| m).unwrap_or(v);
    let mut out = [0u8; 6];
    let mut n = 0;
    for p in mac.split(':') {
        if n == 6 || p.is_empty() || p.len() > 2 {
            return None;
        }
        out[n] = u8::from_str_radix(p, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(out)
}

pub fn parse(text: &str) -> Vec<LeaseEntry> {
    let mut out = Vec::new();
    let (mut name, mut ip, mut mac, mut expiry) = (None, None, None, 0u64);
    for line in text.lines() {
        let line = line.trim();
        match line {
            "{" => (name, ip, mac, expiry) = (None, None, None, 0),
            "}" => {
                if let (Some(ip), Some(mac)) = (ip.take(), mac.take()) {
                    out.push(LeaseEntry { name: name.take(), ip, mac, expiry });
                }
            }
            _ => {
                if let Some((k, v)) = line.split_once('=') {
                    match k {
                        "name" => name = Some(v.to_owned()),
                        "ip_address" => ip = v.parse().ok(),
                        "hw_address" => mac = parse_hw(v),
                        "lease" => expiry = u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0),
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

/// IPs currently leased to any of the configured phone MACs.
pub fn guarded_ips(entries: &[LeaseEntry], phone_macs: &[[u8; 6]]) -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = entries.iter().filter(|e| phone_macs.contains(&e.mac)).map(|e| e.ip).collect();
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "{\n\tname=V2437\n\tip_address=192.168.2.7\n\thw_address=1,a2:b:c3:4:e5:6\n\tidentifier=1,a2:b:c3:4:e5:6\n\tlease=0x6753a1b2\n}\n{\n\tname=SM-J600G\n\tip_address=192.168.2.3\n\thw_address=1,10:20:30:40:50:60\n\tlease=0x6753a1b2\n}\n";

    #[test]
    fn parses_and_matches_only_configured() {
        let e = parse(SAMPLE);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].mac, [0xa2, 0x0b, 0xc3, 0x04, 0xe5, 0x06]);
        let ips = guarded_ips(&e, &[[0xa2, 0x0b, 0xc3, 0x04, 0xe5, 0x06]]);
        assert_eq!(ips, vec![Ipv4Addr::new(192, 168, 2, 7)]);
        assert!(guarded_ips(&e, &[]).is_empty(), "nothing configured: nobody is blocked");
    }

    #[test]
    fn tolerates_garbage() {
        assert!(parse("{\nip_address=999\nhw_address=1,zz\n}\n}\n{").is_empty());
    }
}
