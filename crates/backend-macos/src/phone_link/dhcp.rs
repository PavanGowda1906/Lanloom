//! In-engine DHCP client (PLAN.md §2.5): DISCOVER/OFFER/REQUEST/ACK, INIT-REBOOT (confirm a cached address after a
//! blink), RENEW at T1 (unicast), REBIND at T2 (broadcast), expiry → Lost. Pure: time is a monotonic `Duration`
//! supplied by the caller; outputs are ready-to-send Ethernet frames.

use std::net::Ipv4Addr;
use std::time::Duration;

use super::wire::{self, BROADCAST, DhcpMsg, DhcpType, Mac};

pub const DEFAULT_LEASE: Duration = Duration::from_secs(3600);
const RETRY_CAP: Duration = Duration::from_secs(8);
const RENEW_RETRY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub dns: Vec<Ipv4Addr>,
    pub server: Ipv4Addr,
    pub server_mac: Mac,
    pub lease: Duration,
    pub t1: Duration,
    pub t2: Duration,
    pub acquired: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DhcpEvent {
    Bound(Lease),
    Lost,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Out {
    pub frames: Vec<Vec<u8>>,
    pub event: Option<DhcpEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum St {
    Idle,
    Selecting { tries: u32, next: Duration },
    Requesting { offer: Lease, tries: u32, next: Duration },
    InitReboot { requested: Ipv4Addr, tries: u32, next: Duration },
    Bound,
    Renewing { next: Duration },
    Rebinding { next: Duration },
}

#[derive(Debug, Clone)]
pub struct DhcpClient {
    mac: Mac,
    xid: u32,
    seed: u32,
    st: St,
    lease: Option<Lease>,
    /// Refusals (NAK) in a row, without an address in between.
    refused: u32,
}

fn backoff(tries: u32) -> Duration {
    Duration::from_secs(2u64.saturating_pow(tries.min(4))).min(RETRY_CAP)
}

impl DhcpClient {
    pub fn new(mac: Mac) -> Self {
        let seed = u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]) ^ 0x5bd1_e995;
        Self { mac, xid: 0, seed, st: St::Idle, lease: None, refused: 0 }
    }

    pub fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }

    pub fn is_bound(&self) -> bool {
        matches!(self.st, St::Bound | St::Renewing { .. } | St::Rebinding { .. })
    }

    fn new_xid(&mut self) -> u32 {
        self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.xid = self.seed;
        self.xid
    }

    fn bcast(&self, kind: DhcpType, ciaddr: Option<Ipv4Addr>, req: Option<Ipv4Addr>, sid: Option<Ipv4Addr>) -> Vec<u8> {
        let body = wire::build_dhcp_request(kind, self.xid, self.mac, ciaddr, req, sid, ciaddr.is_none());
        let src = ciaddr.unwrap_or(Ipv4Addr::UNSPECIFIED);
        wire::build_udp(BROADCAST, self.mac, src, Ipv4Addr::BROADCAST, wire::DHCP_CLIENT_PORT, wire::DHCP_SERVER_PORT, &body)
    }

    /// Full acquisition (first plug-in, or the cached gateway did not answer: subnet changed).
    pub fn discover(&mut self, now: Duration) -> Out {
        self.new_xid();
        self.st = St::Selecting { tries: 1, next: now + backoff(1) };
        Out { frames: vec![self.bcast(DhcpType::Discover, None, None, None)], event: None }
    }

    /// INIT-REBOOT: confirm a cached address after a USB blink (same MAC → same lease, T0.16).
    pub fn init_reboot(&mut self, requested: Ipv4Addr, now: Duration) -> Out {
        self.new_xid();
        self.st = St::InitReboot { requested, tries: 1, next: now + Duration::from_secs(1) };
        Out { frames: vec![self.bcast(DhcpType::Request, None, Some(requested), None)], event: None }
    }

    /// A DHCP message addressed to us (caller already filtered UDP 67→68).
    pub fn on_message(&mut self, m: &DhcpMsg, src_mac: Mac, src_ip: Ipv4Addr, now: Duration) -> Out {
        if m.op != 2 || m.xid != self.xid || m.chaddr != self.mac {
            return Out::default();
        }
        match (self.st.clone(), m.kind()) {
            (St::Selecting { .. }, Some(DhcpType::Offer)) => {
                let Some(offer) = lease_from(m, src_mac, src_ip, now) else { return Out::default() };
                let f = self.bcast(DhcpType::Request, None, Some(offer.addr), Some(offer.server));
                self.st = St::Requesting { offer, tries: 1, next: now + backoff(1) };
                Out { frames: vec![f], event: None }
            }
            (
                St::Requesting { .. } | St::InitReboot { .. } | St::Renewing { .. } | St::Rebinding { .. },
                Some(DhcpType::Ack),
            ) => match lease_from(m, src_mac, src_ip, now) {
                Some(l) => {
                    self.lease = Some(l.clone());
                    self.st = St::Bound;
                    self.refused = 0;
                    Out { frames: vec![], event: Some(DhcpEvent::Bound(l)) }
                }
                None => Out::default(),
            },
            (
                St::Requesting { .. } | St::InitReboot { .. } | St::Renewing { .. } | St::Rebinding { .. },
                Some(DhcpType::Nak),
            ) => {
                let had = self.lease.take().is_some();
                self.refused = self.refused.saturating_add(1);
                let mut out = if self.refused <= 2 {
                    self.discover(now)
                } else {
                    // A phone that offers addresses and refuses them again: asking at once would go round as fast as USB
                    // can carry it. Ask again after 2, 4, 8 … s.
                    self.new_xid();
                    let tries = self.refused - 2;
                    self.st = St::Selecting { tries, next: now + backoff(tries) };
                    Out::default()
                };
                out.event = had.then_some(DhcpEvent::Lost);
                out
            }
            _ => Out::default(),
        }
    }

    pub fn tick(&mut self, now: Duration) -> Out {
        match self.st.clone() {
            St::Idle | St::Bound if self.lease.is_none() => Out::default(),
            St::Selecting { tries, next } if now >= next => {
                self.st = St::Selecting { tries: tries + 1, next: now + backoff(tries + 1) };
                Out { frames: vec![self.bcast(DhcpType::Discover, None, None, None)], event: None }
            }
            St::Requesting { offer, tries, next } if now >= next => {
                if tries >= 3 {
                    return self.discover(now);
                }
                let f = self.bcast(DhcpType::Request, None, Some(offer.addr), Some(offer.server));
                self.st = St::Requesting { offer, tries: tries + 1, next: now + backoff(tries + 1) };
                Out { frames: vec![f], event: None }
            }
            St::InitReboot { requested, tries, next } if now >= next => {
                if tries >= 2 {
                    return self.discover(now);
                }
                self.st = St::InitReboot { requested, tries: tries + 1, next: now + Duration::from_secs(1) };
                Out { frames: vec![self.bcast(DhcpType::Request, None, Some(requested), None)], event: None }
            }
            St::Bound | St::Renewing { .. } | St::Rebinding { .. } => self.maintain(now),
            _ => Out::default(),
        }
    }

    /// T1 → RENEW (unicast to the server), T2 → REBIND (broadcast), expiry → Lost + rediscover.
    fn maintain(&mut self, now: Duration) -> Out {
        let Some(l) = self.lease.clone() else { return Out::default() };
        if now >= l.acquired + l.lease {
            self.lease = None;
            let mut out = self.discover(now);
            out.event = Some(DhcpEvent::Lost);
            return out;
        }
        let due = |next: Duration| now >= next;
        match self.st {
            St::Bound if now >= l.acquired + l.t1 => {
                self.new_xid();
                self.st = St::Renewing { next: now + RENEW_RETRY };
                Out { frames: vec![self.renew_frame(&l)], event: None }
            }
            St::Renewing { .. } if now >= l.acquired + l.t2 => {
                self.new_xid();
                self.st = St::Rebinding { next: now + RENEW_RETRY };
                Out { frames: vec![self.bcast(DhcpType::Request, Some(l.addr), None, None)], event: None }
            }
            St::Renewing { next } if due(next) => {
                self.st = St::Renewing { next: now + RENEW_RETRY };
                Out { frames: vec![self.renew_frame(&l)], event: None }
            }
            St::Rebinding { next } if due(next) => {
                self.st = St::Rebinding { next: now + RENEW_RETRY };
                Out { frames: vec![self.bcast(DhcpType::Request, Some(l.addr), None, None)], event: None }
            }
            _ => Out::default(),
        }
    }

    fn renew_frame(&self, l: &Lease) -> Vec<u8> {
        let body = wire::build_dhcp_request(DhcpType::Request, self.xid, self.mac, Some(l.addr), None, None, false);
        wire::build_udp(l.server_mac, self.mac, l.addr, l.server, wire::DHCP_CLIENT_PORT, wire::DHCP_SERVER_PORT, &body)
    }
}

