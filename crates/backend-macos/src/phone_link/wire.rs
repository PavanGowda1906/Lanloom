//! Minimal, bounds-checked Ethernet / ARP / IPv4 / UDP / DHCP build + parse for the engine's own traffic
//! (DHCP client and gateway ARP verify, PLAN.md §2.5). Parsing never panics on hostile input.

use std::net::Ipv4Addr;

pub type Mac = [u8; 6];
pub const BROADCAST: Mac = [0xff; 6];
pub const ETH_ARP: u16 = 0x0806;
pub const ETH_IPV4: u16 = 0x0800;
const ETH_HDR: usize = 14;

pub fn eth_header(dst: Mac, src: Mac, ethertype: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(64);
    v.extend_from_slice(&dst);
    v.extend_from_slice(&src);
    v.extend_from_slice(&ethertype.to_be_bytes());
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthView<'a> {
    pub dst: Mac,
    pub src: Mac,
    pub ethertype: u16,
    pub payload: &'a [u8],
}

pub fn parse_eth(f: &[u8]) -> Option<EthView<'_>> {
    if f.len() < ETH_HDR {
        return None;
    }
    let mut dst = [0u8; 6];
    let mut src = [0u8; 6];
    dst.copy_from_slice(&f[0..6]);
    src.copy_from_slice(&f[6..12]);
    Some(EthView { dst, src, ethertype: u16::from_be_bytes([f[12], f[13]]), payload: &f[ETH_HDR..] })
}

// ---------------------------------------------------------------- ARP

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arp {
    pub op: u16, // 1 request, 2 reply
    pub sender_mac: Mac,
    pub sender_ip: Ipv4Addr,
    pub target_mac: Mac,
    pub target_ip: Ipv4Addr,
}

pub fn build_arp(dst: Mac, a: &Arp) -> Vec<u8> {
    let mut v = eth_header(dst, a.sender_mac, ETH_ARP);
    v.extend_from_slice(&[0, 1, 8, 0, 6, 4]);
    v.extend_from_slice(&a.op.to_be_bytes());
    v.extend_from_slice(&a.sender_mac);
    v.extend_from_slice(&a.sender_ip.octets());
    v.extend_from_slice(&a.target_mac);
    v.extend_from_slice(&a.target_ip.octets());
    v.resize(60, 0); // pad to the Ethernet minimum
    v
}

pub fn parse_arp(f: &[u8]) -> Option<Arp> {
    let e = parse_eth(f)?;
    if e.ethertype != ETH_ARP {
        return None;
    }
    let p = e.payload.get(..28)?;
    if p[0..6] != [0, 1, 8, 0, 6, 4] {
        return None;
    }
    let mac = |o: usize| -> Mac {
        let mut m = [0u8; 6];
        m.copy_from_slice(&p[o..o + 6]);
        m
    };
    let ip = |o: usize| Ipv4Addr::new(p[o], p[o + 1], p[o + 2], p[o + 3]);
    Some(Arp {
        op: u16::from_be_bytes([p[6], p[7]]),
        sender_mac: mac(8),
        sender_ip: ip(14),
        target_mac: mac(18),
        target_ip: ip(24),
    })
}

/// Gratuitous ARP announcing `ip` is at `mac` (so a freshly reset phone learns us at once).
pub fn gratuitous_arp(mac: Mac, ip: Ipv4Addr) -> Vec<u8> {
    build_arp(BROADCAST, &Arp { op: 1, sender_mac: mac, sender_ip: ip, target_mac: [0; 6], target_ip: ip })
}

/// `who-has target tell ip`.
pub fn arp_request(mac: Mac, ip: Ipv4Addr, target: Ipv4Addr) -> Vec<u8> {
    build_arp(BROADCAST, &Arp { op: 1, sender_mac: mac, sender_ip: ip, target_mac: [0; 6], target_ip: target })
}

// ---------------------------------------------------------------- IPv4 / UDP

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for c in data.chunks(2) {
        let w = if c.len() == 2 { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], 0]) };
        sum = sum.wrapping_add(u32::from(w));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Ethernet + IPv4 + UDP (UDP checksum 0 = none, allowed for IPv4).
