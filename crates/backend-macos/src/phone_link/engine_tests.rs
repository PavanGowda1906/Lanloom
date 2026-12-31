//! End-to-end engine tests against a scripted fake phone (RNDIS control responder + DHCP server + ARP responder),
//! with paused tokio time. Covers bring-up, blink with gateway-MAC change, subnet-change fallback, grace expiry,
//! aggregation, keepalive, malformed RNDIS from the phone, and presence reports.

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use super::*;
use crate::phone_link::control::ControlChannel;
use crate::phone_link::link::LinkConfig;
use crate::phone_link::rndis::{self, COMPLETION};
use crate::phone_link::wire::{self, Arp, DhcpType, Mac};

const HOST_MAC: Mac = [0x02, 0x4f, 0x52, 0x24, 0x37, 0x01];

struct PhoneNet {
    gw: Ipv4Addr,
    prefix: u8,
    gw_mac: Mac,
    answer_arp: bool,
    answer_dhcp: bool,
    /// USB transfers to it never complete.
    takes_no_data: bool,
    /// A bad cable: this many of 1000 answers are lost, as many arrive twice.
    bad_per_mille: u64,
    seed: u64,
    leases: HashMap<Mac, Ipv4Addr>,
    dhcp_log: Vec<DhcpType>,
    host_frames: Vec<Vec<u8>>,
    max_transfer: u32,
    max_packets: u32,
    keepalive_cmplts: Vec<u32>,
    pending_ctl: VecDeque<Vec<u8>>,
}

type Shared = Arc<Mutex<PhoneNet>>;

fn lock(p: &Shared) -> std::sync::MutexGuard<'_, PhoneNet> {
    p.lock().unwrap()
}

fn new_phone() -> Shared {
    Arc::new(Mutex::new(PhoneNet {
        gw: Ipv4Addr::new(10, 136, 188, 61),
        prefix: 24,
        gw_mac: [0x1a, 0xbe, 0x83, 0x24, 0xe8, 0x60],
        answer_arp: true,
        answer_dhcp: true,
        takes_no_data: false,
        bad_per_mille: 0,
        seed: 1,
        leases: HashMap::new(),
        dhcp_log: Vec::new(),
        host_frames: Vec::new(),
        max_transfer: 15800,
        max_packets: 10,
        keepalive_cmplts: Vec::new(),
        pending_ctl: VecDeque::new(),
    }))
}

