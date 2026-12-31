//! Phone-link supervisor (PLAN.md §2.5 "Blink recovery"). Pure state machine:
//!
//! - first attach → DHCP DISCOVER;
//! - USB gone → `Holding` (interface + address kept) for `hold_grace`;
//! - same phone back → gratuitous ARP + `who-has <cached gw>` **on the wire**; a reply within
//!   `verify_timeout` → `Up` (+ `GatewayMac` so the broker refreshes the Mac's ARP entry via AF_ROUTE) and a
//!   background INIT-REBOOT confirm; no reply → full DHCP (new subnet after a phone reboot) → `Up{readdressed}`;
//! - the phone's gateway MAC is new after every USB session: reported on the DHCP path too (live 2026-12-11: 22 min of
//!   silence because only the ARP path did);
//! - grace expires → `Down`. The grace runs from the *first* drop until the link is up again, so a phone that is back
//!   but gives no lease, or keeps dropping, cannot hold a dead address forever. With the phone attached DHCP goes on.
//!
//! Time is a monotonic `Duration` from the caller.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::dhcp::{DhcpClient, DhcpEvent, Lease};
use super::wire::{self, Mac};

/// A phone that comes back near the end of the hold still gets this long to answer before the address is given up.
const REATTACH_MIN: Duration = Duration::from_secs(10);

/// The gateway's hardware address may change this often in `MAC_WINDOW` (each change is a root command on the Mac). It
/// changes once per USB session; anything faster is a phone gone wrong.
const MAC_CHANGES: u32 = 5;
const MAC_WINDOW: Duration = Duration::from_secs(10);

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
    /// Changes of `gw_mac` passed on since then.
    mac_changes: (Duration, u32),
    /// Since when `current` has been unconfirmed (first USB drop); None while the link is up or has no address.
    held_since: Option<Duration>,
    /// Last USB (re)attach.
    usb_up_at: Duration,
}

