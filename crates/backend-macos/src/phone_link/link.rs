//! Phone-link supervisor (PLAN.md §2.5 "Blink recovery"). Pure state machine:
//!
//! - first attach → DHCP DISCOVER;
//! - USB gone → `Holding` (interface + address kept) for `hold_grace`;
//! - same phone back → gratuitous ARP + `who-has <cached gw>` **on the wire**; a reply within
//!   `verify_timeout` → `Up` (+ `GatewayMac` so the broker refreshes the Mac's ARP entry via AF_ROUTE) and a
//!   background INIT-REBOOT confirm; no reply → full DHCP (new subnet after a phone reboot) → `Up{readdressed}`;
//! - grace expires → `Down`.
//!
//! Time is a monotonic `Duration` from the caller.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::dhcp::{DhcpClient, DhcpEvent, Lease};
use super::wire::{self, Mac};

/// Engine → broker reports (serialised over the control socket when the engine runs in the data plane).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkReport {
    Up { addr: Ipv4Addr, prefix: u8, gateway: Ipv4Addr, dns: Vec<Ipv4Addr>, readdressed: bool },
    /// The gateway answered from this MAC (changes every USB session): refresh the Mac's ARP entry.
    GatewayMac { gateway: Ipv4Addr, mac: Mac },
    Holding,
    /// Grace expired or the lease was lost: remove the address.
    Down,
    /// The pinned phone is attached without a tethering interface.
    TetheringOff,
    /// No device with the pinned serial.
    Absent,
    /// The phone is tethering but another program holds its tethering interface (we cannot claim it).
    InUse { by: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOut {
    ToPhone(Vec<u8>),
    Report(LinkReport),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkConfig {
    pub host_mac: Mac,
    pub hold_grace: Duration,
    pub verify_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    NoDevice,
    Acquiring,
    Verifying { deadline: Duration },
    Up,
    Holding { since: Duration },
}

pub struct Link {
    cfg: LinkConfig,
    dhcp: DhcpClient,
    /// The address the Mac currently has (kept through blinks; compared on re-address).
    current: Option<Lease>,
    phase: Phase,
    gw_mac: Option<Mac>,
}

impl Link {
    pub fn new(cfg: LinkConfig) -> Self {
        Self { cfg, dhcp: DhcpClient::new(cfg.host_mac), current: None, phase: Phase::NoDevice, gw_mac: None }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn current(&self) -> Option<&Lease> {
        self.current.as_ref()
    }

    fn frames(v: Vec<Vec<u8>>) -> Vec<LinkOut> {
        v.into_iter().map(LinkOut::ToPhone).collect()
    }

    /// RNDIS initialised on a (re)attached phone.
    pub fn usb_up(&mut self, now: Duration) -> Vec<LinkOut> {
        self.gw_mac = None;
        match &self.current {
            Some(l) if matches!(self.phase, Phase::Holding { .. } | Phase::NoDevice) => {
                let (ip, gw) = (l.addr, l.gateway);
                self.phase = Phase::Verifying { deadline: now + self.cfg.verify_timeout };
                vec![
                    LinkOut::ToPhone(wire::gratuitous_arp(self.cfg.host_mac, ip)),
                    LinkOut::ToPhone(wire::arp_request(self.cfg.host_mac, ip, gw)),
                ]
            }
            _ => {
                self.phase = Phase::Acquiring;
                Self::frames(self.dhcp.discover(now).frames)
            }
        }
    }

    /// USB transport gone (adbd restart, tethering toggle, cable, sleep).
    pub fn usb_down(&mut self, now: Duration) -> Vec<LinkOut> {
        if self.current.is_some() {
            if !matches!(self.phase, Phase::Holding { .. }) {
                self.phase = Phase::Holding { since: now };
                return vec![LinkOut::Report(LinkReport::Holding)];
            }
            vec![]
        } else {
            self.phase = Phase::NoDevice;
            vec![]
        }
    }

    /// Every phone→Mac frame passes through here (it is still forwarded to the host by the engine).
    pub fn on_frame(&mut self, frame: &[u8], now: Duration) -> Vec<LinkOut> {
        let mut out = Vec::new();
        if let Some(a) = wire::parse_arp(frame) {
            if a.op == 2
                && let Some(l) = &self.current
                && a.sender_ip == l.gateway
            {
                let first = self.gw_mac != Some(a.sender_mac);
                self.gw_mac = Some(a.sender_mac);
                if first {
                    out.push(LinkOut::Report(LinkReport::GatewayMac { gateway: l.gateway, mac: a.sender_mac }));
                }
                if matches!(self.phase, Phase::Verifying { .. }) {
                    let l = l.clone();
                    self.phase = Phase::Up;
                    out.push(LinkOut::Report(up_report(&l, false)));
                    // Confirm the lease in the background (the phone's DHCP server restarted with tethering).
                    out.extend(Self::frames(self.dhcp.init_reboot(l.addr, now).frames));
                }
            }
            return out;
        }
        if let Some(u) = wire::parse_udp(frame)
            && u.sport == wire::DHCP_SERVER_PORT
            && u.dport == wire::DHCP_CLIENT_PORT
            && let Some(m) = wire::parse_dhcp(u.body)
        {
            let r = self.dhcp.on_message(&m, u.src_mac, u.src, now);
            out.extend(Self::frames(r.frames));
            if let Some(ev) = r.event {
                out.extend(self.on_dhcp_event(ev));
            }
        }
        out
    }

    fn on_dhcp_event(&mut self, ev: DhcpEvent) -> Vec<LinkOut> {
        match ev {
            DhcpEvent::Bound(l) => {
                let readdressed = self
                    .current
                    .as_ref()
                    .is_some_and(|c| c.addr != l.addr || c.gateway != l.gateway || c.prefix != l.prefix);
                let changed = self.current.as_ref().is_none_or(|c| {
                    c.addr != l.addr || c.gateway != l.gateway || c.prefix != l.prefix || c.dns != l.dns
                });
                let was_up = self.phase == Phase::Up;
                self.current = Some(l.clone());
                self.phase = Phase::Up;
                if changed || !was_up {
                    vec![LinkOut::Report(up_report(&l, readdressed))]
                } else {
                    vec![] // renewal / confirm of the same lease: nothing to tell the broker
                }
            }
            DhcpEvent::Lost => {
                // Address no longer valid; the DHCP client is already rediscovering.
                self.current = None;
                self.phase = Phase::Acquiring;
                vec![LinkOut::Report(LinkReport::Down)]
            }
        }
    }

    pub fn tick(&mut self, now: Duration) -> Vec<LinkOut> {
        let mut out = Vec::new();
        match self.phase {
            Phase::Holding { since } if now >= since + self.cfg.hold_grace => {
                self.current = None;
                self.phase = Phase::NoDevice;
                self.dhcp = DhcpClient::new(self.cfg.host_mac);
                return vec![LinkOut::Report(LinkReport::Down)];
            }
            Phase::Holding { .. } | Phase::NoDevice => return out, // no USB: nothing can be sent
            Phase::Verifying { deadline } if now >= deadline => {
                // Cached gateway silent: phone rebooted / new subnet → full DHCP, keep `current` for re-address.
                self.phase = Phase::Acquiring;
                out.extend(Self::frames(self.dhcp.discover(now).frames));
                return out;
            }
            _ => {}
        }
        let r = self.dhcp.tick(now);
        out.extend(Self::frames(r.frames));
        if let Some(ev) = r.event {
            out.extend(self.on_dhcp_event(ev));
        }
        out
    }
}

fn up_report(l: &Lease, readdressed: bool) -> LinkReport {
    LinkReport::Up { addr: l.addr, prefix: l.prefix, gateway: l.gateway, dns: l.dns.clone(), readdressed }
}

#[cfg(test)]
mod tests {
    use super::super::dhcp::tests::{GW_MAC, ME, reply};
    use super::super::wire::{Arp, DhcpType};
    use super::*;

    const GW: Ipv4Addr = Ipv4Addr::new(10, 136, 188, 61);
    const IP: Ipv4Addr = Ipv4Addr::new(10, 136, 188, 1);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn cfg() -> LinkConfig {
        LinkConfig { host_mac: ME, hold_grace: Duration::from_secs(30), verify_timeout: ms(500) }
    }

    fn phone_frames(out: &[LinkOut]) -> Vec<Vec<u8>> {
        out.iter().filter_map(|o| if let LinkOut::ToPhone(f) = o { Some(f.clone()) } else { None }).collect()
    }
    fn reports(out: &[LinkOut]) -> Vec<LinkReport> {
        out.iter().filter_map(|o| if let LinkOut::Report(r) = o { Some(r.clone()) } else { None }).collect()
    }
    fn dhcp_of(f: &[u8]) -> wire::DhcpMsg {
        wire::parse_dhcp(wire::parse_udp(f).unwrap().body).unwrap()
    }
    /// Phone → Mac DHCP reply frame.
    fn server_frame(kind: DhcpType, xid: u32, yiaddr: Ipv4Addr, gw: Ipv4Addr, gw_mac: Mac) -> Vec<u8> {
        let mut m = reply(kind, xid, yiaddr, 3600);
        m.server_id = Some(gw);
        m.routers = vec![gw];
        let mut body = vec![0u8; 240];
        body[0] = 2;
        body[4..8].copy_from_slice(&m.xid.to_be_bytes());
        body[16..20].copy_from_slice(&yiaddr.octets());
        body[28..34].copy_from_slice(&ME);
        body[236..240].copy_from_slice(&[99, 130, 83, 99]);
        body.extend_from_slice(&[53, 1, kind as u8, 54, 4]);
        body.extend_from_slice(&gw.octets());
        body.extend_from_slice(&[1, 4, 255, 255, 255, 0, 3, 4]);
        body.extend_from_slice(&gw.octets());
        body.extend_from_slice(&[6, 4]);
        body.extend_from_slice(&gw.octets());
        body.extend_from_slice(&[51, 4, 0, 0, 0x0e, 0x10, 255]);
        wire::build_udp(ME, gw_mac, gw, yiaddr, 67, 68, &body)
    }
    fn arp_reply(from_ip: Ipv4Addr, from_mac: Mac) -> Vec<u8> {
        wire::build_arp(
            ME,
            &Arp { op: 2, sender_mac: from_mac, sender_ip: from_ip, target_mac: ME, target_ip: IP },
        )
    }

    /// Bring the link up through a full DHCP exchange.
    fn bring_up(l: &mut Link, gw: Ipv4Addr, ip: Ipv4Addr, gw_mac: Mac, t: Duration) -> Vec<LinkOut> {
        let d = phone_frames(&l.usb_up(t));
        let xid = dhcp_of(&d[0]).xid;
        let req = phone_frames(&l.on_frame(&server_frame(DhcpType::Offer, xid, ip, gw, gw_mac), t));
        let xid = dhcp_of(&req[0]).xid;
        l.on_frame(&server_frame(DhcpType::Ack, xid, ip, gw, gw_mac), t)
    }

    #[test]
    fn first_attach_discovers_and_reports_up() {
        let mut l = Link::new(cfg());
        let out = bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        assert_eq!(
            reports(&out),
            vec![LinkReport::Up { addr: IP, prefix: 24, gateway: GW, dns: vec![GW], readdressed: false }]
        );
        assert_eq!(l.phase(), &Phase::Up);
    }

    #[test]
    fn blink_with_new_gateway_mac_verifies_by_arp_without_dhcp() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        assert_eq!(reports(&l.usb_down(ms(1000))), vec![LinkReport::Holding]);
        assert!(l.tick(ms(5000)).is_empty(), "holding: nothing sent, nothing torn down");
        let out = l.usb_up(ms(6000));
        let f = phone_frames(&out);
        assert_eq!(f.len(), 2);
        let garp = wire::parse_arp(&f[0]).unwrap();
        assert_eq!((garp.sender_ip, garp.target_ip), (IP, IP), "gratuitous ARP first");
        let who = wire::parse_arp(&f[1]).unwrap();
        assert_eq!(who.target_ip, GW);
        // the phone's rndis0 MAC changed (T0.16)
        let new_mac = [0x92, 0xdd, 0xf8, 0x87, 0x34, 0xd8];
        let out = l.on_frame(&arp_reply(GW, new_mac), ms(6040));
        let r = reports(&out);
        assert_eq!(r[0], LinkReport::GatewayMac { gateway: GW, mac: new_mac });
        assert_eq!(r[1], LinkReport::Up { addr: IP, prefix: 24, gateway: GW, dns: vec![GW], readdressed: false });
        let confirm = phone_frames(&out);
        assert_eq!(dhcp_of(&confirm[0]).requested_ip, Some(IP), "background INIT-REBOOT confirm");
        assert!(!phone_frames(&out).iter().any(|f| dhcp_of(f).kind() == Some(DhcpType::Discover)));
    }

    #[test]
    fn subnet_change_after_phone_reboot_falls_back_to_dhcp_in_500ms() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        l.usb_down(ms(1000));
        l.usb_up(ms(20_000));
        assert!(phone_frames(&l.tick(ms(20_400))).is_empty(), "still inside the verify window");
        let out = l.tick(ms(20_500));
        let d = phone_frames(&out);
        assert_eq!(dhcp_of(&d[0]).kind(), Some(DhcpType::Discover));
        // new prefix after reboot
        let gw2 = Ipv4Addr::new(10, 47, 3, 1);
        let ip2 = Ipv4Addr::new(10, 47, 3, 9);
        let req = phone_frames(&l.on_frame(&server_frame(DhcpType::Offer, dhcp_of(&d[0]).xid, ip2, gw2, GW_MAC), ms(20_510)));
        let out = l.on_frame(&server_frame(DhcpType::Ack, dhcp_of(&req[0]).xid, ip2, gw2, GW_MAC), ms(20_520));
        assert_eq!(
            reports(&out),
            vec![LinkReport::Up { addr: ip2, prefix: 24, gateway: gw2, dns: vec![gw2], readdressed: true }]
        );
    }

    #[test]
    fn grace_expiry_tears_down() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        l.usb_down(ms(1000));
        assert!(l.tick(ms(30_999)).is_empty());
        assert_eq!(reports(&l.tick(ms(31_000))), vec![LinkReport::Down]);
        assert_eq!(l.phase(), &Phase::NoDevice);
        assert!(l.current().is_none());
        // next attach is a fresh DISCOVER, not a verify
        let f = phone_frames(&l.usb_up(ms(40_000)));
        assert_eq!(dhcp_of(&f[0]).kind(), Some(DhcpType::Discover));
    }

    #[test]
    fn renewal_of_same_lease_is_silent_and_foreign_arp_ignored() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        let renew = phone_frames(&l.tick(Duration::from_secs(1800)));
        assert_eq!(renew.len(), 1);
        let out = l.on_frame(&server_frame(DhcpType::Ack, dhcp_of(&renew[0]).xid, IP, GW, GW_MAC), Duration::from_secs(1801));
        assert!(reports(&out).is_empty(), "same lease: no broker churn");
        // an ARP reply from some other host is not the gateway
        assert!(reports(&l.on_frame(&arp_reply(Ipv4Addr::new(10, 136, 188, 99), [7; 6]), ms(5))).is_empty());
    }

    #[test]
    fn hostile_frames_are_harmless() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        for f in [vec![], vec![0u8; 13], vec![0xffu8; 60], vec![0x08u8; 600]] {
            let _ = l.on_frame(&f, ms(1));
        }
        assert_eq!(l.phase(), &Phase::Up);
    }
}