fn mix(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn w32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn ctl_reply(msg: &[u8], net: &PhoneNet) -> Option<Vec<u8>> {
    let ty = u32::from_le_bytes(msg[0..4].try_into().ok()?);
    let req = u32::from_le_bytes(msg[8..12].try_into().ok()?);
    let mut v = Vec::new();
    match ty {
        rndis::MSG_INITIALIZE => {
            w32(&mut v, rndis::MSG_INITIALIZE | COMPLETION);
            w32(&mut v, 52);
            w32(&mut v, req);
            w32(&mut v, 0);
            w32(&mut v, 1);
            w32(&mut v, 0);
            w32(&mut v, 1);
            w32(&mut v, 0);
            w32(&mut v, net.max_packets);
            w32(&mut v, net.max_transfer);
            w32(&mut v, 0);
            w32(&mut v, 0);
            w32(&mut v, 0);
        }
        rndis::MSG_QUERY => {
            w32(&mut v, rndis::MSG_QUERY | COMPLETION);
            w32(&mut v, 30);
            w32(&mut v, req);
            w32(&mut v, 0);
            w32(&mut v, 6);
            w32(&mut v, 16);
            v.extend_from_slice(&[0x02, 0xb4, 0x5a, 0x41, 0x3a, 0x6b]);
        }
        rndis::MSG_SET => {
            w32(&mut v, rndis::MSG_SET | COMPLETION);
            w32(&mut v, 16);
            w32(&mut v, req);
            w32(&mut v, 0);
        }
        _ => return None,
    }
    Some(v)
}

fn subnet_host(net: &PhoneNet, n: u8) -> Ipv4Addr {
    let g = net.gw.octets();
    Ipv4Addr::new(g[0], g[1], g[2], n)
}

fn in_subnet(net: &PhoneNet, ip: Ipv4Addr) -> bool {
    crate_network(ip, net.prefix) == crate_network(net.gw, net.prefix)
}
fn crate_network(a: Ipv4Addr, p: u8) -> u32 {
    u32::from(a) & (u32::MAX << (32 - u32::from(p)))
}

fn server_dhcp(net: &PhoneNet, kind: DhcpType, xid: u32, chaddr: Mac, yiaddr: Ipv4Addr) -> Vec<u8> {
    let mut b = vec![0u8; 240];
    b[0] = 2;
    b[4..8].copy_from_slice(&xid.to_be_bytes());
    b[16..20].copy_from_slice(&yiaddr.octets());
    b[28..34].copy_from_slice(&chaddr);
    b[236..240].copy_from_slice(&[99, 130, 83, 99]);
    b.extend_from_slice(&[53, 1, kind as u8, 54, 4]);
    b.extend_from_slice(&net.gw.octets());
    b.extend_from_slice(&[1, 4, 255, 255, 255, 0, 3, 4]);
    b.extend_from_slice(&net.gw.octets());
    b.extend_from_slice(&[6, 4]);
    b.extend_from_slice(&net.gw.octets());
    b.extend_from_slice(&[51, 4, 0, 0, 0x0e, 0x10, 255]);
    wire::build_udp(chaddr, net.gw_mac, net.gw, Ipv4Addr::BROADCAST, 67, 68, &b)
}

/// The phone's reaction to one Mac→phone frame.
fn phone_handle(net: &mut PhoneNet, frame: &[u8]) -> Vec<Vec<u8>> {
    net.host_frames.push(frame.to_vec());
    if let Some(a) = wire::parse_arp(frame) {
        if a.op == 1 && a.target_ip == net.gw && net.answer_arp {
            return vec![wire::build_arp(
                a.sender_mac,
                &Arp { op: 2, sender_mac: net.gw_mac, sender_ip: net.gw, target_mac: a.sender_mac, target_ip: a.sender_ip },
            )];
        }
        return vec![];
    }
    let Some(u) = wire::parse_udp(frame) else { return vec![] };
    if u.dport != 67 {
        return vec![];
    }
    let Some(m) = wire::parse_dhcp(u.body) else { return vec![] };
    let Some(kind) = m.kind() else { return vec![] };
    net.dhcp_log.push(kind);
    if !net.answer_dhcp {
        return vec![];
    }
    let n = net.leases.len() as u8 + 1;
    let ip = *net.leases.entry(m.chaddr).or_insert_with(|| Ipv4Addr::new(0, 0, 0, n));
    // like a real DHCP server: never the gateway's own address
    let first = if subnet_host(net, 1) == net.gw { subnet_host(net, 2) } else { subnet_host(net, 1) };
    let ip = if in_subnet(net, ip) && ip != net.gw { ip } else { first };
    net.leases.insert(m.chaddr, ip);
    match kind {
        DhcpType::Discover => vec![server_dhcp(net, DhcpType::Offer, m.xid, m.chaddr, ip)],
        DhcpType::Request => {
            let want = m.requested_ip.or(m.ciaddr).unwrap_or(ip);
            if in_subnet(net, want) {
                vec![server_dhcp(net, DhcpType::Ack, m.xid, m.chaddr, want)]
            } else {
                vec![server_dhcp(net, DhcpType::Nak, m.xid, m.chaddr, Ipv4Addr::UNSPECIFIED)]
            }
        }
        _ => vec![],
    }
}

// ---------------------------------------------------------------- fake transports

struct FakeCtl(Shared);
impl ControlChannel for FakeCtl {
    async fn send(&mut self, msg: &[u8]) -> std::io::Result<()> {
        let mut n = lock(&self.0);
        let ty = u32::from_le_bytes(msg[0..4].try_into().unwrap());
        if ty == rndis::MSG_KEEPALIVE | COMPLETION {
            n.keepalive_cmplts.push(u32::from_le_bytes(msg[8..12].try_into().unwrap()));
            return Ok(());
        }
        if let Some(r) = ctl_reply(msg, &n) {
            n.pending_ctl.push_back(r);
        }
        Ok(())
    }
    async fn recv(&mut self) -> std::io::Result<Vec<u8>> {
        Ok(lock(&self.0).pending_ctl.pop_front().unwrap_or_default())
    }
}

struct FakeIn(mpsc::UnboundedReceiver<Vec<u8>>, watch::Receiver<bool>);
impl BulkIn for FakeIn {
    async fn recv(&mut self) -> std::io::Result<Vec<u8>> {
        if *self.1.borrow() {
            return Err(std::io::Error::other("gone"));
        }
        tokio::select! {
            m = self.0.recv() => m.ok_or_else(|| std::io::Error::other("gone")),
            _ = self.1.wait_for(|g| *g) => Err(std::io::Error::other("gone")),
        }
    }
}

struct FakeOut {
    phone: Shared,
    to_host: mpsc::UnboundedSender<Vec<u8>>,
    alive: Arc<AtomicBool>,
    transfers: Arc<Mutex<Vec<usize>>>,
}
impl BulkOut for FakeOut {
    async fn send(&mut self, transfer: Vec<u8>) -> std::io::Result<()> {
        if lock(&self.phone).takes_no_data {
            std::future::pending::<()>().await;
        }
        if !self.alive.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("gone"));
        }
        self.transfers.lock().unwrap().push(rndis::packets(&transfer).count());
        let frames: Vec<Vec<u8>> = rndis::packets(&transfer).map(|f| f.unwrap().to_vec()).collect();
        for f in frames {
            let replies = phone_handle(&mut lock(&self.phone), &f);
            for r in replies {
                let mut t = Vec::new();
                rndis::push_packet(&mut t, &r, 16384).unwrap();
                let (bad, luck) = {
                    let mut n = lock(&self.phone);
                    (n.bad_per_mille, mix(&mut n.seed) % 1000)
                };
                if luck < bad {
                    continue;
                }
                if luck < 2 * bad {
                    let _ = self.to_host.send(t.clone());
                }
                let _ = self.to_host.send(t);
            }
        }
        Ok(())
    }
}