impl Link {
    pub fn new(cfg: LinkConfig) -> Self {
        Self {
            cfg,
            dhcp: DhcpClient::new(cfg.host_mac),
            current: None,
            phase: Phase::NoDevice,
            gw_mac: None,
            mac_changes: (Duration::ZERO, 0),
            held_since: None,
            usb_up_at: Duration::ZERO,
        }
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
        self.usb_up_at = now;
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
            let first = self.held_since.is_none();
            self.phase = Phase::Holding { since: *self.held_since.get_or_insert(now) };
            let mut out = if first { vec![LinkOut::Report(LinkReport::Holding)] } else { vec![] };
            // A phone that comes back at once and drops again and again: the end of the hold must not depend on a tick
            // falling into one of the short gaps.
            out.extend(self.tick(now));
            out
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
                if now.saturating_sub(self.mac_changes.0) >= MAC_WINDOW {
                    self.mac_changes = (now, 0);
                }
                let verifying = matches!(self.phase, Phase::Verifying { .. });
                if self.gw_mac != Some(a.sender_mac) && (verifying || self.mac_changes.1 < MAC_CHANGES) {
                    self.gw_mac = Some(a.sender_mac);
                    self.mac_changes.1 += 1;
                    out.push(LinkOut::Report(LinkReport::GatewayMac { gateway: l.gateway, mac: a.sender_mac }));
                }
                if verifying {
                    let l = l.clone();
                    self.phase = Phase::Up;
                    self.held_since = None;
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
                // Same gateway address over a new USB session: the Mac still has its old MAC cached.
                let stale_mac = !was_up
                    && self.current.as_ref().is_some_and(|c| c.gateway == l.gateway)
                    && self.gw_mac != Some(l.server_mac);
                self.current = Some(l.clone());
                self.phase = Phase::Up;
                self.held_since = None;
                if changed || !was_up {
                    let mut out = Vec::new();
                    if stale_mac {
                        if l.server == l.gateway {
                            self.gw_mac = Some(l.server_mac);
                        }
                        out.push(LinkOut::Report(LinkReport::GatewayMac { gateway: l.gateway, mac: l.server_mac }));
                    }
                    out.push(LinkOut::Report(up_report(&l, readdressed)));
                    out
                } else {
                    vec![] // renewal / confirm of the same lease: nothing to tell the broker
                }
            }
            DhcpEvent::Lost => {
                // Address no longer valid; the DHCP client is already rediscovering.
                self.current = None;
                self.held_since = None;
                self.phase = Phase::Acquiring;
                vec![LinkOut::Report(LinkReport::Down)]
            }
        }
    }

    pub fn tick(&mut self, now: Duration) -> Vec<LinkOut> {
        let mut out = Vec::new();
        if let Some(since) = self.held_since {
            let attached = !matches!(self.phase, Phase::Holding { .. } | Phase::NoDevice);
            let until = since + self.cfg.hold_grace;
            let until = if attached { until.max(self.usb_up_at + REATTACH_MIN) } else { until };
            if now >= until {
                self.current = None;
                self.held_since = None;
                out.push(LinkOut::Report(LinkReport::Down));
                if attached {
                    self.phase = Phase::Acquiring; // the phone is there: DHCP keeps asking below
                } else {
                    self.phase = Phase::NoDevice;
                    self.dhcp = DhcpClient::new(self.cfg.host_mac);
                    return out;
                }
            }
        }
        match self.phase {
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

    /// A gateway that changes its hardware address without end is passed on a few times, not each time. That must cost
    /// neither the address it ends up with nor a quick way back up after a blink in the middle of it.
    #[test]
    fn a_flood_of_gateway_macs_is_limited_and_a_blink_still_recovers_at_once() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        let mut passed_on = 0;
        for i in 0..200u8 {
            passed_on += reports(&l.on_frame(&arp_reply(GW, [2, 0, 0, 0, 1, i]), ms(100 + u64::from(i)))).len();
        }
        assert_eq!(passed_on, MAC_CHANGES as usize);
        l.usb_down(ms(400));
        l.usb_up(ms(500));
        let new = [2, 0, 0, 0, 2, 0];
        let out = reports(&l.on_frame(&arp_reply(GW, new), ms(510)));
        assert!(matches!(out[..], [LinkReport::GatewayMac { mac, .. }, LinkReport::Up { .. }] if mac == new), "{out:?}");
        // the last address of a flood gets through once it is over
        for i in 0..50u8 {
            l.on_frame(&arp_reply(GW, [2, 0, 0, 0, 3, i]), ms(600 + u64::from(i)));
        }
        let out = reports(&l.on_frame(&arp_reply(GW, [2, 0, 0, 0, 3, 49]), ms(20_000)));
        assert_eq!(out, vec![LinkReport::GatewayMac { gateway: GW, mac: [2, 0, 0, 0, 3, 49] }]);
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
    fn same_lease_by_dhcp_after_a_drop_still_refreshes_the_gateway_mac() {
        // Live 2026-12-11 02:32: the phone was back within the hold, but its gateway answered the ARP check too late;
        // DHCP then gave the same address. Without the new MAC the Mac kept sending to the old one for 22 minutes.
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        l.usb_down(ms(1000));
        l.usb_up(ms(1600));
        let new_mac = [0x82, 0xae, 0xc1, 0x4a, 0xb7, 0x18];
        let d = phone_frames(&l.tick(ms(2100)));
        let req = phone_frames(&l.on_frame(&server_frame(DhcpType::Offer, dhcp_of(&d[0]).xid, IP, GW, new_mac), ms(2110)));
        let out = l.on_frame(&server_frame(DhcpType::Ack, dhcp_of(&req[0]).xid, IP, GW, new_mac), ms(2120));
        assert_eq!(
            reports(&out),
            vec![
                LinkReport::GatewayMac { gateway: GW, mac: new_mac },
                LinkReport::Up { addr: IP, prefix: 24, gateway: GW, dns: vec![GW], readdressed: false },
            ]
        );
        // the late ARP answer from the same MAC changes nothing any more
        assert!(reports(&l.on_frame(&arp_reply(GW, new_mac), ms(2300))).is_empty());
    }

    #[test]
    fn a_phone_that_is_back_but_hands_out_no_lease_does_not_hold_forever() {
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        assert_eq!(reports(&l.usb_down(ms(1000))), vec![LinkReport::Holding]);
        l.usb_up(ms(5000));
        let mut all = Vec::new();
        for t in (5050..=60_000).step_by(50) {
            all.extend(l.tick(ms(t)).into_iter().map(|o| (t, o)));
        }
        let downs: Vec<_> = all.iter().filter(|(_, o)| matches!(o, LinkOut::Report(_))).collect();
        assert_eq!(downs, vec![&(31_000, LinkOut::Report(LinkReport::Down))], "one Down, 30 s after the drop");
        assert!(l.current().is_none());
        let last = all.iter().rev().find_map(|(t, o)| if let LinkOut::ToPhone(f) = o { Some((*t, f.clone())) } else { None });
        let (t, f) = last.unwrap();
        assert!(t > 45_000 && dhcp_of(&f).kind() == Some(DhcpType::Discover), "still asking for an address at {t} ms");
        // the phone's DHCP server wakes up: straight to Up
        let xid = dhcp_of(&f).xid;
        let req = phone_frames(&l.on_frame(&server_frame(DhcpType::Offer, xid, IP, GW, GW_MAC), ms(60_010)));
        let out = l.on_frame(&server_frame(DhcpType::Ack, dhcp_of(&req[0]).xid, IP, GW, GW_MAC), ms(60_020));
        assert!(matches!(reports(&out)[..], [LinkReport::Up { readdressed: false, .. }]));
    }

    #[test]
    fn a_flapping_phone_keeps_the_first_hold_and_one_that_returns_late_gets_a_fair_try() {
        // drops again and again without ever giving a lease: the hold still ends 30 s after the first drop
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        assert_eq!(reports(&l.usb_down(ms(1000))), vec![LinkReport::Holding]);
        for k in 0..5u64 {
            l.usb_up(ms(2000 + k * 5000));
            assert!(reports(&l.usb_down(ms(4000 + k * 5000))).is_empty(), "already holding: not reported again");
        }
        assert!(reports(&l.tick(ms(30_950))).is_empty());
        assert_eq!(reports(&l.tick(ms(31_000))), vec![LinkReport::Down]);
        assert_eq!(l.phase(), &Phase::NoDevice);

        // the same without a single tick in the gaps, and on and on: the drop itself ends the hold
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        l.usb_down(ms(1000));
        let mut down_at = Vec::new();
        for k in 1..12u64 {
            l.usb_up(ms(1000 + k * 5000 - 4900));
            if reports(&l.usb_down(ms(1000 + k * 5000))) == [LinkReport::Down] {
                down_at.push(k * 5);
            }
        }
        assert_eq!(down_at, [30], "s after the first drop, once");

        // back 1 s before the grace ends: DHCP gets its 10 s before the address is given up
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        l.usb_down(ms(1000));
        l.usb_up(ms(30_000));
        for t in (30_050..40_000).step_by(50) {
            assert!(reports(&l.tick(ms(t))).is_empty(), "gave up at {t} ms");
        }
        assert_eq!(reports(&l.tick(ms(40_000))), vec![LinkReport::Down]);

        // a later drop, after a good lease, starts a new hold of its own
        let mut l = Link::new(cfg());
        bring_up(&mut l, GW, IP, GW_MAC, ms(0));
        l.usb_down(ms(1000));
        l.usb_up(ms(2000));
        l.on_frame(&arp_reply(GW, GW_MAC), ms(2010));
        assert_eq!(l.phase(), &Phase::Up);
        assert_eq!(reports(&l.usb_down(ms(29_000))), vec![LinkReport::Holding]);
        assert!(reports(&l.tick(ms(31_000))).is_empty());
        assert_eq!(reports(&l.tick(ms(59_000))), vec![LinkReport::Down]);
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