/// Shortest lease honoured: a phone sending 0 or a few seconds would make the link renew (and root re-add the
/// address and route) many times a second.
const MIN_LEASE: Duration = Duration::from_secs(60);

fn lease_from(m: &DhcpMsg, src_mac: Mac, src_ip: Ipv4Addr, now: Duration) -> Option<Lease> {
    let addr = m.yiaddr?;
    let server = m.server_id.unwrap_or(src_ip);
    let lease = m.lease_secs.map(|s| Duration::from_secs(u64::from(s))).unwrap_or(DEFAULT_LEASE).max(MIN_LEASE);
    let t1 = m.t1_secs.map(|s| Duration::from_secs(u64::from(s))).unwrap_or(lease / 2).clamp(MIN_LEASE / 2, lease);
    let t2 = m.t2_secs.map(|s| Duration::from_secs(u64::from(s))).unwrap_or(lease * 7 / 8).clamp(t1, lease);
    let prefix = m.subnet_mask.map(wire::mask_to_prefix).unwrap_or(24);
    let gateway = m.routers.first().copied().unwrap_or(server);
    let dns = match platform::check_phone_lease(addr, prefix, gateway, &m.dns) {
        Ok(d) => d,
        Err(why) => {
            tracing::warn!("phone DHCP: refusing the offered network ({why})");
            return None;
        }
    };
    Some(Lease {
        addr,
        prefix,
        gateway,
        dns,
        server,
        server_mac: src_mac,
        lease,
        t1,
        t2,
        acquired: now,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const ME: Mac = [0x02, 0x4f, 0x52, 0x24, 0x37, 0x01];
    pub const GW_MAC: Mac = [0x1a, 0xbe, 0x83, 0x24, 0xe8, 0x60];
    const GW: Ipv4Addr = Ipv4Addr::new(10, 136, 188, 61);

    /// Server reply as the phone would send it.
    pub fn reply(kind: DhcpType, xid: u32, yiaddr: Ipv4Addr, lease_secs: u32) -> DhcpMsg {
        DhcpMsg {
            op: 2,
            xid,
            yiaddr: Some(yiaddr),
            chaddr: ME,
            msg_type: Some(kind as u8),
            server_id: Some(GW),
            subnet_mask: Some(Ipv4Addr::new(255, 255, 255, 0)),
            routers: vec![GW],
            dns: vec![GW],
            lease_secs: Some(lease_secs),
            ..Default::default()
        }
    }

    fn sent(out: &Out) -> DhcpMsg {
        let u = wire::parse_udp(&out.frames[0]).unwrap();
        wire::parse_dhcp(u.body).unwrap()
    }

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn bind(c: &mut DhcpClient, at: Duration) -> Lease {
        let d = c.discover(at);
        let xid = sent(&d).xid;
        let r = c.on_message(&reply(DhcpType::Offer, xid, Ipv4Addr::new(10, 136, 188, 1), 3600), GW_MAC, GW, at);
        let req = sent(&r);
        assert_eq!(req.kind(), Some(DhcpType::Request));
        assert_eq!(req.server_id, Some(GW));
        let a = c.on_message(&reply(DhcpType::Ack, req.xid, Ipv4Addr::new(10, 136, 188, 1), 3600), GW_MAC, GW, at);
        match a.event {
            Some(DhcpEvent::Bound(l)) => l,
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn full_acquisition() {
        let mut c = DhcpClient::new(ME);
        let l = bind(&mut c, s(0));
        assert_eq!((l.addr, l.prefix, l.gateway), (Ipv4Addr::new(10, 136, 188, 1), 24, GW));
        assert_eq!((l.t1, l.t2), (s(1800), s(3150)));
        assert_eq!(l.server_mac, GW_MAC);
        assert!(c.is_bound());
    }

    #[test]
    fn ignores_foreign_xid_and_mac() {
        let mut c = DhcpClient::new(ME);
        let d = c.discover(s(0));
        let xid = sent(&d).xid;
        assert_eq!(c.on_message(&reply(DhcpType::Offer, xid ^ 1, Ipv4Addr::new(1, 1, 1, 1), 60), GW_MAC, GW, s(0)), Out::default());
        let mut m = reply(DhcpType::Offer, xid, Ipv4Addr::new(1, 1, 1, 1), 60);
        m.chaddr = [9; 6];
        assert_eq!(c.on_message(&m, GW_MAC, GW, s(0)), Out::default());
    }

    #[test]
    fn discover_retransmits_with_backoff() {
        let mut c = DhcpClient::new(ME);
        c.discover(s(0));
        assert!(c.tick(s(1)).frames.is_empty());
        assert_eq!(c.tick(s(2)).frames.len(), 1);
        assert!(c.tick(s(5)).frames.is_empty());
        assert_eq!(c.tick(s(6)).frames.len(), 1);
    }

    #[test]
    fn renew_at_t1_rebind_at_t2_lost_at_expiry() {
        let mut c = DhcpClient::new(ME);
        bind(&mut c, s(0));
        assert!(c.tick(s(1799)).frames.is_empty());
        let r = c.tick(s(1800));
        let u = wire::parse_udp(&r.frames[0]).unwrap();
        assert_eq!((u.src, u.dst), (Ipv4Addr::new(10, 136, 188, 1), GW), "RENEW is unicast to the server");
        assert_eq!(&r.frames[0][0..6], &GW_MAC);
        assert_eq!(c.tick(s(1805)).frames.len(), 0);
        assert_eq!(c.tick(s(1810)).frames.len(), 1, "renew retry");
        let rb = c.tick(s(3150));
        let u = wire::parse_udp(&rb.frames[0]).unwrap();
        assert_eq!(u.dst, Ipv4Addr::BROADCAST, "REBIND is broadcast");
        assert_eq!(wire::parse_dhcp(u.body).unwrap().ciaddr, Some(Ipv4Addr::new(10, 136, 188, 1)));
        let lost = c.tick(s(3600));
        assert_eq!(lost.event, Some(DhcpEvent::Lost));
        assert_eq!(sent(&lost).kind(), Some(DhcpType::Discover));
        assert!(c.lease().is_none());
    }

    #[test]
    fn renew_ack_extends_lease() {
        let mut c = DhcpClient::new(ME);
        bind(&mut c, s(0));
        let r = c.tick(s(1800));
        let xid = sent(&r).xid;
        let a = c.on_message(&reply(DhcpType::Ack, xid, Ipv4Addr::new(10, 136, 188, 1), 3600), GW_MAC, GW, s(1801));
        assert!(matches!(a.event, Some(DhcpEvent::Bound(ref l)) if l.acquired == s(1801)));
        assert!(c.tick(s(3600)).event.is_none(), "not expired: re-acquired at 1801");
    }

    #[test]
    fn init_reboot_ack_and_nak() {
        let mut c = DhcpClient::new(ME);
        let o = c.init_reboot(Ipv4Addr::new(10, 136, 188, 1), s(0));
        let m = sent(&o);
        assert_eq!((m.kind(), m.requested_ip, m.server_id), (Some(DhcpType::Request), Some(Ipv4Addr::new(10, 136, 188, 1)), None));
        let a = c.on_message(&reply(DhcpType::Ack, m.xid, Ipv4Addr::new(10, 136, 188, 1), 3600), GW_MAC, GW, s(0));
        assert!(matches!(a.event, Some(DhcpEvent::Bound(_))));

        let mut c = DhcpClient::new(ME);
        let o = c.init_reboot(Ipv4Addr::new(10, 136, 188, 1), s(0));
        let n = c.on_message(&reply(DhcpType::Nak, sent(&o).xid, Ipv4Addr::new(0, 0, 0, 0), 0), GW_MAC, GW, s(0));
        assert_eq!(sent(&n).kind(), Some(DhcpType::Discover), "NAK → rediscover");
    }

    #[test]
    fn init_reboot_unanswered_falls_back_to_discover() {
        let mut c = DhcpClient::new(ME);
        c.init_reboot(Ipv4Addr::new(10, 136, 188, 1), s(0));
        assert_eq!(sent(&c.tick(s(1))).kind(), Some(DhcpType::Request));
        assert_eq!(sent(&c.tick(s(2))).kind(), Some(DhcpType::Discover));
    }
}