struct FakeNotify(mpsc::UnboundedReceiver<()>);
impl Notify for FakeNotify {
    async fn wait(&mut self) -> std::io::Result<()> {
        match self.0.recv().await {
            Some(()) => Ok(()),
            None => std::future::pending().await,
        }
    }
}

type FakeSession = Session<FakeCtl, FakeIn, FakeOut, FakeNotify>;

struct FakeSource(mpsc::UnboundedReceiver<SourceEvent<FakeSession>>);
impl DeviceSource for FakeSource {
    type Session = FakeSession;
    async fn next(&mut self) -> SourceEvent<FakeSession> {
        loop {
            match self.0.recv().await {
                Some(SourceEvent::Attached(s)) if *s.rx.1.borrow() => {} // unplugged again before anybody looked
                Some(e) => return e,
                None => std::future::pending().await,
            }
        }
    }
}

struct FakeHostRx(mpsc::UnboundedReceiver<Vec<Vec<u8>>>);
impl HostRx for FakeHostRx {
    async fn read(&mut self) -> std::io::Result<Vec<Vec<u8>>> {
        match self.0.recv().await {
            Some(v) => Ok(v),
            None => std::future::pending().await,
        }
    }
}

#[derive(Clone, Default)]
struct FakeHostTx(Arc<Mutex<Vec<Vec<u8>>>>);
impl HostTx for FakeHostTx {
    fn write(&mut self, frames: &[&[u8]]) -> std::io::Result<()> {
        self.0.lock().unwrap().extend(frames.iter().map(|f| f.to_vec()));
        Ok(())
    }
}

/// A plugged-in phone session; dropping `to_host` + clearing `alive` = USB gone.
struct Plug {
    to_host: Option<mpsc::UnboundedSender<Vec<u8>>>,
    notify: mpsc::UnboundedSender<()>,
    alive: Arc<AtomicBool>,
    transfers: Arc<Mutex<Vec<usize>>>,
    gone: watch::Sender<bool>,
}
impl Plug {
    fn unplug(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.to_host = None;
        self.gone.send_replace(true);
    }
    fn inject_raw(&self, transfer: Vec<u8>) {
        self.to_host.as_ref().unwrap().send(transfer).unwrap();
    }
}

fn plug(phone: &Shared) -> (FakeSession, Plug) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (ntx, nrx) = mpsc::unbounded_channel();
    let alive = Arc::new(AtomicBool::new(true));
    let transfers = Arc::new(Mutex::new(Vec::new()));
    let (gone, gone_rx) = watch::channel(false);
    let s = Session {
        ctl: FakeCtl(Arc::clone(phone)),
        rx: FakeIn(rx, gone_rx),
        tx: FakeOut { phone: Arc::clone(phone), to_host: tx.clone(), alive: Arc::clone(&alive), transfers: Arc::clone(&transfers) },
        notify: FakeNotify(nrx),
    };
    (s, Plug { to_host: Some(tx), notify: ntx, alive, transfers, gone })
}

