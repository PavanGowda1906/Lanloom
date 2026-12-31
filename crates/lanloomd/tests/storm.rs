//! Storm simulation: the real broker loop (`Core::run`) in a simulated house, on simulated time. Mains, router, phones,
//! battery, lid, Internet Sharing and the user do random things; backend calls are slow, fail, or work and report a
//! failure; the broker crashes in the middle of a pass. Rules that must hold are checked every simulated second, and
//! after every storm the house is brought back to normal and must pass the drills: ready, a power cut, false alarms,
//! Routing by hand.
//!
//! STORM_SEEDS=n (storms per lane, default 3), STORM_FROM=n (first seed), STORM_TRACE=1 (print the event log).
//! Replay storm N alone: STORM_FROM=N STORM_SEEDS=1 STORM_TRACE=1 cargo test -p lanloomd --test storm storms_lane_0 -- --nocapture
//! (Nearly always the same storm again; which of two things in the same instant comes first is not seeded. Try a few times.)
//! What this cannot show: how the real Internet Sharing, USB and Wi-Fi of a Mac behave.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backend_fake::FakeBackend;
use lanloomd::core::{Core, CoreMsg};
use platform::{EnginePlacement, PhoneLinkState, PlatformEvent, PowerEvent, SleepAckToken, UsbPhone, WifiUplink};
use router_core::backup::BackupView;
use router_core::config::{Config, UplinkSource};
use router_core::faults::{Fault, RouterState};
use router_core::ipc::{RepairKind, Request, Response, Status};
use router_core::lid::PowerFacts;
use router_core::settings::Settings;
use router_core::supervisor::{DataPlane, DpOutcome, LinkFds};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const CUTOFF: f64 = 20.0;
const ME: u64 = 1;

