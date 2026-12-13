//! Phone link on Linux (PLAN.md §2.4): the kernel's own RNDIS driver (`rndis_host`) creates the interface and the
//! system's network manager addresses it. Lanloom only finds the interface of the chosen phone by USB serial
//! (sysfs, nothing is opened) and reports interface + address + gateway (O-R6). A USB blink is held for
//! `hold_grace`, like on macOS.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use platform::{PhoneLinkHandle, PhoneLinkSpec, PhoneLinkState, PlatformFd};
use tokio::sync::watch;

use crate::cmd::{self, Runner, UPLINK_METRIC};
use crate::sysfs::{self, Sys};

/// What one look at the system shows for the chosen phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// No USB device with the serial.
    Gone,
    /// The phone is there without a tethering interface.
    TetheringOff,
    /// The interface exists but has no address or gateway (yet).
    NoAddress { ifname: String },
    Ready { ifname: String, addr: Ipv4Addr, prefix: u8, gateway: Ipv4Addr, dns: Vec<Ipv4Addr> },
}

/// Turns successive observations into link states (pure; the clock is a parameter).
pub struct Tracker {
    hold_grace: Duration,
    last_up: Option<(String, Ipv4Addr, u8, Ipv4Addr)>,
    lost_at: Option<(Instant, u64)>,
}

impl Tracker {
    pub fn new(hold_grace: Duration) -> Self {
        Self { hold_grace, last_up: None, lost_at: None }
    }

    pub fn step(&mut self, seen: Seen, now: Instant, unix_ms: u64) -> PhoneLinkState {
        if let Seen::Ready { ifname, addr, prefix, gateway, dns } = seen {
            let key = (ifname.clone(), addr, prefix, gateway);
            let readdressed = self.last_up.as_ref().is_some_and(|k| *k != key);
            self.last_up = Some(key);
            self.lost_at = None;
            return PhoneLinkState::Up { ifname, addr, prefix, gateway, dns, readdressed };
        }
        // Not usable right now. Hold what we had through a blink; a fresh link gets the same grace to be addressed.
        let (since, since_ms) = *self.lost_at.get_or_insert((now, unix_ms));
        if now.saturating_duration_since(since) < self.hold_grace {
            let ifname = match (&self.last_up, &seen) {
                (Some(k), _) => Some(k.0.clone()),
                (None, Seen::NoAddress { ifname }) => Some(ifname.clone()),
                _ => None,
            };
            if let Some(ifname) = ifname {
                return PhoneLinkState::Holding { ifname, since_unix_ms: since_ms };
            }
        }
        self.last_up = None;
        match seen {
            Seen::Gone => {
                self.lost_at = None;
                PhoneLinkState::Absent
            }
            Seen::TetheringOff => {
                self.lost_at = None;
                PhoneLinkState::TetheringOff
            }
            // An interface that never gets an address is as good as tethering being off (the clock keeps running).
            _ => PhoneLinkState::TetheringOff,
        }
    }
}

/// Look once (read-only).
pub fn observe(sys: &Sys, runner: &dyn Runner, serial: &str, dns_cache: &mut Option<((String, Ipv4Addr), Vec<Ipv4Addr>)>) -> Seen {
    let Some(dev) = sys.usb_devices().into_iter().find(|d| d.serial == serial) else { return Seen::Gone };
    let Some(ifname) = dev.ifname.filter(|_| dev.tethering) else { return Seen::TetheringOff };
    if !cmd::valid_ifname(&ifname) {
        return Seen::TetheringOff;
    }
    let addrs = cmd::run(runner, &["ip", "-4", "-o", "addr", "show", "dev", &ifname], None)
        .map(|o| sysfs::parse_ip_addrs(&o.stdout))
        .unwrap_or_default();
    let Some((_, addr, prefix)) = addrs.into_iter().next() else { return Seen::NoAddress { ifname } };
    // The gateway the network manager learnt from the phone's DHCP (our own route repeats it: use it last).
    let ours: u32 = UPLINK_METRIC.parse().unwrap_or(0);
    let mut routes: Vec<_> = sys.default_routes().into_iter().filter(|r| r.ifname == ifname).collect();
    routes.sort_by_key(|r| (r.metric == ours, r.metric));
    let Some(gateway) = routes.first().map(|r| r.gateway) else { return Seen::NoAddress { ifname } };
    let key = (ifname.clone(), addr);
    let dns = match dns_cache {
        Some((k, v)) if *k == key => v.clone(),
        _ => {
            let mut v = cmd::run(runner, &["resolvectl", "dns", &ifname], None)
                .ok()
                .filter(cmd::Output::ok)
                .map(|o| sysfs::parse_resolvectl_dns(&o.stdout))
                .unwrap_or_default();
            if v.is_empty() {
                v.push(gateway); // Android's tethering answers DNS on the gateway address
            }
            *dns_cache = Some((key, v.clone()));
            v
        }
    };
    Seen::Ready { ifname, addr, prefix, gateway, dns }
}