struct Harness {
    phone: Shared,
    src: mpsc::UnboundedSender<SourceEvent<FakeSession>>,
    host_in: mpsc::UnboundedSender<Vec<Vec<u8>>>,
    host_out: FakeHostTx,
    reports: mpsc::Receiver<LinkReport>,
    _shutdown: watch::Sender<bool>,
}

fn start() -> Harness {
    let phone = new_phone();
    let (src_tx, src_rx) = mpsc::unbounded_channel();
    let (hin_tx, hin_rx) = mpsc::unbounded_channel();
    let host_out = FakeHostTx::default();
    let (rep_tx, rep_rx) = mpsc::channel(64);
    let (sd_tx, sd_rx) = watch::channel(false);
    let cfg = LinkConfig { host_mac: HOST_MAC, hold_grace: Duration::from_secs(30), verify_timeout: Duration::from_millis(500) };
    let engine = Engine::new(cfg, FakeSource(src_rx), FakeHostRx(hin_rx), host_out.clone(), rep_tx);
    tokio::spawn(engine.run(sd_rx));
    Harness { phone, src: src_tx, host_in: hin_tx, host_out, reports: rep_rx, _shutdown: sd_tx }
}

impl Harness {
    fn attach(&self) -> Plug {
        let (s, p) = plug(&self.phone);
        let _ = self.src.send(SourceEvent::Attached(s));
        p
    }
    async fn report(&mut self) -> LinkReport {
        tokio::time::timeout(Duration::from_secs(120), self.reports.recv()).await.unwrap().unwrap()
    }
    fn dhcp_log(&self) -> Vec<DhcpType> {
        lock(&self.phone).dhcp_log.clone()
    }
}

fn up(addr: [u8; 4], gw: [u8; 4], readdressed: bool) -> LinkReport {
    LinkReport::Up {
        addr: Ipv4Addr::from(addr),
        prefix: 24,
        gateway: Ipv4Addr::from(gw),
        dns: vec![Ipv4Addr::from(gw)],
        readdressed,
    }
}

// ---------------------------------------------------------------- tests

#[tokio::test(start_paused = true)]
async fn bring_up_gets_lease_and_forwards_to_host() {
    let mut h = start();
    let _p = h.attach();
    assert_eq!(h.report().await, up([10, 136, 188, 1], [10, 136, 188, 61], false));
    assert_eq!(h.dhcp_log(), vec![DhcpType::Discover, DhcpType::Request]);
    // DHCP replies were also delivered to the Mac's stack (everything is forwarded)
    assert!(h.host_out.0.lock().unwrap().iter().any(|f| wire::parse_udp(f).is_some_and(|u| u.sport == 67)));
}

#[tokio::test(start_paused = true)]
async fn blink_with_new_gateway_mac_recovers_without_discover() {
    let mut h = start();
    let mut p = h.attach();
    h.report().await; // Up
    p.unplug();
    assert_eq!(h.report().await, LinkReport::Holding);
    tokio::time::sleep(Duration::from_secs(3)).await; // the adb tcpip blink
    let new_mac = [0x92, 0xdd, 0xf8, 0x87, 0x34, 0xd8];
    lock(&h.phone).gw_mac = new_mac;
    lock(&h.phone).dhcp_log.clear();
    let t0 = tokio::time::Instant::now();
    let _p2 = h.attach();
    assert_eq!(h.report().await, LinkReport::GatewayMac { gateway: Ipv4Addr::new(10, 136, 188, 61), mac: new_mac });
    assert_eq!(h.report().await, up([10, 136, 188, 1], [10, 136, 188, 61], false));
    assert!(t0.elapsed() < Duration::from_millis(500), "cached path, took {:?}", t0.elapsed());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let log = h.dhcp_log();
    assert!(!log.contains(&DhcpType::Discover), "no full DHCP on a blink: {log:?}");
    assert!(log.contains(&DhcpType::Request), "background INIT-REBOOT confirm");
    // the gratuitous ARP for our address went to the phone first
    let frames = lock(&h.phone).host_frames.clone();
    assert!(frames.iter().any(|f| wire::parse_arp(f).is_some_and(|a| a.sender_ip == a.target_ip)));
}