pub fn build_udp(dst_mac: Mac, src_mac: Mac, src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16, body: &[u8]) -> Vec<u8> {
    let mut v = eth_header(dst_mac, src_mac, ETH_IPV4);
    let total = 20 + 8 + body.len();
    let mut ip = [0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    ip[8] = 64; // TTL
    ip[9] = 17; // UDP
    ip[12..16].copy_from_slice(&src.octets());
    ip[16..20].copy_from_slice(&dst.octets());
    let c = checksum(&ip);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
    v.extend_from_slice(&ip);
    v.extend_from_slice(&sport.to_be_bytes());
    v.extend_from_slice(&dport.to_be_bytes());
    v.extend_from_slice(&((8 + body.len()) as u16).to_be_bytes());
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(body);
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpView<'a> {
    pub src_mac: Mac,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub sport: u16,
    pub dport: u16,
    pub body: &'a [u8],
}

pub fn parse_udp(f: &[u8]) -> Option<UdpView<'_>> {
    let e = parse_eth(f)?;
    if e.ethertype != ETH_IPV4 {
        return None;
    }
    let p = e.payload;
    let ihl = usize::from(*p.first()? & 0x0f) * 4;
    if *p.first()? >> 4 != 4 || ihl < 20 || p.get(9)? != &17 {
        return None;
    }
    let total = usize::from(u16::from_be_bytes([*p.get(2)?, *p.get(3)?]));
    let p = p.get(..total.min(p.len()))?;
    let u = p.get(ihl..)?;
    let ulen = usize::from(u16::from_be_bytes([*u.get(4)?, *u.get(5)?]));
    if ulen < 8 {
        return None;
    }
    Some(UdpView {
        src_mac: e.src,
        src: Ipv4Addr::new(p[12], p[13], p[14], p[15]),
        dst: Ipv4Addr::new(p[16], p[17], p[18], p[19]),
        sport: u16::from_be_bytes([u[0], u[1]]),
        dport: u16::from_be_bytes([u[2], u[3]]),
        body: u.get(8..ulen.min(u.len()))?,
    })
}

// ---------------------------------------------------------------- DHCP (RFC 2131 subset)

pub const DHCP_SERVER_PORT: u16 = 67;
pub const DHCP_CLIENT_PORT: u16 = 68;
const MAGIC: [u8; 4] = [99, 130, 83, 99];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DhcpType {
    Discover = 1,
    Offer = 2,
    Request = 3,
    Decline = 4,
    Ack = 5,
    Nak = 6,
    Release = 7,
}

