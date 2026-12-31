//! Broken and hostile data. On this Mac the phone's USB traffic is handled inside the root broker, so nothing a phone (or a
//! bad cable) sends may panic it, hang it, make it grow, or make it work without end. Seeded, so a failure repeats.
//! GARBAGE_ROUNDS=n (default 60000 per test).
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backend_macos::mac::parse;
use backend_macos::phone_link::control::{Control, ControlChannel};
use backend_macos::phone_link::link::{Link, LinkConfig, LinkOut, LinkReport, Phase};
use backend_macos::phone_link::rndis::{self, COMPLETION};
use backend_macos::phone_link::wire::{self, Arp, DhcpType, Mac};

const ME: Mac = [0x02, 0x4f, 0x52, 0x24, 0x37, 0x01];
const GW: Ipv4Addr = Ipv4Addr::new(10, 136, 188, 61);

fn rounds() -> u64 {
    std::env::var("GARBAGE_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    /// A valid message, damaged a little: that reaches deeper than noise does.
    fn damage(&mut self, good: &[u8]) -> Vec<u8> {
        let mut b = good.to_vec();
        for _ in 0..=self.below(4) {
            let len = b.len();
            if len < 8 {
                b.extend((0..8).map(|_| self.next() as u8));
                continue;
            }
            let at = self.below(len);
            match self.below(8) {
                0 => b[at] ^= 1 << self.below(8),
                1 => b[at] = [0, 1, 0x7f, 0x80, 0xfe, 0xff][self.below(6)],
                2 => b.truncate(at),
                3 => b.extend((0..self.below(64)).map(|i| i as u8)),
                4 | 5 => {
                    // a length or an offset, off by one or absurd
                    let v = [0, 1, 7, 8, 43, 44, len as u32 - 1, len as u32, len as u32 + 1, 0x7fff_ffff, 0x8000_0000, u32::MAX][self.below(12)];
                    let at = at.min(len - 4) & !3;
                    b[at..at + 4].copy_from_slice(&if self.below(2) == 0 { v.to_le_bytes() } else { v.to_be_bytes() });
                }
                6 => {
                    let part = b[at..].to_vec();
                    b.extend_from_slice(&part);
                }
                _ => drop(b.drain(at..(at + 1 + self.below(8)).min(len))),
            }
        }
        b.truncate(70_000);
        b
    }
}

fn w32(v: &mut Vec<u8>, x: &[u32]) {
    for x in x {
        v.extend_from_slice(&x.to_le_bytes());
    }
}

fn control_messages() -> Vec<Vec<u8>> {
    let msg = |ty: u32, body: &[u32]| {
        let mut v = Vec::new();
        w32(&mut v, &[ty, 8 + 4 * body.len() as u32]);
        w32(&mut v, body);
        v
    };
    vec![
        msg(rndis::MSG_INITIALIZE | COMPLETION, &[1, 0, 1, 0, 1, 0, 10, 15800, 0, 0, 0]),
        msg(rndis::MSG_QUERY | COMPLETION, &[2, 0, 6, 16, 0x415a_b402, 0x0000_6b3a]),
        msg(rndis::MSG_SET | COMPLETION, &[3, 0]),
        msg(rndis::MSG_KEEPALIVE, &[4]),
        msg(rndis::MSG_INDICATE_STATUS, &[0x4001_000B, 0, 0]),
    ]
}

#[test]
fn usb_messages() {
    let mut r = Rng(1);
    let mut transfer = Vec::new();
    for n in [60usize, 1514, 342] {
        rndis::push_packet(&mut transfer, &vec![0xAB; n], 16384).unwrap();
    }
    let control = control_messages();
    for i in 0..rounds() {
        let b = r.damage(&transfer);
        let (mut frames, mut bytes) = (0, 0);
        for p in rndis::packets(&b) {
            frames += 1;
            bytes += p.map_or(0, <[u8]>::len);
        }
        assert!(frames <= b.len() / 8 + 1 && bytes <= b.len(), "round {i}: {frames} frames, {bytes} bytes out of {}", b.len());
        let _ = rndis::parse_control(&r.damage(&control[i as usize % control.len()]));
    }
}

/// The control channel of a phone that answers with whatever `script` holds, for ever.
struct Chan(Arc<Mutex<VecDeque<Vec<u8>>>>, Arc<Mutex<u32>>);
impl ControlChannel for Chan {
    async fn send(&mut self, _msg: &[u8]) -> std::io::Result<()> {
        *self.1.lock().unwrap() += 1;
        Ok(())
    }
    async fn recv(&mut self) -> std::io::Result<Vec<u8>> {
        let mut q = self.0.lock().unwrap();
        let m = q.pop_front().unwrap_or_default();
        q.push_back(m.clone());
        Ok(m)
    }
}

#[tokio::test(start_paused = true)]
async fn a_phone_talking_nonsense_on_the_control_channel_is_given_up_in_seconds() {
    let mut r = Rng(2);
    let good = control_messages();
    for i in 0..rounds() / 100 {
        let script = (0..1 + r.below(6)).map(|_| { let k = r.below(good.len()); if r.below(3) == 0 { good[k].clone() } else { r.damage(&good[k]) } }).collect();
        let mut c = Control::new(Chan(Arc::new(Mutex::new(script)), Arc::default()));
        let t = tokio::time::Instant::now();
        let _ = c.initialize().await;
        assert!(t.elapsed() < Duration::from_secs(30), "round {i}: {:?}", t.elapsed());
    }
    // status messages without end: answered, not collected without end
    let mut c = Control::new(Chan(Arc::new(Mutex::new([good[4].clone()].into())), Arc::default()));
    for _ in 0..10_000 {
        c.service().await.unwrap();
    }
    assert!(c.indications.len() <= 64, "{} status messages kept", c.indications.len());
}

fn dhcp_reply(kind: DhcpType, xid: u32, ip: Ipv4Addr, lease: u32) -> Vec<u8> {
    let mut b = vec![0u8; 240];
    b[0] = 2;
    b[4..8].copy_from_slice(&xid.to_be_bytes());
    b[16..20].copy_from_slice(&ip.octets());
    b[28..34].copy_from_slice(&ME);
    b[236..240].copy_from_slice(&[99, 130, 83, 99]);
    b.extend_from_slice(&[53, 1, kind as u8, 54, 4]);
    b.extend_from_slice(&GW.octets());
    b.extend_from_slice(&[1, 4, 255, 255, 255, 0, 3, 4]);
    b.extend_from_slice(&GW.octets());
    b.extend_from_slice(&[6, 4]);
    b.extend_from_slice(&GW.octets());
    b.extend_from_slice(&[51, 4]);
    b.extend_from_slice(&lease.to_be_bytes());
    b.push(255);
    wire::build_udp(ME, [0x1a, 0xbe, 0x83, 0x24, 0xe8, 0x60], GW, Ipv4Addr::BROADCAST, 67, 68, &b)
}

fn link() -> Link {
    Link::new(LinkConfig { host_mac: ME, hold_grace: Duration::from_secs(30), verify_timeout: Duration::from_millis(500) })
}

/// A phone doing anything at all: the link state machine keeps its promises, and works again with a sane phone.
#[test]
fn the_link_survives_any_phone() {
    let mut r = Rng(3);
    for round in 0..rounds() / 60 {
        let (mut l, mut now, mut xid) = (link(), Duration::ZERO, 0);
        let mut up = false;
        for step in 0..200 {
            now += Duration::from_millis([0, 1, 50, 50, 500, 5_000, 40_000, 2_000_000][r.below(8)]);
            let ip = Ipv4Addr::new(10, 136, [188, 188, 7][r.below(3)], r.next() as u8);
            let kind = [DhcpType::Offer, DhcpType::Ack, DhcpType::Ack, DhcpType::Nak][r.below(4)];
            let lease = [0, 1, 60, 3600, u32::MAX][r.below(5)];
            let frame = match r.below(3) {
                0 => {
                    let mac = [2, 0, 0, 0, 0, r.next() as u8];
                    wire::build_arp(ME, &Arp { op: 2, sender_mac: mac, sender_ip: GW, target_mac: ME, target_ip: ip })
                }
                _ => dhcp_reply(kind, xid, ip, lease),
            };
            let out = match r.below(12) {
                0 => l.usb_up(now),
                1 => l.usb_down(now),
                2..=4 => l.tick(now),
                5..=8 => l.on_frame(&frame, now),
                _ => l.on_frame(&r.damage(&frame), now),
            };
            let what = format!("round {round}, step {step}: {:?}", l.phase());
            assert!(out.len() <= 6, "{what}: {} outputs at once", out.len());
            for o in out {
                match o {
                    LinkOut::ToPhone(f) => {
                        assert!(f.len() <= 1514, "{what}: a frame of {} bytes", f.len());
                        if let Some(m) = wire::parse_udp(&f).and_then(|u| wire::parse_dhcp(u.body)) {
                            xid = m.xid;
                        }
                    }
                    LinkOut::Report(LinkReport::Up { addr, prefix, gateway, dns, .. }) => {
                        platform::check_phone_lease(addr, prefix, gateway, &dns).unwrap();
                        up = true;
                    }
                    LinkOut::Report(LinkReport::Down) => up = false,
                    LinkOut::Report(_) => {}
                }
            }
            assert_eq!(l.current().is_some(), up, "{what}: address and reports disagree");
            if *l.phase() == Phase::Up {
                assert!(l.current().is_some(), "{what}");
            }
        }
        // now a sane phone
        l.usb_down(now);
        now += Duration::from_secs(60);
        l.tick(now);
        let mut frames: Vec<LinkOut> = l.usb_up(now);
        for _ in 0..40 {
            now += Duration::from_millis(500);
            frames.extend(l.tick(now));
            for f in std::mem::take(&mut frames) {
                let LinkOut::ToPhone(f) = f else { continue };
                let Some(m) = wire::parse_udp(&f).and_then(|u| wire::parse_dhcp(u.body)) else { continue };
                let kind = if m.kind() == Some(DhcpType::Discover) { DhcpType::Offer } else { DhcpType::Ack };
                frames.extend(l.on_frame(&dhcp_reply(kind, m.xid, Ipv4Addr::new(10, 136, 188, 1), 3600), now));
            }
        }
        assert_eq!(*l.phase(), Phase::Up, "round {round}: no link with a sane phone afterwards");
    }
}

/// How much a phone that misbehaves on purpose can make the Mac do.
#[test]
fn a_hostile_phone_cannot_make_the_link_work_without_end() {
    // 1: offers an address and refuses it, always and at once (a round trip takes 1 ms)
    let (mut l, mut now, mut sent) = (link(), Duration::ZERO, 0);
    let mut out = l.usb_up(now);
    while now < Duration::from_secs(60) {
        now += Duration::from_millis(1);
        let mut next = l.tick(now);
        for o in out {
            let LinkOut::ToPhone(f) = o else { continue };
            sent += 1;
            let Some(m) = wire::parse_udp(&f).and_then(|u| wire::parse_dhcp(u.body)) else { continue };
            let kind = if m.kind() == Some(DhcpType::Discover) { DhcpType::Offer } else { DhcpType::Nak };
            next.extend(l.on_frame(&dhcp_reply(kind, m.xid, Ipv4Addr::new(10, 136, 188, 1), 3600), now));
        }
        out = next;
    }
    assert!(sent < 200, "{sent} DHCP messages in a minute to a phone that refuses every address");

    // 2: gives an address, then answers ARP from a new hardware address every time: each one is a root command
    let (mut l, mut now, mut reports) = (link(), Duration::ZERO, 0);
    let mut out = l.usb_up(now);
    for _ in 0..4 {
        for o in std::mem::take(&mut out) {
            let LinkOut::ToPhone(f) = o else { continue };
            let Some(m) = wire::parse_udp(&f).and_then(|u| wire::parse_dhcp(u.body)) else { continue };
            let kind = if m.kind() == Some(DhcpType::Discover) { DhcpType::Offer } else { DhcpType::Ack };
            out.extend(l.on_frame(&dhcp_reply(kind, m.xid, Ipv4Addr::new(10, 136, 188, 1), 3600), now));
        }
    }
    assert_eq!(*l.phase(), Phase::Up);
    for i in 0..60_000u32 {
        now += Duration::from_millis(1);
        let [_, a, b, c] = i.to_be_bytes();
        let arp = wire::build_arp(ME, &Arp { op: 2, sender_mac: [2, 0, 0, a, b, c], sender_ip: GW, target_mac: ME, target_ip: Ipv4Addr::new(10, 136, 188, 1) });
        reports += l.on_frame(&arp, now).iter().filter(|o| matches!(o, LinkOut::Report(_))).count();
    }
    assert!(reports <= 120, "{reports} gateway address changes passed on in a minute");
}

#[test]
fn command_output() {
    let mut r = Rng(4);
    let good = [
        "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=36110435)\t79%; discharging; 13:28 remaining present: true\n",
        "bridge100: flags=8a63<UP,BROADCAST,SMART,RUNNING,ALLMULTI,SIMPLEX,MULTICAST> mtu 1500\n\tether 82:a9:97:00:00:64\n\tinet 192.168.2.1 netmask 0xffffff00 broadcast 192.168.2.255\n\tmember: ap1 flags=3<LEARNING,DISCOVER>\n\tmember: en11 flags=3<LEARNING,DISCOVER>\n\tstatus: active\n",
        "? (192.168.2.2) at 2:4f:52:24:37:1 on bridge100 ifscope [bridge]\n? (192.168.0.1) at (incomplete) on en0 ifscope [ethernet]\n",
        "An asterisk (*) denotes that a network service is disabled.\nWi-Fi\n*TetherSource\nPortncs 100Mbps\n",
        "(1) Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)\n\n(*) TetherSource\n(Hardware Port: feth1, Device: feth1)\n",
        "Manual Configuration\nIP address: 192.168.77.1\nSubnet mask: 255.255.255.0\nRouter: (null)\n",
    ];
    for i in 0..rounds() {
        let b = r.damage(good[i as usize % good.len()].as_bytes());
        let s = String::from_utf8_lossy(&b);
        let _ = (parse::batt(&s), parse::thermal_critical(&s), parse::services(&s), parse::service_ip(&s));
        let _ = (parse::arp_an(&s), parse::service_order(&s), parse::bridge(&s), parse::loose_mac(&s));
    }
}