/// The phone stays on USB but takes no data, and opening it anew does not help. The hold must still end after its
/// 30 s although the phone is "back" every few seconds, and everything must work again once the phone does.
#[tokio::test(start_paused = true)]
async fn a_phone_that_takes_no_data_ends_as_down_and_recovers() {
    let mut h = start();
    let first = h.attach();
    h.report().await; // Up
    lock(&h.phone).takes_no_data = true;
    let t0 = tokio::time::Instant::now();
    h.host_in.send(vec![vec![0xAA; 100]]).unwrap();
    assert_eq!(h.report().await, LinkReport::Holding);
    assert_eq!(t0.elapsed(), SEND_TIMEOUT, "not frozen for ever");
    drop(first);
    // what the USB source does: it finds the phone again at once, every time
    let mut plugs = vec![h.attach()];
    let down = loop {
        match tokio::time::timeout(Duration::from_millis(5100), h.reports.recv()).await {
            Ok(r) => break r.unwrap(),
            Err(_) => plugs.push(h.attach()),
        }
        assert!(t0.elapsed() < Duration::from_secs(120), "Down never came");
    };
    assert_eq!(down, LinkReport::Down);
    assert!(t0.elapsed() <= Duration::from_secs(5 + 30 + 11), "{:?}", t0.elapsed());
    // for hours: opened anew once in 10 s (5 s until the send gives up, 5 s pause), not without a break
    let before = plugs.iter().filter(|p| p.to_host.as_ref().is_some_and(|t| t.is_closed())).count();
    for _ in 0..200 {
        plugs.push(h.attach());
    }
    tokio::time::sleep(Duration::from_secs(600)).await;
    let opened = plugs.iter().filter(|p| p.to_host.as_ref().is_some_and(|t| t.is_closed())).count() - before;
    assert!((10..=61).contains(&opened), "{opened} times in 10 min");
    // it works again
    lock(&h.phone).takes_no_data = false;
    plugs.push(h.attach());
    assert!(matches!(h.report().await, LinkReport::Up { .. }));
}

#[tokio::test(start_paused = true)]
async fn phone_reboot_new_subnet_falls_back_to_dhcp() {
    let mut h = start();
    let mut p = h.attach();
    h.report().await;
    p.unplug();
    assert_eq!(h.report().await, LinkReport::Holding);
    {
        let mut n = lock(&h.phone);
        n.gw = Ipv4Addr::new(10, 47, 3, 1); // old gateway no longer answers
        n.leases.clear();
    }
    let t0 = tokio::time::Instant::now();
    let _p2 = h.attach();
    assert_eq!(h.report().await, up([10, 47, 3, 2], [10, 47, 3, 1], true));
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(500) && took < Duration::from_secs(4), "took {took:?}");
}

#[tokio::test(start_paused = true)]
async fn grace_expiry_reports_down_then_fresh_discover() {
    let mut h = start();
    let mut p = h.attach();
    h.report().await;
    p.unplug();
    assert_eq!(h.report().await, LinkReport::Holding);
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(h.report().await, LinkReport::Down);
    lock(&h.phone).dhcp_log.clear();
    let _p2 = h.attach();
    assert!(matches!(h.report().await, LinkReport::Up { readdressed: false, .. }));
    assert_eq!(h.dhcp_log()[0], DhcpType::Discover);
}

#[tokio::test(start_paused = true)]
async fn phone_back_without_a_working_dhcp_server_gives_the_address_up_and_recovers_later() {
    let mut h = start();
    let mut p = h.attach();
    h.report().await;
    p.unplug();
    let t0 = tokio::time::Instant::now();
    assert_eq!(h.report().await, LinkReport::Holding);
    lock(&h.phone).answer_arp = false;
    lock(&h.phone).answer_dhcp = false;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let _p2 = h.attach();
    assert_eq!(h.report().await, LinkReport::Down);
    let took = t0.elapsed();
    assert!(took >= Duration::from_secs(29) && took < Duration::from_secs(32), "gave up after {took:?}");
    tokio::time::sleep(Duration::from_secs(20)).await;
    lock(&h.phone).answer_dhcp = true; // the phone's DHCP server is alive again, same USB session
    let t1 = tokio::time::Instant::now();
    assert_eq!(h.report().await, up([10, 136, 188, 1], [10, 136, 188, 61], false));
    assert!(t1.elapsed() < Duration::from_secs(10), "asked again within the retry step, took {:?}", t1.elapsed());
}