pub struct InboxLink {
    ifname: String,
    rx: watch::Receiver<PhoneLinkState>,
    task: tokio::task::JoinHandle<()>,
}

impl InboxLink {
    /// Start watching `spec.usb_serial`, whose tethering interface is `ifname` now. If the phone later comes back
    /// under another interface name the watcher ends, and the supervisor opens a fresh link.
    pub fn start(sys: Sys, runner: Arc<dyn Runner>, spec: &PhoneLinkSpec, ifname: String, poll: Duration) -> Self {
        let mut cache = None;
        let mut tracker = Tracker::new(spec.hold_grace);
        let first = tracker.step(observe(&sys, &*runner, &spec.usb_serial, &mut cache), Instant::now(), unix_ms());
        let (tx, rx) = watch::channel(first);
        let (serial, name) = (spec.usb_serial.clone(), ifname.clone());
        let task = tokio::spawn(async move {
            let mut warned = false;
            loop {
                tokio::time::sleep(poll).await;
                let seen = observe(&sys, &*runner, &serial, &mut cache);
                match &seen {
                    Seen::Ready { ifname, .. } | Seen::NoAddress { ifname } if *ifname != name => {
                        tracing::info!("phone {serial} is now on {ifname} (was {name}): reopening the link");
                        return; // every sender gone = "link ended" for the supervisor
                    }
                    _ => {}
                }
                let waiting = matches!(seen, Seen::NoAddress { .. });
                let st = tracker.step(seen, Instant::now(), unix_ms());
                if waiting && st == PhoneLinkState::TetheringOff && !std::mem::replace(&mut warned, true) {
                    tracing::warn!(
                        "{name} has no address or default route: is NetworkManager (or systemd-networkd) set to use DHCP on it?"
                    );
                } else if matches!(st, PhoneLinkState::Up { .. }) {
                    warned = false;
                }
                tx.send_if_modified(|cur| {
                    // `readdressed` is a one-off marker, not a state of its own
                    let same = match (&*cur, &st) {
                        (
                            PhoneLinkState::Up { ifname: a, addr: b, prefix: c, gateway: d, dns: e, .. },
                            PhoneLinkState::Up { ifname: a2, addr: b2, prefix: c2, gateway: d2, dns: e2, .. },
                        ) => a == a2 && b == b2 && c == c2 && d == d2 && e == e2,
                        (x, y) => x == y,
                    };
                    if !same {
                        *cur = st.clone();
                    }
                    !same
                });
                if tx.is_closed() {
                    return;
                }
            }
        });
        Self { ifname, rx, task }
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for InboxLink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl PhoneLinkHandle for InboxLink {
    fn ifname(&self) -> &str {
        &self.ifname
    }
    fn state(&self) -> watch::Receiver<PhoneLinkState> {
        self.rx.clone()
    }
    /// The kernel driver moves the packets: there is nothing for the data plane to run.
    fn transferable_fds(&self) -> std::io::Result<Vec<PlatformFd>> {
        Ok(Vec::new())
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::RecordingRunner;
    use crate::sysfs::testtree::Tree;

    const SERIAL: &str = "00209657B001161";
    const IF: &str = "enp0s20f0u4";

    fn ready(addr: [u8; 4]) -> Seen {
        Seen::Ready { ifname: IF.into(), addr: addr.into(), prefix: 24, gateway: Ipv4Addr::new(10, 1, 1, 1), dns: vec![] }
    }

    #[test]
    fn blink_is_held_then_given_up() {
        let mut t = Tracker::new(Duration::from_secs(30));
        let t0 = Instant::now();
        assert_eq!(t.step(Seen::Gone, t0, 1), PhoneLinkState::Absent);
        assert!(matches!(t.step(ready([10, 1, 1, 5]), t0, 2), PhoneLinkState::Up { readdressed: false, .. }));
        // USB gone: interface and address are kept for the grace period
        let held = t.step(Seen::Gone, t0 + Duration::from_secs(1), 1000);
        assert_eq!(held, PhoneLinkState::Holding { ifname: IF.into(), since_unix_ms: 1000 });
        assert_eq!(t.step(Seen::TetheringOff, t0 + Duration::from_secs(20), 20_000), held, "the hold started once");
        // back with the same address: up, not readdressed
        assert!(matches!(t.step(ready([10, 1, 1, 5]), t0 + Duration::from_secs(21), 0), PhoneLinkState::Up { readdressed: false, .. }));
        // gone for longer than the grace
        t.step(Seen::Gone, t0 + Duration::from_secs(30), 0);
        assert_eq!(t.step(Seen::Gone, t0 + Duration::from_secs(61), 0), PhoneLinkState::Absent);
        assert_eq!(t.step(Seen::TetheringOff, t0 + Duration::from_secs(62), 0), PhoneLinkState::TetheringOff);
    }

    #[test]
    fn a_new_address_is_marked_readdressed() {
        let mut t = Tracker::new(Duration::from_secs(30));
        let t0 = Instant::now();
        t.step(ready([10, 1, 1, 5]), t0, 0);
        t.step(Seen::Gone, t0, 0);
        assert!(matches!(t.step(ready([10, 9, 9, 5]), t0, 0), PhoneLinkState::Up { readdressed: true, .. }));
        assert!(matches!(t.step(ready([10, 9, 9, 5]), t0, 0), PhoneLinkState::Up { readdressed: false, .. }));
    }

    #[test]
    fn an_interface_that_never_gets_an_address_is_not_held_forever() {
        let mut t = Tracker::new(Duration::from_secs(30));
        let t0 = Instant::now();
        let na = || Seen::NoAddress { ifname: IF.into() };
        assert!(matches!(t.step(na(), t0, 5), PhoneLinkState::Holding { since_unix_ms: 5, .. }), "waiting for DHCP");
        assert_eq!(t.step(na(), t0 + Duration::from_secs(31), 0), PhoneLinkState::TetheringOff);
        assert_eq!(t.step(na(), t0 + Duration::from_secs(90), 0), PhoneLinkState::TetheringOff);
    }

    #[test]
    fn observes_address_gateway_and_dns() {
        let t = Tree::new();
        let r = RecordingRunner::default();
        let mut cache = None;
        assert_eq!(observe(&t.sys(), &r, SERIAL, &mut cache), Seen::Gone);
        t.phone(SERIAL, false, IF);
        assert_eq!(observe(&t.sys(), &r, SERIAL, &mut cache), Seen::TetheringOff);
        t.phone(SERIAL, true, IF);
        assert_eq!(observe(&t.sys(), &r, SERIAL, &mut cache), Seen::NoAddress { ifname: IF.into() });
        r.reply("ip -4 -o addr show dev enp0s20f0u4", "12: enp0s20f0u4    inet 10.114.54.166/24 brd 10.114.54.255 scope global\n");
        assert_eq!(observe(&t.sys(), &r, SERIAL, &mut cache), Seen::NoAddress { ifname: IF.into() }, "no gateway yet");
        // our own route (metric 20) repeats the gateway; the network manager's is the source
        t.routes(&[(IF, "10.114.54.1", 20), (IF, "10.114.54.200", 100), ("wlo1", "192.168.1.1", 600)]);
        r.reply("resolvectl dns enp0s20f0u4", "Link 12 (enp0s20f0u4): 10.114.54.200 2409:40f2::48\n");
        let want = Seen::Ready {
            ifname: IF.into(),
            addr: Ipv4Addr::new(10, 114, 54, 166),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 114, 54, 200),
            dns: vec![Ipv4Addr::new(10, 114, 54, 200)],
        };
        assert_eq!(observe(&t.sys(), &r, SERIAL, &mut cache), want);
        r.clear();
        assert_eq!(observe(&t.sys(), &r, SERIAL, &mut cache), want);
        assert!(!r.lines().iter().any(|l| l.starts_with("resolvectl")), "DNS is asked once per address");
        assert_eq!(observe(&t.sys(), &r, "OTHER", &mut cache), Seen::Gone, "only the chosen serial");
    }

    #[test]
    fn without_resolved_the_gateway_answers_dns() {
        let t = Tree::new();
        let r = RecordingRunner::default();
        t.phone(SERIAL, true, IF);
        t.routes(&[(IF, "10.114.54.200", 100)]);
        r.reply("ip -4 -o addr show dev enp0s20f0u4", "12: enp0s20f0u4    inet 10.114.54.166/24 scope global\n");
        r.fail("resolvectl", 1);
        let Seen::Ready { dns, .. } = observe(&t.sys(), &r, SERIAL, &mut None) else { panic!("not ready") };
        assert_eq!(dns, vec![Ipv4Addr::new(10, 114, 54, 200)]);
    }
}