type Check = Result<(), String>;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn range(&mut self, from: u64, to: u64) -> u64 {
        from + self.next() % (to - from + 1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// The data-plane process: DNS binds only while the hotspot's address exists.
#[derive(Default)]
struct DpState {
    running: bool,
    dns: bool,
    starts: usize,
}
struct StormDp {
    s: Arc<Mutex<DpState>>,
    b: FakeBackend,
    dns_wanted: bool,
    engine: bool,
}
impl DataPlane for StormDp {
    fn ensure(&mut self, _fds: &mut LinkFds<'_>) -> DpOutcome {
        let bridge = !self.b.lock().knobs.no_bridge;
        let mut s = self.s.lock().unwrap();
        let (run, dns) = (self.engine || (self.dns_wanted && bridge), self.dns_wanted && bridge);
        if (s.running, s.dns) != (run, dns) && !(s.running && s.dns && self.dns_wanted) {
            *s = DpState { running: run, dns, starts: s.starts + usize::from(run) };
        }
        let error = (self.dns_wanted && !s.dns).then(|| "bind DNS on 192.168.2.1: no such address".to_owned());
        DpOutcome { running: s.running, dns_port: s.dns.then_some(53), error }
    }
    fn stop(&mut self) {
        let mut s = self.s.lock().unwrap();
        (s.running, s.dns) = (false, false);
    }
    fn alive(&mut self) -> bool {
        self.s.lock().unwrap().running
    }
    fn set_dns_wanted(&mut self, on: bool) {
        self.dns_wanted = on;
    }
}

#[derive(Default)]
struct Phone {
    plugged: bool,
    tethering: bool,
    in_use: bool,
    /// Gone from USB until then (a loose cable).
    blink_until: u64,
}

struct Running {
    task: tokio::task::JoinHandle<()>,
    tx: mpsc::Sender<CoreMsg>,
    events: mpsc::Sender<PlatformEvent>,
    status: broadcast::Receiver<Status>,
    stop: watch::Sender<bool>,
}

struct World {
    rng: Rng,
    trace: bool,
    traced: usize,
    dir: std::path::PathBuf,
    b: FakeBackend,
    dp: Arc<Mutex<DpState>>,
    power: Arc<Mutex<PowerFacts>>,
    placement: EnginePlacement,
    broker: Option<Running>,
    st: Option<Status>,

    // ---- the house (seconds of `now`, sleep included)
    now: u64,
    mains: bool,
    charger: bool,
    router_on: bool,
    router_up_at: Option<u64>,
    auto_join: bool,
    joined_at: Option<u64>,
    /// The wired port (en11) goes to the router, not to a PC.
    cable: bool,
    /// The router was seen behind the port while the settings had it as one of the hotspot's: it may not be joined until
    /// the user sets it anew.
    port_out: bool,
    /// How often that happened, and seconds the hotspot ran on the cable (else the rules about it show nothing).
    ports_out: u32,
    on_cable: u64,
    /// Without a phone or cable to share since (a held USB blink counts as without for `not_up`, not for `gone`).
    not_up_since: Option<u64>,
    gone_since: Option<u64>,
    /// `Status::waiting_for_source` and the hotspot, a second ago; how often the hotspot stopped for it.
    was_waiting: (bool, bool),
    stops: u32,
    /// On power, as the broker could know it when it decided what this second's status shows.
    had_power: bool,
    lid_moved_at: u64,
    /// Wi-Fi client away since.
    wifi_gone_since: Option<u64>,
    battery: f64,
    lid_closed: bool,
    hot: bool,
    phones: [Phone; 2],
    /// The open phone link: (number of opens seen, came up at, lost at, up).
    link: (usize, Option<u64>, Option<u64>, bool),
    bridge_at: Option<u64>,
    /// The hotspot's own bridge while it is up, and those of a virtual machine program (VMware takes three when it starts).
    /// Everyone gets the lowest free name, so the hotspot's changes from one start to the next.
    bridge: Option<String>,
    vm: Vec<String>,
    /// The last interface number macOS gave out.
    numbers: u32,
    /// Hotspot starts beside a virtual machine (else the rules about it show nothing).
    beside_vm: u32,
    /// Internet Sharing does not come up by itself; this many restarts help.
    stuck: u32,
    kicks_seen: usize,
    lid_secs: u64,
    idle_secs: u64,
    acks: isize,
    /// Of 100 events macOS should send, so many never come.
    lost_events: u64,

    // ---- what the user chose
    enabled: bool,
    stopped: bool,
    set: Settings,
    /// Switched off by the user during a cut: stays off until the power is back.
    dismissed: bool,
    app_open: bool,

    // ---- bookkeeping
    calm_from: u64,
    since: HashMap<&'static str, u64>,
    log: VecDeque<String>,
    was: (bool, bool, bool, bool, bool),
    was_view: BackupView,
    sleeps: u32,
    slept_while_sharing: u32,
    calls_at: VecDeque<(u64, usize)>,
    busiest: usize,
}

impl World {
    async fn new(seed: u64) -> Self {
        let dir = std::env::temp_dir().join(format!("lanloom-storm-{}-{seed}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("enabled"), "0").unwrap();
        let mut rng = Rng(seed);
        let placement = if rng.chance(70) { EnginePlacement::Broker } else { EnginePlacement::Dataplane };
        let mut cfg = Config::default();
        cfg.power.power_cut_backup = true;
        let mut w = Self {
            trace: std::env::var("STORM_TRACE").is_ok(),
            traced: 0,
            dir,
            b: FakeBackend::new(),
            dp: Arc::default(),
            power: Arc::default(),
            placement,
            broker: None,
            st: None,
            now: 0,
            mains: true,
            charger: true,
            router_on: true,
            router_up_at: Some(0),
            auto_join: true,
            joined_at: Some(0),
            cable: rng.chance(30),
            port_out: false,
            ports_out: 0,
            on_cable: 0,
            not_up_since: None,
            gone_since: None,
            was_waiting: (false, false),
            stops: 0,
            had_power: true,
            lid_moved_at: 0,
            wifi_gone_since: None,
            battery: 80.0,
            lid_closed: rng.chance(50),
            hot: false,
            phones: [Phone { plugged: true, tethering: true, ..Phone::default() }, Phone::default()],
            link: (0, None, None, false),
            bridge_at: None,
            bridge: None,
            vm: Vec::new(),
            numbers: 20,
            beside_vm: 0,
            stuck: 0,
            kicks_seen: 0,
            lid_secs: 0,
            idle_secs: 0,
            acks: 0,
            lost_events: 0,
            enabled: false,
            stopped: false,
            set: Settings::from_config(&cfg, 0),
            dismissed: false,
            app_open: true,
            calm_from: 0,
            since: HashMap::new(),
            log: VecDeque::new(),
            was: (true, false, false, true, false),
            was_view: BackupView::Off,
            sleeps: 0,
            slept_while_sharing: 0,
            calls_at: VecDeque::new(),
            busiest: 0,
            rng,
        };
        w.b.lock().trouble.seed = seed;
        w.b.lock().knobs.internet = Some(true);
        w.b.lock().knobs.ethernet_ports = vec![platform::EthernetPort {
            ifname: "en11".into(),
            service: "USB LAN".into(),
            hardware: "USB 10/100 LAN".into(),
            present: true,
            ipv4: None,
            shared: false,
        }];
        w.set.save(&w.dir.join("settings.json")).unwrap();
        if w.rng.chance(40) {
            w.virtual_machine();
        }
        w.new_number("en0");
        w.new_number("en11");
        w.physics();
        w.start_broker().await;
        w
    }

    fn note(&mut self, what: impl Into<String>) {
        let line = format!("{:>3}:{:02}:{:02} {}", self.now / 3600, self.now / 60 % 60, self.now % 60, what.into());
        if self.trace {
            eprintln!("{line}");
        }
        self.log.push_back(line);
        if self.log.len() > 60 {
            self.log.pop_front();
        }
    }

    // ---------------------------------------------------------------- the broker

    async fn start_broker(&mut self) {
        let mut cfg = Config::default();
        cfg.ipc.state_dir = self.dir.to_string_lossy().into();
        cfg.ipc.bootpd_leases = self.dir.join("dhcpd_leases").to_string_lossy().into();
        cfg.phone.engine_placement = self.placement;
        let (etx, status) = broadcast::channel(256);
        let (tx, rx) = mpsc::channel(64);
        let (events, prx) = mpsc::channel(64);
        let (stop, sd) = watch::channel(false);
        *self.dp.lock().unwrap() = DpState::default();
        let dp = StormDp { s: Arc::clone(&self.dp), b: self.b.clone(), dns_wanted: true, engine: self.placement == EnginePlacement::Dataplane };
        let power = Arc::clone(&self.power);
        let core = Core::new(Arc::new(self.b.clone()), dp, cfg, Box::new(move || *power.lock().unwrap()), etx);
        self.broker = Some(Running { task: tokio::spawn(core.run(rx, prx, sd)), tx, events, status, stop });
        if self.app_open {
            // the app reconnects by itself
            self.ask(Request::AcquireLease).await;
            self.stopped = false;
        }
        self.calm_from = self.now + 90;
    }

    /// Killed, wherever it was. What belongs to the process goes with it.
    async fn crash(&mut self, away: u64) -> Check {
        self.note(format!("broker crashes, back in {away} s"));
        if let Some(r) = self.broker.take() {
            r.task.abort();
            let _ = r.task.await;
        }
        *self.dp.lock().unwrap() = DpState::default();
        {
            let mut s = self.b.lock();
            s.awake.clear();
            s.phone_open = false;
        }
        let mark = self.dir.join("backup_active");
        for _ in 0..away {
            self.step().await?;
        }
        if away >= 600
            && let Ok(f) = std::fs::File::options().write(true).open(mark)
        {
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(away)).unwrap();
        }
        self.start_broker().await;
        Ok(())
    }

    /// Ask the broker something; the house waits meanwhile.
    async fn ask(&mut self, req: Request) -> Option<Response> {
        let tx = self.broker.as_ref()?.tx.clone();
        let from = tokio::time::Instant::now();
        let (reply, answer) = oneshot::channel();
        let r = tokio::time::timeout(Duration::from_secs(600), async {
            tx.send(CoreMsg::Request { conn: ME, req, reply }).await.ok()?;
            answer.await.ok()
        })
        .await;
        self.now += from.elapsed().as_secs();
        r.unwrap_or(None)
    }

    async fn user(&mut self, req: Request) -> Check {
        self.note(format!("user: {req:?}"));
        let cut = matches!(self.view(), BackupView::Sharing | BackupView::WaitingForPhone);
        match &req {
            Request::SetEnabled { enabled } => {
                self.enabled = *enabled;
                self.dismissed |= cut && !*enabled && !self.on_ac();
            }
            Request::ReleaseLease => {
                (self.stopped, self.app_open) = (true, false);
                self.dismissed |= cut && !self.on_ac();
            }
            Request::AcquireLease => (self.stopped, self.app_open) = (false, true),
            Request::SetSettings { settings } => {
                if settings.wired_ports != self.set.wired_ports {
                    self.port_out = false;
                }
                self.set = settings.clone();
            }
            _ => {}
        }
        self.calm_from = self.calm_from.max(self.now + 5);
        if self.broker.is_none() {
            return Ok(()); // (the app cannot reach it; the model above only asks while it runs)
        }
        match self.ask(req.clone()).await {
            None => Err(format!("no answer to {req:?} within 10 minutes")),
            Some(Response::Error { message, .. }) if message.contains("connected to a router") && self.cable => {
                if let Some(s) = self.st.as_ref().and_then(|s| s.settings.clone()) {
                    self.set = s; // nothing of it was taken over
                }
                Ok(())
            }
            Some(Response::Error { code, message }) if !self.troubled() => Err(format!("{req:?} refused: {code:?} {message}")),
            Some(_) => Ok(()),
        }
    }

    fn event(&mut self, e: PlatformEvent) {
        if self.rng.chance(self.lost_events) {
            return;
        }
        if let Some(r) = &self.broker {
            let _ = r.events.try_send(e);
        }
    }

    fn view(&self) -> BackupView {
        self.st.as_ref().map(|s| s.backup).unwrap_or_default()
    }

    // ---------------------------------------------------------------- the house

    fn on_ac(&self) -> bool {
        self.mains && self.charger
    }

    fn troubled(&self) -> bool {
        let t = &self.b.lock().trouble;
        t.fail_per_mille > 0 || t.slow_ms > 0
    }

    fn sharing_switch(&self) -> bool {
        self.b.lock().knobs.sharing_ports.as_ref().is_none_or(|p| p.iter().any(|p| p.shared))
    }

    /// The router answers on the wired port.
    fn wired_router(&self) -> bool {
        self.cable && self.router_up_at.is_some_and(|t| t <= self.now)
    }

    fn wifi(&self) -> bool {
        self.joined_at.is_some_and(|t| t <= self.now)
    }

    fn free_bridge(&self) -> String {
        (100..).map(|n| format!("bridge{n}")).find(|b| self.bridge.as_ref() != Some(b) && !self.vm.contains(b)).unwrap()
    }

    /// The interface got a new number (an adapter plugged in again, a phone link opened anew).
    fn new_number(&mut self, ifname: &str) {
        self.numbers += 1;
        self.b.lock().knobs.if_index.insert(ifname.into(), self.numbers);
    }

    /// The user starts or quits a virtual machine program.
    fn virtual_machine(&mut self) {
        if self.vm.is_empty() {
            for _ in 0..3 {
                self.vm.push(self.free_bridge());
            }
        } else {
            self.vm.clear();
        }
        self.b.lock().knobs.foreign_bridges = self.vm.clone();
        self.note(format!("virtual machine bridges: {:?}", self.vm));
        self.event(PlatformEvent::LanTopologyChanged);
    }

    /// Everything that follows from the state of the house, once per second.
    fn physics(&mut self) {
        // battery (charges fast, so that a storm does not spend its time waiting for it)
        self.battery = (self.battery + if self.on_ac() { 0.05 } else { -0.004 }).clamp(1.0, 100.0);
        // the router boots when the power comes back
        if !(self.mains && self.router_on) {
            self.router_up_at = None;
        } else if self.router_up_at.is_none() {
            self.router_up_at = Some(self.now + self.rng.range(50, 150));
        }
        // Internet Sharing: comes up a while after its upstream (TetherSource) is there
        let kicks = self.b.lock().calls.iter().filter(|c| *c == "repair_lan(StartSharing)").count();
        if kicks > self.kicks_seen {
            self.kicks_seen = kicks;
            self.stuck = self.stuck.saturating_sub(1);
            self.bridge_at = None;
        }
        let switch = self.sharing_switch();
        let want = switch && self.b.lock().carrier_enabled;
        if !want {
            self.bridge_at = None;
        } else if self.bridge_at.is_none() {
            self.bridge_at = Some(self.now + self.rng.range(6, 18));
        }
        let up = want && self.stuck == 0 && self.bridge_at.is_some_and(|t| t <= self.now);
        if !up && self.bridge.take().is_some() {
            self.b.lock().bridged.clear(); // macOS removes the bridge, and with it its members
        } else if up && self.bridge.is_none() {
            self.bridge = Some(self.free_bridge());
            self.beside_vm += u32::from(!self.vm.is_empty());
        }
        self.b.lock().knobs.lan_bridges = Some(self.bridge.iter().map(|b| (b.clone(), Ipv4Addr::new(192, 168, 2, 1), 24)).collect());
        // the Wi-Fi as a client: the hotspot needs the radio
        if up || !self.auto_join || self.router_up_at.is_none_or(|t| t > self.now) {
            self.joined_at = None;
        } else if self.joined_at.is_none() {
            self.joined_at = Some(self.now + self.rng.range(4, 9));
        }
        let (wifi, wired_router) = (self.wifi(), self.wired_router());
        if wifi {
            self.wifi_gone_since = None;
        } else {
            self.wifi_gone_since.get_or_insert(self.now);
        }
        {
            let mut s = self.b.lock();
            s.knobs.no_bridge = !up;
            s.knobs.sharing_stalled = switch && !up;
            s.knobs.wifi = wifi.then(|| WifiUplink { ifname: "en0".into(), addr: Ipv4Addr::new(192, 168, 0, 153), prefix: 24 });
            let cable = platform::EthernetUplink { ifname: "en11".into(), addr: Ipv4Addr::new(192, 168, 0, 107), prefix: 24, shared: false };
            s.knobs.ethernet = if wired_router { vec![cable] } else { vec![] };
            let list = |i: usize, p: &Phone| UsbPhone { serial: format!("PHONE{i}"), name: format!("Phone {i}"), tethering: p.tethering };
            let on_usb = |p: &Phone| p.plugged && p.blink_until <= self.now;
            s.knobs.usb_phones = Some(self.phones.iter().enumerate().filter(|(_, p)| on_usb(p)).map(|(i, p)| list(i, p)).collect());
        }
        self.phone_link();
        *self.power.lock().unwrap() = PowerFacts {
            battery_percent: Some(self.battery as u8),
            on_ac: self.on_ac(),
            thermal_critical: self.hot,
            thermal_emergency: false,
        };
        // what macOS reports
        let now = (self.on_ac(), wifi, up, self.lid_closed, wired_router);
        let was = std::mem::replace(&mut self.was, now);
        if was.0 != now.0 {
            self.event(PlatformEvent::Power(PowerEvent::BatteryChanged { percent: self.battery as u8, on_ac: now.0 }));
        }
        if was.1 != now.1 || was.4 != now.4 {
            self.event(PlatformEvent::UpstreamConfigChanged);
        }
        if was.2 != now.2 {
            self.event(PlatformEvent::LanTopologyChanged);
        }
        if was.3 != now.3 {
            self.lid_moved_at = self.now;
            self.event(PlatformEvent::Power(PowerEvent::ClamshellChanged { closed: now.3 }));
        }
        if self.on_ac() {
            self.dismissed = false;
        }
    }

    /// The open phone link as the USB engine would report it.
    fn phone_link(&mut self) {
        let (opens, which) = {
            let s = self.b.lock();
            let opens = s.calls.iter().filter(|c| c.starts_with("open_phone_link(")).count();
            let last = s.calls.iter().rev().find_map(|c| c.strip_prefix("open_phone_link(PHONE")?.strip_suffix(')')?.parse::<usize>().ok());
            (opens, last.filter(|_| s.phone_open))
        };
        let Some(i) = which else {
            if self.link.1.is_some() || self.link.2.is_some() {
                self.link = (opens, None, None, false);
                self.b.set_phone(PhoneLinkState::Absent);
            }
            return;
        };
        if opens != self.link.0 {
            self.new_number("feth0");
            self.link = (opens, None, None, false);
            self.b.set_phone(PhoneLinkState::Absent);
        }
        let p = &self.phones[i.min(1)];
        let there = p.plugged && p.blink_until <= self.now;
        let state = if there && p.in_use {
            PhoneLinkState::InUse { by: "Other".into() }
        } else if there && p.tethering {
            let up_at = *self.link.1.get_or_insert(self.now + 1 + self.now % 3);
            if up_at > self.now {
                return;
            }
            (self.link.2, self.link.3) = (None, true);
            let net = 188 + i as u8;
            PhoneLinkState::Up {
                ifname: "feth0".into(),
                addr: Ipv4Addr::new(10, 136, net, 1),
                prefix: 24,
                gateway: Ipv4Addr::new(10, 136, net, 61),
                dns: vec![Ipv4Addr::new(10, 136, net, 61)],
                readdressed: false,
            }
        } else {
            self.link.1 = None;
            let lost = *self.link.2.get_or_insert(self.now);
            if self.link.3 && self.now - lost < self.set.hold_grace_secs {
                PhoneLinkState::Holding { ifname: "feth0".into(), since_unix_ms: lost }
            } else {
                self.link.3 = false;
                if there { PhoneLinkState::TetheringOff } else { PhoneLinkState::Absent }
            }
        };
        if state != *self.b.phone_state().borrow() {
            self.b.set_phone(state);
        }
    }

    /// The Mac sleeps: the house goes on, the broker's clock stands still.
    async fn sleep(&mut self, why: &str) -> Check {
        self.sleeps += 1;
        let allowed = !self.set.auto_lid && why == "lid closed"; // (the user wants it to sleep then)
        let useful = self.view() == BackupView::Sharing && !self.on_ac() && self.battery > CUTOFF + 1.0 && !self.hot && !allowed;
        if useful && self.sharing_switch() && self.calm() {
            self.slept_while_sharing += 1;
            return Err(format!("the Mac fell asleep ({why}) while sharing in a power cut"));
        }
        // (simulated time cannot move the wall clock: a long sleep is one the broker was not told about)
        let long = self.rng.chance(25);
        let secs = if long { self.rng.range(7500, 30000) } else { self.rng.range(5, 1800) };
        if !long && self.broker.is_some() {
            self.acks += 1;
            let (id, want) = (self.acks, format!("ack_sleep({})", self.acks));
            if let Some(r) = &self.broker {
                let _ = r.events.try_send(PlatformEvent::Power(PowerEvent::WillSleep { ack: SleepAckToken(id) }));
            }
            for s in 0.. {
                tokio::time::sleep(Duration::from_secs(1)).await;
                self.now += 1;
                if self.b.lock().calls.iter().rev().take(200).any(|c| *c == want) {
                    break;
                }
                if s > 30 {
                    if self.troubled() {
                        break; // macOS sleeps anyway
                    }
                    return Err("going to sleep was not acknowledged within 30 s".into());
                }
            }
        }
        self.note(format!("asleep ({why}) for {} min", secs / 60));
        for _ in 0..self.rng.range(0, 3) {
            self.house_event();
        }
        self.now += secs;
        self.battery = (self.battery - secs as f64 * 0.0003).max(1.0);
        self.bridge_at = None;
        if self.rng.chance(70) {
            self.lid_closed = false;
        }
        (self.lid_secs, self.idle_secs) = (0, 0);
        self.since.clear();
        self.physics();
        self.note("awake");
        self.calm_from = self.calm_from.max(self.now + 60);
        if let Some(r) = &self.broker {
            let _ = r.events.try_send(PlatformEvent::Power(PowerEvent::DidWake));
        }
        Ok(())
    }

    async fn step(&mut self) -> Check {
        tokio::time::sleep(Duration::from_secs(1)).await;
        self.now += 1;
        if self.trace {
            let new: Vec<String> = self.b.lock().calls.iter().skip(self.traced).cloned().collect();
            self.traced += new.len();
            if !new.is_empty() {
                eprintln!("{:>3}:{:02}:{:02}       {}", self.now / 3600, self.now / 60 % 60, self.now % 60, new.join(", "));
            }
        }
        self.had_power = self.power.lock().unwrap().on_ac;
        self.physics();
        if self.app_open && self.now.is_multiple_of(5) {
            self.ask(Request::Heartbeat).await;
        }
        if let Some(r) = &mut self.broker {
            loop {
                match r.status.try_recv() {
                    Ok(s) => self.st = Some(s),
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
            if r.task.is_finished() {
                return Err("the broker ended by itself (a panic?)".into());
            }
        }
        self.rules()?;
        let (lid_mode, held) = {
            let s = self.b.lock();
            (s.lid_mode, !s.awake.is_empty())
        };
        self.lid_secs = if self.lid_closed && !lid_mode { self.lid_secs + 1 } else { 0 };
        self.idle_secs = if held { 0 } else { self.idle_secs + 1 };
        if self.lid_secs >= 4 {
            self.sleep("lid closed").await?;
        } else if self.idle_secs >= 900 && !self.on_ac() {
            self.sleep("idle").await?;
        }
        Ok(())
    }

    async fn wait(&mut self, secs: u64) -> Check {
        let until = self.now + secs;
        while self.now < until {
            self.step().await?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- rules that always hold

    /// No trouble now, nor a moment ago.
    fn calm(&self) -> bool {
        self.now > self.calm_from && self.broker.is_some() && !self.troubled()
    }

    /// `bad` may not last longer than `secs` in calm conditions.
    fn never(&mut self, name: &'static str, bad: bool, secs: u64) -> Check {
        if !bad || !self.calm() {
            self.since.remove(name);
            return Ok(());
        }
        let from = *self.since.entry(name).or_insert(self.now);
        if self.now - from > secs { Err(format!("{name} (for {} s)", self.now - from)) } else { Ok(()) }
    }

    fn rules(&mut self) -> Check {
        if self.b.lock().trouble.fail_per_mille > 0 {
            self.calm_from = self.now + 100;
        }
        let (tokens, uplinks, fw, carrier, forwarding, lid_mode, n) = {
            let s = self.b.lock();
            (s.awake.len(), s.uplinks.len(), s.firewall.is_some(), s.carrier_enabled, s.forwarding, s.lid_mode, s.calls.len())
        };
        self.never("two keep-awake holds or uplinks at once", tokens > 1 || uplinks > 1, 5)?;
        let view = self.view();
        let asked = self.enabled && !self.stopped;
        let low = !self.on_ac() && self.battery <= CUTOFF;
        self.never("kept awake below the battery cutoff", low && (tokens > 0 || lid_mode), 70)?;
        let held = tokens > 0 || lid_mode;
        let waiting = view == BackupView::WaitingForPhone;
        self.never("kept awake on battery for nothing", held && !self.on_ac() && !asked && view != BackupView::Sharing && !waiting, 260)?;
        self.never("kept awake although nothing is switched on", held && !asked && !self.set.power_cut_backup, 70)?;
        self.never("an uplink without a firewall", uplinks > 0 && !fw, 5)?;
        let (joined, nat, rules_on, in_vm) = {
            let s = self.b.lock();
            let nat = s.firewall.as_ref().and_then(|f| f.nat.as_ref()).map(|n| n.ext_ifname.clone());
            let rules_on = s.firewall.as_ref().filter(|f| f.nat.is_some()).map(|f| f.lan_ifname.clone());
            (s.bridged.iter().any(|(p, _)| p == "en11"), nat, rules_on, s.bridged.iter().any(|(_, b)| self.vm.contains(b)))
        };
        self.never("a port joined to a virtual machine's network", in_vm, 5)?;
        self.never("the hotspot's rules on a virtual machine's network", rules_on.as_ref().is_some_and(|b| self.vm.contains(b)), 65)?;
        let elsewhere = self.bridge.is_some() && rules_on.is_some() && rules_on != self.bridge;
        self.never("the hotspot's rules on another bridge than its own", elsewhere, 65)?;
        let astray = {
            let s = self.b.lock();
            nat.as_ref().is_some_and(|e| !e.is_empty() && s.firewall_index != s.knobs.if_index.get(e).copied())
        };
        self.never("the hotspot's rules name an interface that is no more", astray, 65)?;
        let open = self.bridge.is_some() && (asked || view == BackupView::Sharing) && rules_on.is_none();
        self.never("the hotspot runs without any rules", open, 20)?;
        // the app shows the settings as they are: the port leaves them
        if let Some(s) = self.st.as_ref().and_then(|s| s.settings.as_ref())
            && self.set.wired_ports.len() > s.wired_ports.len()
            && self.wired_router()
        {
            self.set.wired_ports.clear();
            self.port_out = true;
            self.ports_out += 1;
        }
        self.on_cable += u64::from(nat.as_deref() == Some("en11"));
        self.never("the router's network joined to the hotspot's", joined && self.wired_router(), 70)?;
        self.never("a port to a router joined again", joined && self.port_out, 5)?;
        let phone = self.b.phone_state().borrow().clone();
        let want = match phone {
            PhoneLinkState::Up { .. } => Some("feth0"),
            PhoneLinkState::Holding { .. } => None,
            _ => self.wired_router().then_some("en11"),
        };
        let lost = asked && self.set.uplink_source == UplinkSource::Auto && want.is_some() && nat.as_deref() != want;
        self.never("the hotspot's traffic goes the wrong way", lost, 100)?;
        self.never("routing although nobody asked for it", !asked && view != BackupView::Sharing && (carrier || forwarding), 65)?;
        self.source_rules(asked, carrier, held)?;
        self.never("sharing again although the user stopped it in this power cut", self.dismissed && view == BackupView::Sharing, 3)?;
        if view == BackupView::Sharing && self.was_view != BackupView::Sharing && self.calm() {
            let gone = self.wifi_gone_since.map_or(0, |t| self.now - t);
            if !self.set.power_cut_backup || asked || self.stopped || (self.on_ac() && self.had_power) || gone < 18 {
                return Err(format!(
                    "the backup started without a power cut (setting {}, routing {asked}, stopped {}, on power {}, Wi-Fi gone {gone} s)",
                    self.set.power_cut_backup,
                    self.stopped,
                    self.on_ac()
                ));
            }
        }
        if view != self.was_view {
            self.note(format!("backup: {:?} -> {view:?}", self.was_view));
            self.was_view = view;
        }
        if self.now.is_multiple_of(20) && self.broker.is_some() {
            let on = std::fs::read_to_string(self.dir.join("enabled")).unwrap_or_default();
            if on != if self.enabled { "1" } else { "0" } {
                return Err(format!("the saved Routing switch says {on:?}, the user chose {}", self.enabled));
            }
            self.calls_at.push_back((self.now, n));
            while self.calls_at.front().is_some_and(|(t, _)| self.now - t > 600) {
                self.calls_at.pop_front();
            }
            if self.calm() {
                self.busiest = self.busiest.max(n - self.calls_at.front().map_or(n, |c| c.1));
            }
        }
        Ok(())
    }

    /// "Turn the hotspot off when there is no internet to share".
    fn source_rules(&mut self, asked: bool, carrier: bool, held: bool) -> Check {
        let follow = asked && self.set.stop_without_source && self.set.uplink_source != UplinkSource::Wifi;
        let phone = self.b.phone_state().borrow().clone();
        let cable = self.wired_router() && matches!(self.set.uplink_source, UplinkSource::Auto | UplinkSource::Ethernet);
        let up = cable || matches!(phone, PhoneLinkState::Up { .. });
        let gone = !up && !matches!(phone, PhoneLinkState::Holding { .. });
        self.not_up_since = if up { None } else { self.not_up_since.or(Some(self.now)) };
        self.gone_since = if gone { self.gone_since.or(Some(self.now)) } else { None };
        // without the setting it stays on whatever happens; with it, as long as there is something to share
        self.never("Routing is on, TetherSource is off", asked && !carrier && !(follow && !up), 100)?;
        self.never("the hotspot runs on with nothing to share", follow && gone && carrier, 135)?;
        let hotspot = !self.b.lock().knobs.no_bridge;
        let waiting = self.st.as_ref().is_some_and(|s| s.waiting_for_source);
        let was = std::mem::replace(&mut self.was_waiting, (waiting, hotspot));
        self.never("says it waits for internet, but the setting is off or nobody asked", waiting && !follow, 65)?;
        if waiting && !was.0 && was.1 {
            self.stops += 1;
            let away = self.not_up_since.map_or(0, |t| self.now - t);
            if self.calm() && away < 55 {
                return Err(format!("the hotspot stopped {away} s after its internet went"));
            }
        }
        if !waiting && was.0 && follow && self.calm() && self.gone_since.is_some_and(|t| self.now - t > 10) {
            return Err("the hotspot started with nothing to share".into());
        }
        let long = waiting && held && !self.on_ac() && self.now - self.lid_moved_at > 900;
        self.never("kept awake on battery for a phone that does not come", long, 800)
    }

    // ---------------------------------------------------------------- random events

    /// Something happens in the house (also while the Mac sleeps).
    fn house_event(&mut self) {
        let what = match self.rng.range(0, 14) {
            0 | 1 => {
                self.mains = !self.mains;
                format!("mains {}", if self.mains { "back" } else { "OUT" })
            }
            2 => {
                self.charger = !self.charger;
                format!("charger {}", if self.charger { "in" } else { "out" })
            }
            3 => {
                self.router_on = !self.router_on;
                format!("router switched {}", if self.router_on { "on" } else { "off" })
            }
            4 => {
                self.router_up_at = None;
                self.joined_at = None;
                "router restarts".into()
            }
            5 | 6 => {
                let i = usize::from(self.rng.chance(30));
                self.phones[i].plugged = !self.phones[i].plugged;
                format!("phone {i} {}", if self.phones[i].plugged { "plugged in" } else { "unplugged" })
            }
            7 => {
                let i = usize::from(self.rng.chance(30));
                self.phones[i].tethering = !self.phones[i].tethering;
                format!("phone {i} tethering {}", self.phones[i].tethering)
            }
            8 => {
                let s = self.rng.range(1, 45);
                self.phones[0].blink_until = self.now + s;
                format!("phone 0 off USB for {s} s")
            }
            9 => {
                self.phones[0].in_use = !self.phones[0].in_use;
                format!("phone 0 held by another program: {}", self.phones[0].in_use)
            }
            10 => {
                self.auto_join = !self.auto_join;
                format!("Wi-Fi Auto-Join {}", self.auto_join)
            }
            11 => {
                self.lid_closed = !self.lid_closed;
                format!("lid {}", if self.lid_closed { "closed" } else { "opened" })
            }
            13 => {
                self.cable = !self.cable;
                if self.rng.chance(50) {
                    self.new_number("en11"); // the adapter was out of the Mac as well
                }
                format!("the wired port goes to {}", if self.cable { "the router" } else { "a PC" })
            }
            12 => {
                self.hot = !self.hot;
                self.event(PlatformEvent::Power(PowerEvent::Thermal { critical: self.hot }));
                self.calm_from = self.calm_from.max(self.now + 65);
                format!("hot: {}", self.hot)
            }
            _ => {
                self.battery = self.rng.range(15, 60) as f64;
                self.calm_from = self.calm_from.max(self.now + 65);
                format!("battery {} %", self.battery)
            }
        };
        self.note(what);
    }

    async fn event_on_the_mac(&mut self) -> Check {
        match self.rng.range(0, 16) {
            0 => {
                let (fail, slow) = (self.rng.range(50, 500), self.rng.range(0, 3000));
                self.note(format!("backend trouble: {fail} of 1000 fail, up to {slow} ms each"));
                let mut s = self.b.lock();
                (s.trouble.fail_per_mille, s.trouble.slow_ms) = (fail, slow);
            }
            1 | 2 => {
                self.note("backend works again");
                let mut s = self.b.lock();
                (s.trouble.fail_per_mille, s.trouble.slow_ms) = (0, 0);
            }
            3 => {
                self.note("someone switches TetherSource off");
                self.b.lock().carrier_enabled = false;
                self.calm_from = self.calm_from.max(self.now + 5);
            }
            4 => {
                self.note("someone switches IP forwarding off");
                self.b.lock().forwarding = false;
            }
            5 => {
                self.note("someone flushes the firewall");
                self.b.lock().knobs.firewall_intact = false;
                self.event(PlatformEvent::FirewallTampered);
            }
            6 => {
                self.note("the DNS process dies");
                *self.dp.lock().unwrap() = DpState::default();
            }
            7 => {
                self.stuck = self.rng.range(1, 4) as u32;
                self.note(format!("Internet Sharing hangs, {} restarts help", self.stuck));
            }
            8 => {
                let away = if self.rng.chance(15) { self.rng.range(700, 1500) } else { self.rng.range(1, 15) };
                self.crash(away).await?;
            }
            9 => {
                let on = self.rng.chance(50);
                self.user(Request::SetEnabled { enabled: on }).await?;
            }
            10 => {
                let req = if self.app_open { Request::ReleaseLease } else { Request::AcquireLease };
                self.user(req).await?;
            }
            11 => {
                let kinds = [RepairKind::All, RepairKind::PhoneLink, RepairKind::Lan, RepairKind::Firewall];
                let action = kinds[self.rng.range(0, 3) as usize];
                self.user(Request::Repair { action }).await?;
            }
            12 | 13 => {
                let mut s = self.set.clone();
                match self.rng.range(0, 9) {
                    0 | 1 => s.power_cut_backup = !s.power_cut_backup,
                    2 => s.keep_mac_online = !s.keep_mac_online,
                    3 => s.auto_lid = !s.auto_lid,
                    4 => {
                        let all = [UplinkSource::Auto, UplinkSource::Phone, UplinkSource::Wifi, UplinkSource::Ethernet];
                        s.uplink_source = all[self.rng.range(0, 3) as usize];
                    }
                    5 | 6 if s.wired_ports.is_empty() => {
                        s.wired_ports = vec![router_core::settings::WiredPort { ifname: "en11".into(), service_name: "USB LAN".into() }]
                    }
                    5 | 6 => s.wired_ports.clear(),
                    7 | 8 => s.stop_without_source = !s.stop_without_source,
                    _ => s.dns_upstreams.reverse(),
                }
                self.user(Request::SetSettings { settings: s }).await?;
            }
            14 => {
                let on = !self.sharing_switch();
                self.note(format!("user: Internet Sharing {on}"));
                self.ask(Request::SetSharing { enabled: on, ports: if on { vec!["en0".into()] } else { vec![] } }).await;
            }
            15 => self.virtual_machine(),
            _ => {
                self.lost_events = [0, 0, 30, 100][self.rng.range(0, 3) as usize];
                self.note(format!("macOS loses {} % of its events", self.lost_events));
            }
        }
        Ok(())
    }

    async fn storm(&mut self, events: u64) -> Check {
        for _ in 0..events {
            if self.rng.chance(60) {
                self.house_event();
            } else {
                self.event_on_the_mac().await?;
            }
            let pause = match self.rng.range(0, 9) {
                0..=3 => self.rng.range(1, 10),
                4..=7 => self.rng.range(10, 90),
                _ => self.rng.range(90, 900),
            };
            self.wait(pause).await?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- drills

    fn expect(&self, ok: bool, what: &str) -> Check {
        if ok {
            return Ok(());
        }
        let s = self.b.lock();
        Err(format!(
            "{what}\n  status: {:?}, backup {:?}, faults {:?}, phone {:?}\n  Mac: TetherSource {}, forwarding {}, firewall {:?}, uplinks {:?}, holds {}, lid mode {}, bridge {}, Wi-Fi {}, DNS {}, on power {}, battery {:.0}",
            self.st.as_ref().and_then(|s| s.state.clone()),
            self.view(),
            self.st.as_ref().map(|s| s.faults.clone()),
            *self.b.phone_state().borrow(),
            s.carrier_enabled,
            s.forwarding,
            s.firewall.as_ref().map(|f| if f.nat.is_some() { "NAT" } else { "guard" }),
            s.uplinks.iter().map(|u| u.gateway).collect::<Vec<_>>(),
            s.awake.len(),
            s.lid_mode,
            !s.knobs.no_bridge,
            self.wifi(),
            self.dp.lock().unwrap().dns,
            self.on_ac(),
            self.battery,
        ))
    }

    /// Phone internet for the Mac only, nothing shared.
    fn mac_online_only(&self) -> bool {
        let s = self.b.lock();
        !s.carrier_enabled
            && !s.forwarding
            && s.uplinks.len() == 1
            && s.firewall.as_ref().is_some_and(|f| f.nat.is_none() && f.uplink_guard.is_some())
            && s.phone_open
            && !self.dp.lock().unwrap().dns
    }

    fn hotspot_works(&self) -> bool {
        let running = self.st.as_ref().is_some_and(|s| s.state == Some(RouterState::Running));
        let faults = self.st.as_ref().is_some_and(|s| s.faults.iter().any(|f| !matches!(f, Fault::PhoneNoInternet)));
        let s = self.b.lock();
        running
            && !faults
            && s.carrier_enabled
            && s.forwarding
            && !s.knobs.no_bridge
            && s.uplinks.len() == 1
            && s.firewall.as_ref().is_some_and(|f| f.nat.as_ref().is_some_and(|n| n.ext_ifname == "feth0"))
            && self.dp.lock().unwrap().dns
    }

    fn held_awake(&self) -> bool {
        let s = self.b.lock();
        !s.awake.is_empty() && s.lid_mode
    }

    fn sharing(&self) -> bool {
        self.b.lock().carrier_enabled
    }

    fn changes(&self) -> usize {
        self.b.lock().calls.iter().filter(|c| !c.starts_with("ack_sleep")).count()
    }

    /// Bring the house back to normal, by the user's hands where it takes the user.
    async fn home(&mut self) -> Check {
        self.note("---- back to normal");
        {
            let mut s = self.b.lock();
            (s.trouble.fail_per_mille, s.trouble.slow_ms) = (0, 0);
        }
        (self.mains, self.charger, self.router_on, self.auto_join) = (true, true, true, true);
        (self.hot, self.stuck, self.lost_events) = (false, 0, 0);
        self.phones = [Phone { plugged: true, tethering: true, ..Phone::default() }, Phone::default()];
        self.battery = self.battery.max(70.0);
        self.lid_closed = false;
        self.wait(5).await?;
        self.user(Request::AcquireLease).await?;
        self.wait(100).await?; // whatever still runs from before ends (a sharing change, a slow pass)
        if !self.sharing_switch() {
            self.user(Request::SetSharing { enabled: true, ports: vec!["en0".into()] }).await?;
        }
        let settings = Settings { power_cut_backup: true, keep_mac_online: true, auto_lid: true, uplink_source: UplinkSource::Auto, stop_without_source: self.rng.chance(50), ..self.set.clone() };
        self.user(Request::SetSettings { settings }).await?;
        self.user(Request::SetEnabled { enabled: false }).await?;
        // a backup still running from the storm ends 3 minutes after the power is back; then the Wi-Fi returns
        self.wait(700).await?;
        self.ready("back to normal").await
    }

    /// At home, everything as it should be, and quiet.
    async fn ready(&mut self, when: &str) -> Check {
        self.expect(self.view() == BackupView::Ready, &format!("{when}: the backup is not ready"))?;
        self.expect(self.mac_online_only(), &format!("{when}: the Mac should be online through the phone, sharing nothing"))?;
        self.expect(self.held_awake(), &format!("{when}: the Mac must stay awake to notice a cut"))?;
        self.expect(self.st.as_ref().is_some_and(|s| s.faults.is_empty()), &format!("{when}: faults"))?;
        self.quiet(300, when).await
    }

    /// Nothing happens in the house, so the broker must leave the Mac alone.
    async fn quiet(&mut self, secs: u64, when: &str) -> Check {
        let before = self.changes();
        self.wait(secs).await?;
        let calls: Vec<String> = self.b.lock().calls.iter().filter(|c| !c.starts_with("ack_sleep")).skip(before).cloned().collect();
        self.expect(calls.is_empty(), &format!("{when}: changes to a Mac at rest: {calls:?}"))
    }

    async fn power_cut(&mut self) -> Check {
        self.lid_closed = self.rng.chance(60);
        let phone_late = self.rng.chance(30);
        self.phones[0].plugged = !phone_late;
        self.wait(60).await?;
        let hangs = if self.rng.chance(30) { self.rng.range(1, 2) as u32 } else { 0 };
        self.note(format!("---- drill: power cut (lid closed {}, phone late {phone_late}, Internet Sharing needs {hangs} restarts)", self.lid_closed));
        self.stuck = hangs;
        self.mains = false;
        if phone_late {
            let late = self.rng.range(60, 500);
            self.wait(late).await?;
            self.expect(self.view() == BackupView::WaitingForPhone, "power cut without a phone: not waiting for it")?;
            self.expect(!self.sharing(), "power cut without a phone: routing already")?;
            // the usual phone, or another one
            self.phones[usize::from(self.rng.chance(50))] = Phone { plugged: true, tethering: true, ..Phone::default() };
            self.wait(15).await?;
            let up = matches!(*self.b.phone_state().borrow(), PhoneLinkState::Up { .. });
            self.expect(up, "a phone plugged in 15 s ago was not noticed")?;
        }
        if hangs > 0 {
            // grace, then restarts further and further apart
            self.wait(if hangs == 1 { 60 } else { 120 }).await?;
        }
        self.wait(75).await?;
        self.expect(self.view() == BackupView::Sharing && self.hotspot_works(), "75 s into a power cut: no working hotspot")?;
        if self.rng.chance(30) {
            let away = self.rng.range(1, 15);
            self.crash(away).await?;
            self.wait(75).await?;
            self.expect(self.view() == BackupView::Sharing && self.hotspot_works(), "75 s after a broker crash in a power cut: no working hotspot")?;
        }
        if self.rng.chance(30) {
            let s = self.rng.range(1, 25);
            self.note(format!("phone off USB for {s} s"));
            self.phones[0].blink_until = self.now + s;
            self.wait(s + 40).await?;
        }
        let long = self.rng.range(300, 2400);
        self.quiet(long, "during a power cut").await?;
        self.expect(self.view() == BackupView::Sharing && self.hotspot_works(), "later in the power cut: no working hotspot")?;
        self.expect(self.held_awake(), "during a power cut: the Mac may fall asleep")?;
        self.note("mains back");
        self.mains = true;
        self.wait(100).await?;
        self.expect(self.view() == BackupView::Sharing, "100 s after the power is back: stopped too early")?;
        self.wait(110).await?;
        self.expect(self.view() != BackupView::Sharing && self.mac_online_only(), "210 s after the power is back: still sharing")?;
        self.wait(200).await?;
        self.ready("after the power cut").await
    }

    async fn false_alarms(&mut self) -> Check {
        self.note("---- drill: only the charger is pulled");
        self.lid_closed = false;
        self.charger = false;
        self.wait(400).await?;
        self.expect(!matches!(self.view(), BackupView::Sharing | BackupView::WaitingForPhone), "the charger was pulled, nothing else")?;
        // … and long after it the router fails: that is no power cut either
        self.router_on = false;
        self.wait(200).await?;
        self.expect(!matches!(self.view(), BackupView::Sharing | BackupView::WaitingForPhone), "the router failed long after the charger was pulled")?;
        (self.charger, self.router_on) = (true, true);
        self.wait(300).await?;
        self.note("---- drill: only the router fails");
        self.router_on = false;
        self.wait(300).await?;
        self.expect(!matches!(self.view(), BackupView::Sharing | BackupView::WaitingForPhone), "the router failed, the power is on")?;
        self.router_on = true;
        self.wait(300).await?;
        self.ready("after the false alarms").await
    }

    async fn stopped_by_the_user(&mut self) -> Check {
        self.note("---- drill: power cut, the user says no, the power flickers");
        self.mains = false;
        self.wait(75).await?;
        self.expect(self.view() == BackupView::Sharing, "75 s into a power cut: not sharing")?;
        self.user(Request::SetEnabled { enabled: false }).await?;
        self.wait(20).await?;
        self.expect(self.mac_online_only(), "switched off by the user: still sharing")?;
        self.mains = true;
        let flicker = self.rng.range(3, 30);
        self.wait(flicker).await?;
        self.mains = false;
        self.wait(200).await?;
        self.expect(!self.sharing(), "a flicker of the power undid the user's \"off\"")?;
        self.mains = true;
        self.wait(400).await?;
        self.ready("after a power cut the user dismissed").await
    }

    async fn battery_runs_down(&mut self) -> Check {
        self.note("---- drill: the battery runs down in a power cut");
        self.lid_closed = false;
        self.mains = false;
        self.wait(75).await?;
        self.expect(self.view() == BackupView::Sharing && self.held_awake(), "75 s into a power cut: not sharing")?;
        self.battery = CUTOFF + 2.0;
        self.wait(100).await?;
        self.expect(self.held_awake(), "still above the cutoff: may fall asleep")?;
        self.battery = CUTOFF;
        self.wait(75).await?;
        self.expect(!self.held_awake(), "at the battery cutoff: still kept awake")?;
        self.mains = true;
        self.battery = 40.0;
        self.wait(500).await?;
        self.ready("after the battery ran down").await
    }

    /// Put to sleep at home by hand, unplugged, opened somewhere else.
    async fn carried_off(&mut self) -> Check {
        self.note("---- drill: put to sleep at home, opened somewhere else");
        self.lid_closed = false;
        self.wait(10).await?;
        self.acks += 1;
        let slept = self.rng.chance(50); // (else the broker is not told: as after a long sleep)
        let wake = |w: &Self, e: PowerEvent| w.broker.as_ref().map(|r| r.events.try_send(PlatformEvent::Power(e)));
        if slept {
            wake(self, PowerEvent::WillSleep { ack: SleepAckToken(self.acks) });
            self.wait(1).await?;
        }
        self.now += self.rng.range(20, 5000);
        (self.charger, self.router_on) = (false, false);
        self.calm_from = self.now + 60;
        // macOS may report the wake before or after what changed meanwhile
        let wake_first = self.rng.chance(50);
        if wake_first {
            wake(self, PowerEvent::DidWake);
        }
        self.physics();
        if !wake_first {
            wake(self, PowerEvent::DidWake);
        }
        self.wait(300).await?;
        self.expect(!matches!(self.view(), BackupView::Sharing | BackupView::WaitingForPhone), "opened somewhere else: taken for a power cut")?;
        (self.charger, self.router_on) = (true, true);
        self.wait(400).await?;
        self.ready("home again").await
    }

    async fn by_hand(&mut self) -> Check {
        self.note("---- drill: Routing by hand");
        self.lid_closed = false;
        self.user(Request::SetEnabled { enabled: true }).await?;
        self.wait(60).await?;
        self.expect(self.hotspot_works() && self.view() == BackupView::Off, "60 s after Routing on: no working hotspot")?;
        self.quiet(200, "Routing on").await?;
        self.user(Request::SetEnabled { enabled: false }).await?;
        self.wait(30).await?;
        self.expect(self.mac_online_only(), "30 s after Routing off")?;
        self.wait(120).await
    }

    /// The hotspot runs, its traffic goes out the wired port, and the Mac's own routes are its own.
    fn cable_works(&self) -> bool {
        let st = self.st.as_ref().is_some_and(|s| s.state == Some(RouterState::Running) && s.active_source.as_deref() == Some("ethernet"));
        let s = self.b.lock();
        let nat = s.firewall.as_ref().and_then(|f| f.nat.as_ref()).is_some_and(|n| n.ext_ifname == "en11");
        st && nat && s.carrier_enabled && s.forwarding && !s.knobs.no_bridge && s.uplinks.is_empty() && s.bridged.is_empty() && self.dp.lock().unwrap().dns
    }

    /// No phone, a cable to the router, Routing by hand; the port was one of the hotspot's own until now.
    async fn on_the_cable(&mut self) -> Check {
        self.note("---- drill: the hotspot on a cable to the router");
        let was = self.cable;
        self.cable = false;
        self.wait(70).await?;
        let mut settings = self.set.clone();
        settings.wired_ports = vec![router_core::settings::WiredPort { ifname: "en11".into(), service_name: "USB LAN".into() }];
        self.user(Request::SetSettings { settings }).await?;
        if self.rng.chance(50) {
            self.user(Request::SetEnabled { enabled: true }).await?; // the port is joined, then its cable moves
            self.wait(100).await?;
        }
        self.phones[0].plugged = false;
        self.cable = true;
        self.wait(self.rng.0 % 60).await?;
        self.user(Request::SetEnabled { enabled: true }).await?;
        self.wait(160).await?;
        self.expect(self.cable_works(), "Routing on, no phone, a cable to the router: the hotspot must run on it")?;
        self.expect(self.set.wired_ports.is_empty() && self.port_out, "the port to the router must leave the settings")?;
        self.quiet(300, "on the cable").await?;
        // the adapter is pulled out of the Mac and plugged in again: the same name, another number
        let out = self.rng.range(1, 20);
        self.cable = false;
        self.wait(out).await?;
        self.new_number("en11");
        self.cable = true;
        self.wait(40).await?;
        let there = self.b.lock().firewall_index == Some(self.numbers);
        self.expect(there && self.cable_works(), "the adapter was plugged in again: the hotspot must run on it")?;
        self.quiet(200, "on the cable again").await?;
        // the router dies and comes back
        self.router_on = false;
        self.wait(200).await?;
        self.expect(!self.cable_works() && self.b.lock().bridged.is_empty(), "the router is off: nothing to share, nothing to join")?;
        self.router_on = true;
        self.wait(300).await?;
        self.expect(self.cable_works(), "the router is back: the hotspot must run on it again")?;
        // a phone is plugged in: it comes first
        self.phones[0].plugged = true;
        self.wait(100).await?;
        self.expect(self.hotspot_works(), "a phone was plugged in: it must be the source")?;
        self.user(Request::SetEnabled { enabled: false }).await?;
        self.cable = was;
        self.wait(300).await?;
        self.ready("after the cable").await
    }

    /// The router has power, its cable is pulled; later a phone comes. With the setting on, then with it off.
    async fn follows_the_internet(&mut self) -> Check {
        self.note("---- drill: the hotspot only with internet");
        let (was, routed) = (self.cable, self.port_out);
        self.phones[0].plugged = false;
        self.cable = true;
        // (waiting for a phone must not depend on the Mac's own use of its internet)
        let keep_mac_online = self.rng.chance(50);
        let settings = Settings { stop_without_source: true, wired_ports: vec![], keep_mac_online, ..self.set.clone() };
        self.user(Request::SetSettings { settings: settings.clone() }).await?;
        self.wait(70).await?;
        self.user(Request::SetEnabled { enabled: true }).await?;
        self.wait(160).await?;
        self.expect(self.cable_works(), "a cable to the router: the hotspot must run on it")?;
        self.cable = false;
        self.wait(50).await?;
        self.expect(self.sharing(), "less than a minute without internet: the hotspot must stay")?;
        self.wait(100).await?;
        self.expect(!self.sharing() && self.wifi(), "the cable is gone: the Mac must be back on its Wi-Fi")?;
        self.expect(self.held_awake(), "waiting on power: the Mac must stay awake")?;
        self.quiet(900, "waiting, on Wi-Fi").await?;
        // the lights go out: nothing to share, until the phone is plugged in; with the lid closed
        self.mains = false;
        self.lid_closed = self.rng.chance(50);
        if !self.lid_closed && self.rng.chance(50) {
            // (ten minutes, counted from the last look while there was power: up to one minute less)
            self.wait(500).await?;
            self.expect(self.held_awake(), "eight minutes without a phone: it may still come")?;
            self.wait(180).await?;
            self.expect(!self.held_awake(), "eleven minutes on battery without a phone: the Mac may sleep")?;
        } else {
            self.wait(self.rng.0 % 400 + 30).await?;
        }
        self.expect(!self.sharing(), "a power cut without a phone: nothing to share")?;
        self.phones[0].plugged = true;
        self.wait(100).await?;
        self.expect(self.hotspot_works() && self.held_awake(), "the phone is there: its internet must be shared")?;
        // the power is back, the phone goes: the Mac returns to its Wi-Fi
        self.mains = true;
        self.wait(200).await?;
        self.phones[0].plugged = false;
        self.wait(190).await?;
        self.expect(!self.sharing() && self.wifi(), "the phone is gone: the Mac must be back on its Wi-Fi")?;
        // switched off: the hotspot is there without internet
        self.lid_closed = false;
        self.user(Request::SetSettings { settings: Settings { stop_without_source: false, keep_mac_online: true, ..settings } }).await?;
        self.wait(100).await?;
        let up = !self.b.lock().knobs.no_bridge;
        self.expect(self.sharing() && up, "the setting is off: the hotspot stays on without internet")?;
        self.quiet(900, "a hotspot without internet").await?;
        self.user(Request::SetEnabled { enabled: false }).await?;
        self.phones[0].plugged = true;
        (self.cable, self.port_out) = (was, routed);
        self.wait(300).await?;
        self.ready("after the drill").await
    }

    async fn shutdown(&mut self) -> Check {
        self.note("---- broker stops");
        let Some(r) = self.broker.take() else { return Ok(()) };
        let _ = r.stop.send(true);
        if tokio::time::timeout(Duration::from_secs(120), r.task).await.is_err() {
            return Err("the broker does not stop".into());
        }
        let s = self.b.lock();
        let left = (s.carrier_enabled, s.forwarding, s.lid_mode, s.phone_open, s.awake.len(), s.uplinks.len(), s.firewall.is_some());
        if left == (false, false, false, false, 0, 0, false) { Ok(()) } else { Err(format!("left behind after a stop: {left:?}")) }
    }

    async fn run(&mut self) -> Check {
        self.wait(120).await?;
        self.ready("first start").await?;
        for _ in 0..2 {
            let n = self.rng.range(10, 60);
            self.storm(n).await?;
            self.home().await?;
            let first = self.rng.range(0, 6);
            for d in [first, first + 1, first + 3] {
                match d % 7 {
                    0 => self.false_alarms().await?,
                    1 => self.by_hand().await?,
                    2 => self.stopped_by_the_user().await?,
                    3 => self.battery_runs_down().await?,
                    4 => self.carried_off().await?,
                    5 => self.follows_the_internet().await?,
                    _ => self.on_the_cable().await?,
                }
            }
            self.power_cut().await?;
        }
        self.shutdown().await
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// One lane of storms on its own thread and clock. Prints every failure with what led to it.
fn lane(lane: u64) {
    let (from, n) = (env("STORM_FROM", 1), env("STORM_SEEDS", 3));
    let (mut failed, mut hours, mut sleeps, mut busiest, mut cable) = (Vec::new(), 0, 0, 0, (0, 0, 0, 0));
    for seed in (0..n).map(|i| from + i * 4 + lane) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        let r = rt.block_on(async {
            let mut w = World::new(seed).await;
            let r = w.run().await;
            let calls = w.b.calls();
            let r = r.map_err(|e| {
                let log: Vec<String> = w.log.iter().rev().take(25).rev().cloned().collect();
                format!("storm {seed}, at {}:{:02} h: {e}\n  what led to it:\n    {}\n  last calls: {:?}", w.now / 3600, w.now / 60 % 60, log.join("\n    "), &calls[calls.len().saturating_sub(12)..])
            });
            let _ = std::fs::remove_dir_all(&w.dir);
            cable = (cable.0 + w.on_cable / 60, cable.1 + w.ports_out, cable.2 + w.stops, cable.3 + w.beside_vm);
            (hours, sleeps, busiest) = (hours + w.now / 3600, sleeps + w.sleeps, busiest.max(w.busiest));
            r
        });
        if let Err(e) = r {
            failed.push(e);
        }
    }
    println!("lane {lane}: {n} storms, {hours} simulated hours, {sleeps} sleeps, at most {busiest} changes in 10 calm minutes, {} min on the cable, {} ports taken out, {} times stopped without internet, {} starts beside a virtual machine, {} failed", cable.0, cable.1, cable.2, cable.3, failed.len());
    let shown: Vec<_> = failed.iter().take(3).cloned().collect();
    assert!(failed.is_empty(), "{} of {n} storms failed\n\n{}", failed.len(), shown.join("\n\n"));
}

#[test]
fn storms_lane_0() {
    lane(0);
}
#[test]
fn storms_lane_1() {
    lane(1);
}
#[test]
fn storms_lane_2() {
    lane(2);
}
#[test]
fn storms_lane_3() {
    lane(3);
}