impl DhcpType {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Discover,
            2 => Self::Offer,
            3 => Self::Request,
            4 => Self::Decline,
            5 => Self::Ack,
            6 => Self::Nak,
            7 => Self::Release,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DhcpMsg {
    pub op: u8,
    pub xid: u32,
    pub ciaddr: Option<Ipv4Addr>,
    pub yiaddr: Option<Ipv4Addr>,
    pub chaddr: Mac,
    pub msg_type: Option<u8>,
    pub server_id: Option<Ipv4Addr>,
    pub requested_ip: Option<Ipv4Addr>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub routers: Vec<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    pub lease_secs: Option<u32>,
    pub t1_secs: Option<u32>,
    pub t2_secs: Option<u32>,
}

impl DhcpMsg {
    pub fn kind(&self) -> Option<DhcpType> {
        self.msg_type.and_then(DhcpType::from_u8)
    }
}

fn ip_or_none(b: &[u8]) -> Option<Ipv4Addr> {
    let a = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
    (!a.is_unspecified()).then_some(a)
}

pub fn parse_dhcp(body: &[u8]) -> Option<DhcpMsg> {
    let b = body.get(..240)?;
    if b[236..240] != MAGIC {
        return None;
    }
    let mut m = DhcpMsg {
        op: b[0],
        xid: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        ciaddr: ip_or_none(&b[12..16]),
        yiaddr: ip_or_none(&b[16..20]),
        ..Default::default()
    };
    m.chaddr.copy_from_slice(&b[28..34]);
    let mut i = 240;
    while let Some(&code) = body.get(i) {
        match code {
            0 => {
                i += 1;
                continue;
            }
            255 => break,
            _ => {}
        }
        let len = usize::from(*body.get(i + 1)?);
        let v = body.get(i + 2..i + 2 + len)?;
        let ip4 = |v: &[u8]| (v.len() >= 4).then(|| Ipv4Addr::new(v[0], v[1], v[2], v[3]));
        let u32v = |v: &[u8]| (v.len() >= 4).then(|| u32::from_be_bytes([v[0], v[1], v[2], v[3]]));
        let ips = |v: &[u8]| v.as_chunks::<4>().0.iter().map(|c| Ipv4Addr::from(*c)).collect::<Vec<_>>();
        match code {
            53 => m.msg_type = v.first().copied(),
            54 => m.server_id = ip4(v),
            50 => m.requested_ip = ip4(v),
            1 => m.subnet_mask = ip4(v),
            3 => m.routers = ips(v),
            6 => m.dns = ips(v),
            51 => m.lease_secs = u32v(v),
            58 => m.t1_secs = u32v(v),
            59 => m.t2_secs = u32v(v),
            _ => {}
        }
        i += 2 + len;
    }
    Some(m)
}

/// Client → server message body (BOOTREQUEST). `broadcast` sets the BOOTP broadcast flag.
pub fn build_dhcp_request(
    kind: DhcpType,
    xid: u32,
    mac: Mac,
    ciaddr: Option<Ipv4Addr>,
    requested_ip: Option<Ipv4Addr>,
    server_id: Option<Ipv4Addr>,
    broadcast: bool,
) -> Vec<u8> {
    let mut b = vec![0u8; 240];
    b[0] = 1; // BOOTREQUEST
    b[1] = 1; // Ethernet
    b[2] = 6;
    b[4..8].copy_from_slice(&xid.to_be_bytes());
    if broadcast {
        b[10] = 0x80;
    }
    if let Some(c) = ciaddr {
        b[12..16].copy_from_slice(&c.octets());
    }
    b[28..34].copy_from_slice(&mac);
    b[236..240].copy_from_slice(&MAGIC);
    b.extend_from_slice(&[53, 1, kind as u8]);
    // client identifier = type 1 + MAC (stable identity across resets → same lease)
    b.extend_from_slice(&[61, 7, 1]);
    b.extend_from_slice(&mac);
    if let Some(r) = requested_ip {
        b.extend_from_slice(&[50, 4]);
        b.extend_from_slice(&r.octets());
    }
    if let Some(s) = server_id {
        b.extend_from_slice(&[54, 4]);
        b.extend_from_slice(&s.octets());
    }
    b.extend_from_slice(&[55, 5, 1, 3, 6, 51, 58]); // parameter request list
    b.push(255);
    b
}

pub fn mask_to_prefix(m: Ipv4Addr) -> u8 {
    u32::from(m).leading_ones() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Mac = [0x02, 0x4f, 0x52, 0x24, 0x37, 0x01];

    #[test]
    fn arp_roundtrip_and_padding() {
        let f = arp_request(ME, Ipv4Addr::new(10, 136, 188, 1), Ipv4Addr::new(10, 136, 188, 61));
        assert_eq!(f.len(), 60);
        let a = parse_arp(&f).unwrap();
        assert_eq!(a.op, 1);
        assert_eq!(a.target_ip, Ipv4Addr::new(10, 136, 188, 61));
        assert_eq!(a.sender_mac, ME);
    }

    #[test]
    fn udp_dhcp_roundtrip() {
        let body = build_dhcp_request(
            DhcpType::Request,
            0xdead_beef,
            ME,
            None,
            Some(Ipv4Addr::new(10, 136, 188, 1)),
            Some(Ipv4Addr::new(10, 136, 188, 61)),
            true,
        );
        let f = build_udp(BROADCAST, ME, Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, 68, 67, &body);
        // IPv4 header checksum must verify to 0
        assert_eq!(checksum(&f[14..34]), 0);
        let u = parse_udp(&f).unwrap();
        assert_eq!((u.sport, u.dport), (68, 67));
        let m = parse_dhcp(u.body).unwrap();
        assert_eq!(m.kind(), Some(DhcpType::Request));
        assert_eq!(m.xid, 0xdead_beef);
        assert_eq!(m.requested_ip, Some(Ipv4Addr::new(10, 136, 188, 1)));
        assert_eq!(m.server_id, Some(Ipv4Addr::new(10, 136, 188, 61)));
        assert_eq!(m.chaddr, ME);
    }

    #[test]
    fn hostile_inputs_never_panic() {
        let mut x: u32 = 0x9e37_79b9;
        for len in 0..400 {
            let mut buf: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let _ = parse_arp(&buf);
            let _ = parse_udp(&buf);
            let _ = parse_dhcp(&buf);
            if buf.len() > 14 {
                buf[12] = 0x08;
                buf[13] = 0x00;
                let _ = parse_udp(&buf);
            }
            if buf.len() > 240 {
                buf[236..240].copy_from_slice(&MAGIC);
                let _ = parse_dhcp(&buf);
            }
        }
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 255, 0)), 24);
    }
}