#[tokio::test(start_paused = true)]
async fn host_frames_are_aggregated_within_device_limits() {
    let mut h = start();
    lock(&h.phone).max_packets = 2;
    let p = h.attach();
    h.report().await;
    p.transfers.lock().unwrap().clear();
    let frames: Vec<Vec<u8>> = (0..5u8).map(|i| vec![i; 100]).collect();
    h.host_in.send(frames).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(*p.transfers.lock().unwrap(), vec![2, 2, 1]);
    assert_eq!(aggregate(&vec![vec![1u8; 1514]; 20], 15800, 64).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn malformed_rndis_from_phone_is_survived() {
    let mut h = start();
    let p = h.attach();
    h.report().await;
    let before = h.host_out.0.lock().unwrap().len();
    // garbage, a lying length, then a good frame in its own transfer
    p.inject_raw(vec![0xff; 37]);
    let mut lie = vec![0u8; 44];
    lie[0] = 1;
    lie[4..8].copy_from_slice(&44u32.to_le_bytes());
    lie[12..16].copy_from_slice(&9999u32.to_le_bytes());
    p.inject_raw(lie);
    let mut good = Vec::new();
    rndis::push_packet(&mut good, &[7u8; 60], 16384).unwrap();
    p.inject_raw(good);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let after = h.host_out.0.lock().unwrap().clone();
    assert_eq!(after.len(), before + 1);
    assert_eq!(after.last().unwrap(), &vec![7u8; 60]);
}

#[tokio::test(start_paused = true)]
async fn device_keepalive_is_answered() {
    let mut h = start();
    let p = h.attach();
    h.report().await;
    let mut ka = Vec::new();
    w32(&mut ka, rndis::MSG_KEEPALIVE);
    w32(&mut ka, 12);
    w32(&mut ka, 77);
    lock(&h.phone).pending_ctl.push_back(ka);
    p.notify.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(lock(&h.phone).keepalive_cmplts, vec![77]);
}

#[tokio::test(start_paused = true)]
async fn presence_reports_when_no_device() {
    let mut h = start();
    h.src.send(SourceEvent::TetheringOff).unwrap();
    assert_eq!(h.report().await, LinkReport::TetheringOff);
    h.src.send(SourceEvent::Absent).unwrap();
    assert_eq!(h.report().await, LinkReport::Absent);
}

#[tokio::test(start_paused = true)]
async fn dhcp_renews_at_t1_without_broker_churn() {
    let mut h = start();
    let _p = h.attach();
    h.report().await;
    lock(&h.phone).dhcp_log.clear();
    tokio::time::sleep(Duration::from_secs(1801)).await;
    assert_eq!(h.dhcp_log(), vec![DhcpType::Request], "RENEW at T1 (50% of 3600 s)");
    assert!(h.reports.try_recv().is_err(), "same lease renewed: no report");
}

#[tokio::test(start_paused = true)]
async fn tethering_off_during_hold_is_reported_when_the_hold_expires() {
    let mut h = start();
    let mut p = h.attach();
    h.report().await;
    p.unplug();
    assert_eq!(h.report().await, LinkReport::Holding);
    let _ = h.src.send(SourceEvent::TetheringOff); // phone came back in a non-tethering USB mode
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(h.report().await, LinkReport::Down);
    assert_eq!(h.report().await, LinkReport::TetheringOff);
}

#[tokio::test(start_paused = true)]
async fn phone_in_use_is_reported_and_named() {
    let mut h = start();
    h.src.send(SourceEvent::InUse("AndroidTether (pid 526)".into())).unwrap();
    assert_eq!(h.report().await, LinkReport::InUse { by: "AndroidTether (pid 526)".into() });
    h.src.send(SourceEvent::Absent).unwrap();
    assert_eq!(h.report().await, LinkReport::Absent);
}

#[tokio::test(start_paused = true)]
async fn phone_taken_by_another_app_during_a_hold_is_reported_when_the_hold_expires() {
    // live 2026-12-12: AndroidTether opened the phone 2 s after our link came up; the user saw "phone disconnected"
    let mut h = start();
    let mut p = h.attach();
    h.report().await;
    p.unplug();
    assert_eq!(h.report().await, LinkReport::Holding);
    let _ = h.src.send(SourceEvent::InUse("AndroidTether (pid 526)".into()));
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(h.report().await, LinkReport::Down);
    assert_eq!(h.report().await, LinkReport::InUse { by: "AndroidTether (pid 526)".into() });
}

/// A source whose every attempt takes a while (an open/claim, a backoff): counts how often the engine starts one.
struct SlowSource(Arc<Mutex<u32>>);
impl DeviceSource for SlowSource {
    type Session = FakeSession;
    async fn next(&mut self) -> SourceEvent<FakeSession> {
        *self.0.lock().unwrap() += 1;
        tokio::time::sleep(Duration::from_secs(1)).await;
        SourceEvent::InUse("AndroidTether (pid 526)".into())
    }
}

#[tokio::test(start_paused = true)]
async fn ticks_never_cancel_or_restart_a_pending_source_attempt() {
    // live 2026-12-12: the 50 ms tick dropped `next()` and started a new open/claim each time: 20 attempts a second
    let calls = Arc::new(Mutex::new(0u32));
    let (_hin_tx, hin_rx) = mpsc::unbounded_channel();
    let (rep_tx, mut rep_rx) = mpsc::channel(64);
    let (_sd_tx, sd_rx) = watch::channel(false);
    let cfg = LinkConfig { host_mac: HOST_MAC, hold_grace: Duration::from_secs(30), verify_timeout: Duration::from_millis(500) };
    let engine = Engine::new(cfg, SlowSource(Arc::clone(&calls)), FakeHostRx(hin_rx), FakeHostTx::default(), rep_tx);
    tokio::spawn(engine.run(sd_rx));
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    let n = *calls.lock().unwrap();
    assert!((10..=12).contains(&n), "{n} attempts in 10.5 s (each takes 1 s; the tick must not restart them)");
    // every completed attempt still reaches the engine
    let mut in_use = 0;
    while let Ok(r) = rep_rx.try_recv() {
        assert_eq!(r, LinkReport::InUse { by: "AndroidTether (pid 526)".into() });
        in_use += 1;
    }
    assert!(in_use >= 10, "{in_use}");
}

/// Not a pass/fail speed gate (CI machines vary): proves the RNDIS framing path is not the bottleneck by printing
/// its throughput, and fails only if it is absurdly slow (< 1 Gbit/s in release, < 50 Mbit/s in debug).
#[test]
fn rndis_framing_throughput_is_far_above_any_cell_link() {
    let frames: Vec<Vec<u8>> = (0..10).map(|i| vec![i as u8; 1514]).collect();
    let iters = 20_000;
    let t = std::time::Instant::now();
    let mut bytes = 0usize;
    for _ in 0..iters {
        for transfer in super::aggregate(&frames, 15800, 10) {
            for p in crate::phone_link::rndis::packets(&transfer) {
                bytes += p.map(|f| f.len()).unwrap_or(0);
            }
        }
    }
    let secs = t.elapsed().as_secs_f64();
    let gbps = bytes as f64 * 8.0 / secs / 1e9;
    eprintln!("RNDIS aggregate+parse: {:.2} Gbit/s ({} frames in {:.3} s)", gbps, iters * 10, secs);
    let floor = if cfg!(debug_assertions) { 0.05 } else { 1.0 };
    assert!(gbps > floor, "{gbps} Gbit/s");
}

/// What the Mac knows from the reports: its address and gateway, and the gateway's hardware address in its ARP cache.
#[derive(Default)]
struct MacSide {
    net: Option<(Ipv4Addr, Ipv4Addr)>,
    cached: Option<Mac>,
    holding: bool,
}
impl MacSide {
    fn take(&mut self, h: &mut Harness, what: &str) {
        while let Ok(r) = h.reports.try_recv() {
            match r {
                LinkReport::Up { addr, gateway, .. } => {
                    if self.net.is_none_or(|(_, g)| g != gateway) {
                        self.cached = Some(lock(&h.phone).gw_mac); // the Mac asks for a new gateway itself
                    }
                    self.net = Some((addr, gateway));
                    self.holding = false;
                }
                LinkReport::GatewayMac { mac, .. } => {
                    self.cached = Some(mac);
                }
                LinkReport::Holding => {
                    assert!(self.net.is_some() && !self.holding, "{what}: held twice or without an address");
                    self.holding = true;
                }
                LinkReport::Down => {
                    assert!(self.net.is_some(), "{what}: down without an address");
                    *self = Self::default();
                }
                _ => {}
            }
        }
    }
}

/// Phones on bad cables: answers lost or doubled, USB dropping at any moment, a new hardware address or a new network
/// afterwards, a phone that takes no data or gives no address for a while, noise on the wire. Once the phone behaves,
/// the link must be up and carry data within 40 s, without anybody touching it.
async fn bad_cables(lane: u64) {
    let seeds = std::env::var("CABLE_SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(20u64);
    for run in (0..seeds).map(|n| n * 2 + lane) {
        let mut h = start();
        let mut seed = 1000 + run;
        lock(&h.phone).seed = run;
        let mut plug: Option<Plug> = None;
        let mut mac = MacSide::default();
        for step in 0..80 {
            let what = format!("run {run}, step {step}");
            // the USB source finds a phone again that the engine gave up
            if plug.as_ref().is_some_and(|p| p.to_host.as_ref().is_none_or(|t| t.is_closed())) {
                plug = Some(h.attach());
            }
            let n = mix(&mut seed);
            match n % 12 {
                0..=2 => match plug.as_mut() {
                    None => plug = Some(h.attach()),
                    Some(p) => {
                        p.unplug();
                        plug = None;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let mut net = lock(&h.phone);
                        net.gw_mac[5] = (n >> 8) as u8;
                        if (n >> 16).is_multiple_of(4) {
                            net.gw = Ipv4Addr::new(10, 136, (n >> 24) as u8, 61);
                        }
                    }
                },
                3 => lock(&h.phone).bad_per_mille = (n >> 8) % 500,
                4 => lock(&h.phone).takes_no_data = (n >> 8).is_multiple_of(3),
                5 => lock(&h.phone).answer_dhcp = !(n >> 8).is_multiple_of(3),
                6 => lock(&h.phone).answer_arp = !(n >> 8).is_multiple_of(3),
                7 => {
                    if let Some(t) = plug.as_ref().and_then(|p| p.to_host.as_ref()) {
                        let _ = t.send((0..n % 300).map(|i| (n >> (i % 57)) as u8).collect());
                    }
                }
                8 => drop(h.host_in.send(vec![vec![0xAA; 60 + (n >> 8) as usize % 1400]; 1 + (n >> 20) as usize % 30])),
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis([0, 20, 300, 2_000, 9_000, 45_000][(n >> 32) as usize % 6])).await;
            mac.take(&mut h, &what);
        }
        // from now on a phone that behaves
        {
            let mut n = lock(&h.phone);
            (n.bad_per_mille, n.takes_no_data, n.answer_dhcp, n.answer_arp) = (0, false, true, true);
        }
        for _ in 0..400 {
            if plug.as_ref().is_none_or(|p| p.to_host.as_ref().is_none_or(|t| t.is_closed())) {
                plug = Some(h.attach());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        mac.take(&mut h, "end");
        let (gw, gw_mac) = {
            let n = lock(&h.phone);
            (n.gw, n.gw_mac)
        };
        assert_eq!(mac.net.map(|(_, g)| g), Some(gw), "run {run}: not on the phone's network; phone: {:?}", h.dhcp_log().iter().rev().take(6).collect::<Vec<_>>());
        assert!(!mac.holding, "run {run}: still held");
        assert_eq!(mac.cached, Some(gw_mac), "run {run}: the Mac sends to an old hardware address");
        let mark = vec![0x5A; 77];
        h.host_in.send(vec![mark.clone()]).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(lock(&h.phone).host_frames.contains(&mark), "run {run}: nothing reaches the phone");
        let mut t = Vec::new();
        rndis::push_packet(&mut t, &[0xA5; 78], 16384).unwrap();
        plug.as_ref().unwrap().inject_raw(t);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(h.host_out.0.lock().unwrap().iter().any(|f| f == &[0xA5; 78]), "run {run}: nothing reaches the Mac");
    }
}

#[tokio::test(start_paused = true)]
async fn any_bad_cable_heals_by_itself_even() {
    bad_cables(0).await;
}

#[tokio::test(start_paused = true)]
async fn any_bad_cable_heals_by_itself_odd() {
    bad_cables(1).await;
}

/// While the pause runs nobody looks at USB, so a phone that was just replugged waits for its end.
#[test]
fn the_pause_after_a_stuck_phone_stays_short() {
    assert_eq!([0, 1, 2].map(stuck_pause), [Duration::ZERO; 3]);
    for n in 3..50 {
        assert!((Duration::from_secs(1)..=Duration::from_secs(5)).contains(&stuck_pause(n)), "{n}: {:?}", stuck_pause(n));
    }
}

/// The owner of the engine is gone without having said "stop": the engine ends and lets go of the phone.
#[tokio::test(start_paused = true)]
async fn the_engine_ends_with_its_owner() {
    for plugged in [false, true] {
        let mut h = start();
        let plug = plugged.then(|| h.attach());
        if plugged {
            h.report().await; // Up
        }
        let Harness { mut reports, _shutdown, src, .. } = h;
        drop(_shutdown);
        let ended = tokio::time::timeout(Duration::from_secs(5), async { while reports.recv().await.is_some() {} }).await;
        assert!(ended.is_ok() && src.is_closed(), "still running (plugged: {plugged})");
        assert!(plug.is_none_or(|p| p.to_host.unwrap().is_closed()), "phone still held");
    }
}
