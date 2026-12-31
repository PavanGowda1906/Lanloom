//! `MacBackend`: the macOS `PlatformBackend` (PLAN.md §2.4). Every argv goes through `cmd::Guard`; the phone link
//! uses ioctls/AF_ROUTE only; the uplink is a dynamic-store service; journals make crash recovery idempotent.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use platform::*;
use tokio::sync::{mpsc, watch};

use super::cmd::{self, ANCHOR, Allow, Runner, SystemRunner};
use super::{counters, events, hotspot, parse, pf, power, presence, sc, watch as oswatch};
use crate::phone_link::host::{self, MacPhoneLink};

/// The AirDrop / Continuity radio (Apple Wireless Direct Link).
const AWDL: &str = "awdl0";
/// Internet Sharing's upstream placeholder service ("Share your connection from"), on loopback.
const CARRIER_NAME: &str = "TetherSource";
const CARRIER_IF: &str = "lo0";
/// Present while Lanloom has Internet Sharing switched off only to switch it on again (when, unix seconds).
const SHARING_JOURNAL: &str = "sharing.restarting";
/// Present while Lanloom holds that radio down (removed when it is given back).
const AIRDROP_JOURNAL: &str = "airdrop.journal";

pub struct MacBackend {
    runner: Arc<dyn Runner>,
    state_dir: String,
    awake: Mutex<HashMap<u64, u32>>,
    next: AtomicU64,
    wired: Mutex<Vec<String>>,
    /// Touch the live SCDynamicStore (off in unit tests).
    dynamic_store: bool,
    /// Wired LAN members whose interface keys the watcher follows (`en11`).
    watch_ifnames: Vec<String>,
    /// USB serials that are never opened (config).
    never_use: Vec<String>,
    sleep_ack: Mutex<Option<Arc<oswatch::SleepAck>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MacPowerFacts {
    pub battery_percent: Option<u8>,
    pub on_ac: bool,
    pub thermal_critical: bool,
    pub thermal_emergency: bool,
}

impl MacBackend {
    pub fn new(state_dir: impl Into<String>) -> Self {
        Self::with_runner(Arc::new(SystemRunner), state_dir)
    }

    pub fn with_runner(runner: Arc<dyn Runner>, state_dir: impl Into<String>) -> Self {
        Self {
            runner,
            state_dir: state_dir.into(),
            awake: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            wired: Mutex::new(Vec::new()),
            dynamic_store: true,
            watch_ifnames: Vec::new(),
            never_use: Vec::new(),
            sleep_ack: Mutex::new(None),
        }
    }

    /// Phones on the never-use list: not opened, not even to switch their USB configuration on.
    pub fn with_never_use(mut self, serials: Vec<String>) -> Self {
        self.never_use = serials;
        self
    }

    /// Wired members to watch (from the config's `[lan] wired`).
    pub fn with_watch_ifnames(mut self, ifnames: Vec<String>) -> Self {
        self.watch_ifnames = ifnames;
        self
    }

    /// Unit tests: never read or write the live SCDynamicStore.
    pub fn without_dynamic_store(mut self) -> Self {
        self.dynamic_store = false;
        self
    }

    fn path(&self, f: &str) -> PathBuf {
        PathBuf::from(&self.state_dir).join(f)
    }

    fn write_state(&self, f: &str, body: &str) -> Result<()> {
        let p = self.path(f);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| BackendError::os("mkdir state_dir", &e))?;
        }
        std::fs::write(&p, body).map_err(|e| BackendError::os("write journal", &e))
    }

    /// ICMP redirects back on, if they were before routing.
    fn restore_redirect(&self) {
        if self.read_state("redirect.prev").is_some() && self.run_ok(&["sysctl", "-w", "net.inet.ip.redirect=1"]).is_ok() {
            self.clear_state("redirect.prev");
        }
    }

    fn read_state(&self, f: &str) -> Option<String> {
        std::fs::read_to_string(self.path(f)).ok()
    }

    fn clear_state(&self, f: &str) {
        let _ = std::fs::remove_file(self.path(f));
    }

    fn run(&self, argv: &[&str]) -> Result<cmd::Output> {
        cmd::run(self.runner.as_ref(), argv, None, Allow::default())
    }

    fn run_ok(&self, argv: &[&str]) -> Result<cmd::Output> {
        let o = self.run(argv)?;
        if o.status != 0 {
            return Err(BackendError::Other(format!("{} → {}: {}", argv.join(" "), o.status, o.stderr.trim())));
        }
        Ok(o)
    }

    /// Battery / AC (IOPS) and thermal pressure (notify state), for the lid policy. No subprocess: this runs on
    /// every reconcile pass.
    pub fn power_facts(&self) -> MacPowerFacts {
        let (battery_percent, on_ac) = oswatch::battery();
        let level = oswatch::thermal_level();
        MacPowerFacts {
            battery_percent,
            on_ac,
            thermal_critical: events::thermal_serious(level),
            thermal_emergency: events::thermal_emergency(level),
        }
    }

    fn bridge(&self, name: &str) -> Option<parse::BridgeInfo> {
        let o = self.run(&["ifconfig", name]).ok()?;
        (o.status == 0).then(|| parse::bridge(&o.stdout))
    }

    fn services(&self) -> Result<Vec<parse::ServiceListing>> {
        Ok(parse::services(&self.run_ok(&["networksetup", "-listallnetworkservices"])?.stdout))
    }

    /// The Wi-Fi interface (`networksetup -listallhardwareports`), `en0` if it cannot be read.
    fn wifi_ifname(&self) -> String {
        self.run(&["networksetup", "-listallhardwareports"])
            .ok()
            .and_then(|o| {
                let mut lines = o.stdout.lines();
                while let Some(l) = lines.next() {
                    if l.trim() == "Hardware Port: Wi-Fi" {
                        return lines.next().and_then(|d| d.trim().strip_prefix("Device: ").map(str::to_owned));
                    }
                }
                None
            })
            .unwrap_or_else(|| "en0".into())
    }

    /// Point Internet Sharing's upstream ("Share your connection from") at TetherSource, looked up live (its id
    /// changes if it is ever recreated). Ok(true) if it had to be changed.
    fn point_sharing_at_carrier(&self) -> Result<bool> {
        if !self.dynamic_store {
            return Ok(false);
        }
        let id = hotspot::service_id(CARRIER_NAME, CARRIER_IF)
            .ok_or_else(|| BackendError::NotFound(format!("the {CARRIER_NAME} network service")))?;
        let changed = hotspot::point_sharing_at(&id, CARRIER_IF, CARRIER_NAME).map_err(BackendError::Other)?;
        if changed {
            tracing::info!("Internet Sharing now shares from {CARRIER_NAME} ({id})");
        }
        Ok(changed)
    }

    /// The Wi-Fi interface, looked up once (read on every reconcile pass; no subprocess each time).
    fn wifi_if(&self) -> String {
        static WIFI: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        WIFI.get_or_init(|| self.wifi_ifname()).clone()
    }

    /// The ports selected in "To devices using", to recognise Internet Sharing's bridge by its members. With the Thunderbolt
    /// Bridge selected, its sockets count too.
    fn shared_members(&self) -> Vec<String> {
        let mut v = hotspot::sharing_devices();
        for b in v.clone().iter().filter(|d| d.starts_with("bridge")) {
            v.extend(self.bridge(b).map(|b| b.members).unwrap_or_default());
        }
        v
    }

    /// `name` if it is Internet Sharing's own bridge (its access point or a port it shares to is a member): virtual
    /// machines create bridge1NN interfaces too, and one of those must not hide a stopped Internet Sharing.
    fn sharing_bridge(&self, name: &str) -> Option<parse::BridgeInfo> {
        let b = self.bridge(name)?;
        if !self.dynamic_store {
            return Some(b); // unit tests: scripted bridges
        }
        is_sharing_bridge(&b, &self.shared_members(), &self.wifi_if()).then_some(b)
    }

    /// `name` for changes to it: not a virtual machine's bridge.
    fn own_bridge(&self, name: &str) -> Option<parse::BridgeInfo> {
        let shared = if self.dynamic_store { self.shared_members() } else { Vec::new() };
        self.bridge(name).filter(|b| !is_foreign_bridge(b, &shared, &self.wifi_if()))
    }

    /// No sharing bridge: switched off (a choice), switched on but stopped (repairable), or switched on with none
    /// of its ports present (an unplugged adapter: nothing to repair until it is back).
    fn why_no_bridge(&self) -> LanFault {
        // Off because one of our own restarts did not finish (the broker died, or macOS refused to switch it back
        // on) is not the user's choice: it counts as stopped, and the next restart switches it on.
        if !self.dynamic_store || !(hotspot::sharing_enabled() || self.sharing_off_by_us()) {
            return LanFault::SharingOff;
        }
        let present: Vec<String> = hotspot::sharing_devices().into_iter().filter(|d| host::if_index(d).is_some()).collect();
        if !present.is_empty() {
            let wifi = self.wifi_if();
            LanFault::SharingStalled { uses_wifi: present.contains(&wifi) }
        } else {
            LanFault::SharingNoPorts
        }
    }

    /// Restart an Internet Sharing that is switched on but not running: point it at TetherSource, then switch it
    /// off and on the way System Settings does. Returns without waiting for it to come up (10–30 s): the next
    /// passes see the bridge, and the supervisor spaces the attempts.
    async fn kick_sharing(&self, bridge: &str) -> Result<()> {
        if !self.dynamic_store {
            return Err(BackendError::Unsupported("Internet Sharing in unit tests"));
        }
        self.point_sharing_at_carrier()?;
        let ours = self.sharing_off_by_us();
        match kick_step(hotspot::sharing_enabled(), ours, self.sharing_bridge(bridge).is_some()) {
            KickStep::LeaveOff | KickStep::AlreadyUp => Ok(()),
            KickStep::SwitchOn => {
                tracing::info!("Internet Sharing: a restart was cut short; switching it back on");
                self.journal_sharing_restart()?;
                self.sharing_back_on().await
            }
            KickStep::Restart => {
                tracing::info!("Internet Sharing: restarting (switched on but not running)");
                self.journal_sharing_restart()?;
                let off = hotspot::set_sharing(false);
                // let configd stop whatever is left of the old instance before it is started again
                tokio::time::sleep(Duration::from_secs(2)).await;
                // switched on again even if switching off reported an error: it may have got half-way
                self.sharing_back_on().await?;
                off.map_err(BackendError::Other)
            }
        }
    }

    /// Written before we switch Internet Sharing off for a restart, removed once it is on again.
    fn journal_sharing_restart(&self) -> Result<()> {
        self.write_state(SHARING_JOURNAL, &unix_now().to_string())
    }

    /// Internet Sharing is off because a restart of ours was cut short.
    fn sharing_off_by_us(&self) -> bool {
        restart_age(self.read_state(SHARING_JOURNAL).as_deref(), unix_now()).is_some_and(|age| age < SHARING_JOURNAL_MAX_AGE)
    }

    /// Second half of a restart. On failure the journal stays, so the next attempt knows the "off" is ours.
    async fn sharing_back_on(&self) -> Result<()> {
        let mut on = hotspot::set_sharing(true);
        if on.is_err() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            on = hotspot::set_sharing(true);
        }
        on.map_err(|e| BackendError::Other(format!("switching Internet Sharing back on: {e} (Lanloom retries on its own)")))?;
        self.clear_state(SHARING_JOURNAL);
        Ok(())
    }

    /// Internet Sharing shares from TetherSource (None: not readable here, or TetherSource does not exist).
    fn sharing_points_at_carrier(&self) -> Option<bool> {
        if !self.dynamic_store {
            return None;
        }
        let id = hotspot::service_id(CARRIER_NAME, CARRIER_IF)?;
        // NAT-PMP back on counts as drift too: re-pointing switches it off again
        Some(hotspot::sharing_primary_service().as_deref() == Some(id.as_str()) && hotspot::nat_port_map_disabled())
    }

    /// Restart Internet Sharing once (it reads its settings when it starts) and wait for the bridge to return.
    /// Ok((went_down, back_up)).
    /// `was`: its bridges before anything was changed (with other ports selected the old one is no longer recognised).
    async fn restart_sharing(&self, was: &[String]) -> Result<(bool, bool)> {
        if let Err(e) = self.point_sharing_at_carrier() {
            tracing::warn!("pointing Internet Sharing at {CARRIER_NAME}: {e}");
        }
        self.journal_sharing_restart()?;
        let off = hotspot::set_sharing(false);
        let gone = || was.iter().all(|b| host::if_index(b).is_none());
        let went_down = wait_until(gone, if off.is_ok() { 15 } else { 2 }).await;
        self.sharing_back_on().await?;
        off.map_err(BackendError::Other)?;
        let back_up = wait_until(|| !self.sharing_bridges_now().is_empty(), 30).await;
        Ok((went_down, back_up))
    }

    /// Internet Sharing's own bridges with an address now: `bridge100`, or a later number when virtual machines have that.
    fn sharing_bridges_now(&self) -> Vec<String> {
        let (shared, wifi) = (self.shared_members(), self.wifi_if());
        let mut names: Vec<String> = counters::sharing_bridges().into_iter().map(|(name, _, _)| name).collect();
        names.dedup();
        names.retain(|name| self.bridge(name).is_some_and(|b| is_sharing_bridge(&b, &shared, &wifi)));
        names
    }

    /// Interface exists (USB adapters come and go). Through the runner so tests can script it.
    fn iface_exists(&self, name: &str) -> bool {
        self.run(&["ifconfig", name]).map(|o| o.status == 0).unwrap_or(false)
    }

    fn pf_token(&self) -> Option<String> {
        self.read_state("pf.token").map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
    }
}

async fn wait_until(done: impl Fn() -> bool, secs: u64) -> bool {
    for _ in 0..secs * 2 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

/// After this long an unfinished restart no longer explains why Internet Sharing is off: the user may have used the
/// switch since (while Lanloom was not running or Routing was off), and their choice wins.
const SHARING_JOURNAL_MAX_AGE: u64 = 3600;

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds since the journaled restart began (either way round: the clock may have been corrected since).
fn restart_age(journal: Option<&str>, now: u64) -> Option<u64> {
    journal?.trim().parse::<u64>().ok().map(|t| t.abs_diff(now))
}

/// What restarting a stalled Internet Sharing has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KickStep {
    /// Switched off by the user meanwhile: a choice.
    LeaveOff,
    /// Came up on its own meanwhile.
    AlreadyUp,
    /// Off because our own restart was cut short: only the second half is missing.
    SwitchOn,
    Restart,
}

fn kick_step(enabled: bool, off_by_us: bool, bridge_up: bool) -> KickStep {
    match (enabled, off_by_us, bridge_up) {
        (false, true, _) => KickStep::SwitchOn,
        (false, false, _) => KickStep::LeaveOff,
        (true, _, true) => KickStep::AlreadyUp,
        (true, _, false) => KickStep::Restart,
    }
}

/// What `attach_wired` changed, journaled *before* it changes anything, so a crash/reboot can put `deb`'s wired
/// link (`en11`, 192.168.5.2 ↔ 192.168.5.10) back standalone at the next broker start (§5.5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WiredJournal {
    pub bridge: String,
    pub legacy_alias: Option<(Ipv4Addr, u8)>,
    pub members: Vec<WiredJournalMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WiredJournalMember {
    pub ifname: String,
    pub service_name: String,
    pub standalone_addr: (Ipv4Addr, u8),
    pub mode: MemberAddrMode,
}

impl WiredJournal {
    pub fn from_spec(spec: &LanSpec) -> Self {
        Self {
            bridge: spec.bridge_ifname.clone(),
            legacy_alias: spec.legacy_alias,
            members: spec
                .wired_members
                .iter()
                .map(|m| WiredJournalMember {
                    ifname: m.ifname.clone(),
                    service_name: m.service_name.clone(),
                    standalone_addr: m.standalone_addr,
                    mode: m.mode,
                })
                .collect(),
        }
    }
}

/// Bind the DNS sockets (root: port 53). Falls back to `fallback_port` (then an `rdr` is needed, §3.6).
pub fn bind_dns_sync(spec: &DnsSocketSpec) -> Result<BoundDns> {
    let try_bind = |port: u16| -> std::io::Result<BoundDns> {
        let addr = SocketAddrV4::new(*spec.bind.ip(), port);
        let udp = UdpSocket::bind(addr)?;
        let tcp = TcpListener::bind(addr)?;
        Ok(BoundDns { udp, tcp, port })
    };
    try_bind(spec.bind.port())
        .or_else(|_| try_bind(spec.fallback_port))
        .map_err(|e| BackendError::os("bind dns", &e))
}

impl PhoneLinkHandle for MacPhoneLink {
    fn ifname(&self) -> &str {
        MacPhoneLink::ifname(self)
    }
    fn state(&self) -> watch::Receiver<PhoneLinkState> {
        MacPhoneLink::state(self)
    }
    fn transferable_fds(&self) -> std::io::Result<Vec<PlatformFd>> {
        MacPhoneLink::transferable_fds(self)
    }
}

/// Runs the phone-link engine in the data plane (`EnginePlacement::Dataplane`).
pub struct MacLinkEngine;

impl LinkEngine for MacLinkEngine {
    async fn run(spec: PhoneLinkSpec, fds: Vec<PlatformFd>, control: PlatformFd) -> Result<()> {
        host::run_engine_remote(spec, fds, control).await.map_err(|e| BackendError::os("link engine", &e))
    }
}

impl MacBackend {
    /// Undo `attach_wired` after a crash/reboot (no lease is held at broker start): out of the bridge, the legacy
    /// alias removed, the service back on (mode A). The service's *configuration* is never written: attach never
    /// changes it, and the user's own settings win (this Mac: 192.168.5.2/16, not the /24 in config). A mismatch is
    /// only logged.
    fn recover_wired(&self, j: &WiredJournal) {
        let bridge = self.bridge(&j.bridge);
        for m in &j.members {
            if bridge.as_ref().is_some_and(|b| b.members.contains(&m.ifname)) {
                let _ = self.run(&["ifconfig", &j.bridge, "deletem", &m.ifname]);
            }
            if bridge.is_some()
                && m.mode == MemberAddrMode::MoveAddrToBridge
                && let Some((a, _)) = j.legacy_alias
            {
                let _ = self.run(&["ifconfig", &j.bridge, "-alias", &a.to_string()]);
            }
            if m.mode == MemberAddrMode::MoveAddrToBridge {
                let _ = self.run(&["networksetup", "-setnetworkserviceenabled", &m.service_name, "on"]);
            }
            let configured = self.run(&["networksetup", "-getinfo", &m.service_name]).ok().and_then(|o| parse::service_ip(&o.stdout));
            if configured != Some(m.standalone_addr.0) {
                tracing::warn!(
                    "{} is configured as {configured:?}, not {}: left as the user set it",
                    m.service_name,
                    m.standalone_addr.0
                );
            }
        }
    }
}

impl PlatformBackend for MacBackend {
    type PhoneLink = MacPhoneLink;
    type LinkEngine = MacLinkEngine;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            creates_access_point: AccessPointMode::Supervised,
            provides_dhcp: false,
            has_carrier: true,
            lid_closed_mode: true,
            privilege_model: PrivilegeModel::LaunchdDaemon,
            phone_link: PhoneLinkKind::UserspaceDriver,
        }
    }

    /// Native watchers on a CFRunLoop thread (`watch.rs`); the broker adds a 60 s safety tick on top.
    fn subscribe(&self) -> mpsc::Receiver<PlatformEvent> {
        let (tx, rx) = mpsc::channel(64);
        let ack = oswatch::start(tx, self.watch_ifnames.clone(), self.wifi_if());
        if let Ok(mut a) = self.sleep_ack.lock() {
            *a = Some(ack);
        }
        rx
    }

    async fn bind_dns(&self, spec: &DnsSocketSpec) -> Result<BoundDns> {
        bind_dns_sync(spec)
    }

    async fn ip_forwarding_enabled(&self) -> Result<Option<bool>> {
        if !self.dynamic_store {
            return Ok(None); // unit tests: never read live system state
        }
        let mut v: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: read-only sysctl into a correctly sized int.
        let r = unsafe {
            libc::sysctlbyname(c"net.inet.ip.forwarding".as_ptr(), (&mut v as *mut libc::c_int).cast(), &mut len, std::ptr::null_mut(), 0)
        };
        Ok((r == 0).then_some(v != 0))
    }

    async fn set_ip_forwarding(&self, on: bool) -> Result<()> {
        if on {
            if self.read_state("forwarding.prev").is_none() {
                let prev = self.run(&["sysctl", "-n", "net.inet.ip.forwarding"]).map(|o| o.stdout.trim().to_owned()).unwrap_or_default();
                self.write_state("forwarding.prev", &prev)?;
                let redirect = self.run(&["sysctl", "-n", "net.inet.ip.redirect"]).map(|o| o.stdout.trim().to_owned()).unwrap_or_default();
                if redirect == "1" {
                    self.write_state("redirect.prev", &redirect)?;
                }
            }
            self.run_ok(&["sysctl", "-w", "net.inet.ip.forwarding=1"])?;
            self.run_ok(&["sysctl", "-w", "net.inet.ip.redirect=0"])?;
        } else {
            let prev = self.read_state("forwarding.prev").unwrap_or_else(|| "0".into());
            let v = if prev.trim() == "1" { "net.inet.ip.forwarding=1" } else { "net.inet.ip.forwarding=0" };
            self.run_ok(&["sysctl", "-w", v])?;
            self.clear_state("forwarding.prev");
            self.restore_redirect();
        }
        Ok(())
    }

    async fn open_phone_link(&self, spec: &PhoneLinkSpec) -> Result<MacPhoneLink> {
        MacPhoneLink::open(spec, &self.state_dir).map_err(|e| BackendError::os("open phone link", &e))
    }

    async fn close_phone_link(&self, link: MacPhoneLink) -> Result<()> {
        link.close().await.map_err(|e| BackendError::os("close phone link", &e))
    }

    async fn install_uplink(&self, spec: &UplinkSpec) -> Result<UplinkToken> {
        if !sc::publish_uplink(spec) {
            return Err(BackendError::Other("SCDynamicStoreSetValue failed (root?)".into()));
        }
        Ok(UplinkToken(self.next.fetch_add(1, Ordering::Relaxed)))
    }

    async fn remove_uplink(&self, _token: UplinkToken) -> Result<()> {
        sc::withdraw_uplink();
        Ok(())
    }

    async fn vpn_primary_active(&self) -> Result<bool> {
        Ok(sc::primary().is_some_and(|(s, i)| sc::vpn_primary(&s, &i)))
    }

    async fn lan_status(&self, spec: &LanSpec) -> Result<LanStatus> {
        // An unfinished restart that ended well after all (switched on by us, the user or macOS): forget it. Not a
        // fresh one: that restart may be running right now.
        if self.dynamic_store
            && restart_age(self.read_state(SHARING_JOURNAL).as_deref(), unix_now()).is_some_and(|age| age > 60)
            && hotspot::sharing_enabled()
        {
            self.clear_state(SHARING_JOURNAL);
        }
        let services = self.services().unwrap_or_default();
        let carrier = services.iter().find(|s| s.name == CARRIER_NAME);
        let upstream_carrier = match carrier {
            // every Mac has some service: an empty list means it could not be read, not that ours was deleted
            None if services.is_empty() => CarrierHealth::Ok,
            None => CarrierHealth::Missing,
            Some(s) if !s.enabled => CarrierHealth::Disabled,
            Some(_) => {
                let ip = self.run(&["networksetup", "-getinfo", CARRIER_NAME]).ok().and_then(|o| parse::service_ip(&o.stdout));
                if ip != Some(Ipv4Addr::new(172, 20, 42, 42)) {
                    CarrierHealth::WrongAddress
                } else if self.sharing_points_at_carrier() == Some(false) {
                    // Internet Sharing shares from another service: it stops as soon as that one goes away
                    // (2026-12-21: the phone's own en9, there for 14 s while it enumerated).
                    CarrierHealth::NotPrimaryForSharing
                } else {
                    CarrierHealth::Ok
                }
            }
        };
        let mut faults = Vec::new();
        let absent_members: Vec<String> =
            spec.wired_members.iter().filter(|m| !self.iface_exists(&m.ifname)).map(|m| m.ifname.clone()).collect();
        let (bridge_present, info) = match self.sharing_bridge(&spec.bridge_ifname) {
            Some(b) => (true, b),
            None => {
                faults.push(self.why_no_bridge());
                (false, parse::BridgeInfo::default())
            }
        };
        if bridge_present {
            for m in spec.wired_members.iter().filter(|m| !absent_members.contains(&m.ifname)) {
                if !info.members.contains(&m.ifname) {
                    faults.push(LanFault::MemberMissing(m.ifname.clone()));
                }
                if m.mode == MemberAddrMode::MoveAddrToBridge
                    && let Some(alias) = spec.legacy_alias
                    && !info.addrs.contains(&alias)
                {
                    faults.push(LanFault::AliasMissing);
                }
            }
        }
        Ok(LanStatus {
            bridge_present,
            bridge_addrs: info.addrs,
            ap_active: bridge_present && info.members.iter().any(|m| m.starts_with("ap")),
            absent_members,
            clients: info
                .cache
                .iter()
                .map(|(mac, via, left)| LanClient {
                    mac: *mac,
                    via: via.clone(),
                    idle_secs: info.cache_timeout.saturating_sub(*left),
                })
                .collect(),
            members: info.members,
            upstream_carrier,
            faults,
        })
    }

    async fn repair_lan(&self, spec: &LanSpec, action: RepairAction) -> Result<()> {
        match action {
            // Internet Sharing often re-adds the member itself between our read and this call: EEXIST means the
            // repair is already done, not a fault.
            RepairAction::ReAddMember(m) => {
                if self.own_bridge(&spec.bridge_ifname).is_none() {
                    return Err(BackendError::NotFound(format!("{} (Internet Sharing not running)", spec.bridge_ifname)));
                }
                let o = self.run(&["ifconfig", &spec.bridge_ifname, "addm", &m])?;
                if o.status == 0 || o.stderr.contains("File exists") {
                    Ok(())
                } else {
                    Err(BackendError::Other(format!(
                        "ifconfig {} addm {m} → {}: {}",
                        spec.bridge_ifname,
                        o.status,
                        o.stderr.trim()
                    )))
                }
            }
            RepairAction::RestoreAlias => match spec.legacy_alias {
                Some((a, p)) => self.run_ok(&["ifconfig", &spec.bridge_ifname, "alias", &format!("{a}/{p}")]).map(|_| ()),
                None => Ok(()),
            },
            RepairAction::StartSharing => self.kick_sharing(&spec.bridge_ifname).await,
        }
    }

    async fn ensure_carrier(&self, spec: &CarrierSpec) -> Result<CarrierToken> {
        let services = self.services()?;
        if services.is_empty() {
            // unreadable, not empty: creating TetherSource now could make a second one
            return Err(BackendError::Other("the list of network services could not be read".into()));
        }
        let name = spec.service_name.as_str();
        let (ip, mask) = (spec.addr.0.to_string(), sc::mask(spec.addr.1));
        // Journal first: a crash right after enabling must still leave TetherSource disabled at the next start.
        self.write_state("carrier.journal", name)?;
        let outcome = match services.iter().find(|s| s.name == name) {
            None => {
                self.run_ok(&["networksetup", "-createnetworkservice", name, &spec.ifname])?;
                self.run_ok(&["networksetup", "-setmanual", name, &ip, &mask])?;
                // new service id: Internet Sharing is re-pointed below
                CarrierOutcome::Recreated
            }
            Some(s) => {
                let mut o = CarrierOutcome::AlreadyEnabled;
                // (journaled above)
                if !s.enabled {
                    self.run_ok(&["networksetup", "-setnetworkserviceenabled", name, "on"])?;
                    o = CarrierOutcome::Enabled;
                }
                let cur = self.run(&["networksetup", "-getinfo", name]).ok().and_then(|x| parse::service_ip(&x.stdout));
                if cur != Some(spec.addr.0) {
                    self.run_ok(&["networksetup", "-setmanual", name, &ip, &mask])?;
                    if o == CarrierOutcome::AlreadyEnabled {
                        o = CarrierOutcome::AddressFixed;
                    }
                }
                o
            }
        };
        // Internet Sharing must share from this service, whatever it was set to (System Settings, a phone's own
        // interface, an older TetherSource). A failure here is not the carrier's: it shows as a LAN fault and is
        // retried, so the Mac's own routing goes on.
        if name == CARRIER_NAME
            && let Err(e) = self.point_sharing_at_carrier()
        {
            tracing::warn!("pointing Internet Sharing at {name}: {e}");
        }
        Ok(CarrierToken { service_id: name.to_owned(), outcome })
    }

    async fn disable_carrier(&self, spec: &CarrierSpec) -> Result<()> {
        // Disable only, never delete (UUID + com.apple.nat stay intact).
        if let Err(e) = self.run_ok(&["networksetup", "-setnetworkserviceenabled", &spec.service_name, "off"]) {
            // Making it may have failed: a service that does not exist is as good as off (else stopping never ends).
            let list = self.services().unwrap_or_default();
            if list.is_empty() || list.iter().any(|s| s.name == spec.service_name) {
                return Err(e);
            }
        }
        self.clear_state("carrier.journal");
        Ok(())
    }

    async fn delete_carrier(&self, spec: &CarrierSpec) -> Result<()> {
        let allow = Allow { carrier_delete: true, ..Default::default() };
        cmd::run(self.runner.as_ref(), &["networksetup", "-removenetworkservice", &spec.service_name], None, allow)?;
        Ok(())
    }

    async fn attach_wired(&self, spec: &LanSpec) -> Result<()> {
        let Some(info) = self.own_bridge(&spec.bridge_ifname) else {
            return Err(BackendError::NotFound(format!("{} (Internet Sharing not running)", spec.bridge_ifname)));
        };
        let j = serde_json::to_string(&WiredJournal::from_spec(spec)).map_err(|e| BackendError::Other(e.to_string()))?;
        self.write_state("wired.journal", &j)?;
        let mut names = Vec::new();
        for m in &spec.wired_members {
            if !self.iface_exists(&m.ifname) {
                // Adapter unplugged: nothing to bridge now; a later attach (topology event) picks it up.
                continue;
            }
            if m.mode == MemberAddrMode::MoveAddrToBridge {
                self.run_ok(&["networksetup", "-setnetworkserviceenabled", &m.service_name, "off"])?;
            }
            // Idempotent: re-running Start (wake, repair) must not fail on an existing member.
            if !info.members.contains(&m.ifname) {
                self.run_ok(&["ifconfig", &spec.bridge_ifname, "addm", &m.ifname])?;
            }
            if m.mode == MemberAddrMode::MoveAddrToBridge
                && let Some((a, p)) = spec.legacy_alias
            {
                self.run_ok(&["ifconfig", &spec.bridge_ifname, "alias", &format!("{a}/{p}")])?;
            }
            names.push(m.ifname.clone());
        }
        if let Ok(mut w) = self.wired.lock() {
            *w = names;
        }
        Ok(())
    }

    async fn restore_wired_standalone(&self, spec: &LanSpec) -> Result<()> {
        let present = self.own_bridge(&spec.bridge_ifname).is_some();
        for m in &spec.wired_members {
            if present {
                let _ = self.run(&["ifconfig", &spec.bridge_ifname, "deletem", &m.ifname]);
                if let Some((a, _)) = spec.legacy_alias {
                    let _ = self.run(&["ifconfig", &spec.bridge_ifname, "-alias", &a.to_string()]);
                }
            }
            if m.mode == MemberAddrMode::MoveAddrToBridge {
                self.run_ok(&["networksetup", "-setnetworkserviceenabled", &m.service_name, "on"])?;
            }
        }
        if let Ok(mut w) = self.wired.lock() {
            w.retain(|i| !spec.wired_members.iter().any(|m| m.ifname == *i)); // no hotspot rules for them any more
        }
        self.clear_state("wired.journal");
        Ok(())
    }

    async fn apply_firewall(&self, plan: &FirewallPlan) -> Result<()> {
        let rules = self.run_ok(&["pfctl", "-s", "rules"])?.stdout;
        let nat = self.run_ok(&["pfctl", "-s", "nat"])?.stdout;
        if !pf::hooks_present(&rules, &nat) {
            return Err(BackendError::FirewallHooksMissing);
        }
        let wired = self.wired.lock().map(|w| w.clone()).unwrap_or_default();
        // Phone-link interface index for the `rtable` that overrides Internet Sharing's (see pf::generate).
        let ext_index = plan.nat.as_ref().and_then(|n| host::if_index(&n.ext_ifname));
        let text = pf::generate(plan, &wired, ext_index)?;
        // Journal before loading: a crash between the load and the token write must not leave rules behind.
        // (Written once: with a full disk, a device blocked now must still be blocked.)
        if self.read_state("pf.anchor").is_none() {
            self.write_state("pf.anchor", ANCHOR)?;
        }
        // By exit status only: pfctl prints notes on stderr for a good load too. A refused load leaves the old rules.
        let o = cmd::run(self.runner.as_ref(), &["pfctl", "-a", ANCHOR, "-f", "-"], Some(&text), Allow::default())?;
        if o.status != 0 {
            return Err(BackendError::Other(format!("loading the firewall rules: pfctl → {}: {}", o.status, o.stderr.trim())));
        }
        // Connections a newly blocked device already had would survive the new rule: drop its states.
        for ip in plan.nat.iter().flat_map(|n| n.blocked.iter()) {
            let _ = self.run(&["pfctl", "-k", &ip.to_string()]);
        }
        // Someone may have switched pf off altogether (`pfctl -d`), which also voids our reference: take a new one.
        if let Some(t) = self.pf_token()
            && self.run(&["pfctl", "-s", "info"]).is_ok_and(|o| o.stdout.contains("Status: Disabled"))
        {
            tracing::warn!("the packet filter was switched off by someone else: switching it on again");
            let _ = self.run(&["pfctl", "-X", &t]);
            self.clear_state("pf.token");
        }
        if self.pf_token().is_none() {
            let o = self.run_ok(&["pfctl", "-E"])?;
            let t = pf::parse_token(&format!("{}\n{}", o.stdout, o.stderr))
                .ok_or_else(|| BackendError::Other("pfctl -E printed no token".into()))?;
            self.write_state("pf.token", &t)?;
        }
        Ok(())
    }

    async fn firewall_intact(&self) -> Result<bool> {
        let info = self.run_ok(&["pfctl", "-s", "info"])?.stdout;
        let nat = self.run_ok(&["pfctl", "-a", ANCHOR, "-s", "nat"])?.stdout;
        // a guard-only rule set (not sharing) has rules but no NAT
        let rules = self.run_ok(&["pfctl", "-a", ANCHOR, "-s", "rules"])?.stdout;
        Ok(info.contains("Status: Enabled") && !(nat.trim().is_empty() && rules.trim().is_empty()))
    }

    async fn clear_firewall(&self) -> Result<()> {
        self.run_ok(&["pfctl", "-a", ANCHOR, "-F", "all"])?;
        if let Some(t) = self.pf_token() {
            let _ = self.run(&["pfctl", "-X", &t]);
            self.clear_state("pf.token");
        }
        self.clear_state("pf.anchor");
        Ok(())
    }

    async fn restore_stock_firewall(&self) -> Result<()> {
        let rules = self.run_ok(&["pfctl", "-s", "rules"])?.stdout;
        let nat = self.run_ok(&["pfctl", "-s", "nat"])?.stdout;
        self.write_state("pf.asfound", &format!("# as-found ruleset (saved before stock restore)\n{nat}\n{rules}"))?;
        let allow = Allow { stock_pf_restore: true, ..Default::default() };
        let o = cmd::run(self.runner.as_ref(), &["pfctl", "-f", "/etc/pf.conf"], None, allow)?;
        if o.status != 0 {
            return Err(BackendError::Other(format!("pfctl -f /etc/pf.conf: {}", o.stderr.trim())));
        }
        Ok(())
    }

    fn ethernet_ports(&self) -> Vec<EthernetPort> {
        if !self.dynamic_store {
            return Vec::new();
        }
        let Ok(o) = self.run(&["networksetup", "-listnetworkserviceorder"]) else { return Vec::new() };
        let addrs = counters::ipv4_addrs();
        let shared = hotspot::sharing_devices();
        let mut out: Vec<EthernetPort> = Vec::new();
        for (service, hw, dev, _enabled) in parse::service_order(&o.stdout) {
            if !parse::is_ethernet_port(&hw, &dev) || out.iter().any(|p| p.ifname == dev) {
                continue;
            }
            out.push(EthernetPort {
                present: host::if_index(&dev).is_some(),
                ipv4: addrs.iter().find(|(n, _, _)| *n == dev).map(|(_, ip, p)| (*ip, *p)),
                shared: shared.contains(&dev),
                ifname: dev,
                service,
                hardware: hw,
            });
        }
        out
    }

    fn sharing_ports(&self) -> Vec<SharingPort> {
        if !self.dynamic_store {
            return Vec::new();
        }
        let Ok(o) = self.run(&["networksetup", "-listnetworkserviceorder"]) else { return Vec::new() };
        let mut ports: Vec<(String, String)> = parse::service_order(&o.stdout).into_iter().map(|(_, hw, dev, _)| (hw, dev)).collect();
        // ports macOS made no network service for (en3, en4) can be shared to as well
        if let Ok(o) = self.run(&["networksetup", "-listallhardwareports"]) {
            ports.extend(parse::hardware_ports(&o.stdout));
        }
        // the Thunderbolt sockets are offered as the one bridge they belong to
        let in_bridge = self.bridge("bridge0").map(|b| b.members).unwrap_or_default();
        list_sharing_ports(ports, &in_bridge, &self.wifi_ifname(), &hotspot::sharing_devices(), |dev| host::if_index(dev).is_some())
    }

    fn leads_to_router(&self, ifname: &str) -> bool {
        self.dynamic_store && refused_port(ifname, &self.wifi_if(), &counters::ipv4_addrs(), &sc::routers())
    }

    async fn set_internet_sharing(&self, on: bool, ports: &[String]) -> Result<HotspotApplied> {
        if !self.dynamic_store {
            return Err(BackendError::Unsupported("Internet Sharing in unit tests"));
        }
        if !on {
            tracing::info!("Internet Sharing: switching off");
            self.clear_state(SHARING_JOURNAL); // from here on "off" is the user's choice
            hotspot::set_sharing(false).map_err(BackendError::Other)?;
            return Ok(HotspotApplied { restarted: false, back_up: false });
        }
        // Share from TetherSource, never from a port or a phone interface that may vanish any moment.
        if let Err(e) = self.point_sharing_at_carrier() {
            tracing::warn!("pointing Internet Sharing at {CARRIER_NAME}: {e}");
            if let Some(src) = hotspot::sharing_source_device()
                && ports.contains(&src)
            {
                return Err(BackendError::Other(format!(
                    "{src} is the connection Internet Sharing shares from, so it can't also be shared to, and \
                     Lanloom could not switch it to {CARRIER_NAME} ({e}). Switch Routing on first."
                )));
            }
        }
        tracing::info!("Internet Sharing: to devices using {ports:?}");
        let was = self.sharing_bridges_now();
        hotspot::set_sharing_devices(ports).map_err(BackendError::Other)?;
        if !hotspot::sharing_enabled() {
            hotspot::set_sharing(true).map_err(BackendError::Other)?;
            self.clear_state(SHARING_JOURNAL);
            let back_up = wait_until(|| !self.sharing_bridges_now().is_empty(), 30).await;
            return Ok(HotspotApplied { restarted: true, back_up });
        }
        let (_went_down, back_up) = self.restart_sharing(&was).await?;
        Ok(HotspotApplied { restarted: true, back_up })
    }

    fn internet_sharing_on(&self) -> Option<bool> {
        self.dynamic_store.then(hotspot::sharing_enabled)
    }

    fn foreign_bridge(&self, name: &str) -> bool {
        self.dynamic_store && self.bridge(name).is_some_and(|b| is_foreign_bridge(&b, &self.shared_members(), &self.wifi_if()))
    }

    fn ethernet_uplinks(&self) -> Vec<EthernetUplink> {
        if !self.dynamic_store {
            return Vec::new();
        }
        let (addrs, routers) = (counters::ipv4_addrs(), sc::routers());
        let wifi = self.wifi_if();
        // (the list of ports costs a process: only when some cable is a candidate)
        if !routers.iter().any(|(i, _)| i.starts_with("en") && *i != wifi) {
            return Vec::new();
        }
        behind_a_router(self.ethernet_ports(), &addrs, &routers)
    }

    fn interface_index(&self, ifname: &str) -> Option<u32> {
        host::if_index(ifname)
    }

    fn wifi_uplink(&self) -> Option<WifiUplink> {
        if !self.dynamic_store {
            return None;
        }
        let wifi = self.wifi_if();
        counters::ipv4_addrs()
            .into_iter()
            .find(|(n, ip, _)| *n == wifi && !ip.is_link_local())
            .map(|(ifname, addr, prefix)| WifiUplink { ifname, addr, prefix })
    }

    fn bridge_clients(&self, bridge: &str) -> Option<Vec<LanClient>> {
        if !self.dynamic_store || bridge.is_empty() {
            return None;
        }
        let info = self.bridge(bridge)?;
        Some(
            info.cache
                .iter()
                .map(|(mac, via, left)| LanClient { mac: *mac, via: via.clone(), idle_secs: info.cache_timeout.saturating_sub(*left) })
                .collect(),
        )
    }

    fn arp_table(&self) -> Vec<(String, Ipv4Addr, [u8; 6])> {
        if !self.dynamic_store {
            return Vec::new();
        }
        self.run(&["arp", "-an"]).map(|o| parse::arp_an(&o.stdout)).unwrap_or_default()
    }

    fn interface_ipv4(&self, ifname: &str) -> Vec<(Ipv4Addr, u8)> {
        if !self.dynamic_store {
            return Vec::new();
        }
        counters::ipv4_addrs().into_iter().filter(|(n, _, _)| n == ifname).map(|(_, ip, p)| (ip, p)).collect()
    }

    fn lan_bridges(&self) -> Vec<(String, Ipv4Addr, u8)> {
        if !self.dynamic_store || !hotspot::sharing_enabled() {
            return Vec::new();
        }
        // Virtual machines create bridge1NN interfaces too: only Internet Sharing's own bridge counts — the one
        // holding its Wi-Fi access point (ap*) or a port selected in "To devices using".
        let (shared, wifi) = (self.shared_members(), self.wifi_if());
        let mut seen: Vec<String> = Vec::new();
        counters::sharing_bridges()
            .into_iter()
            .filter(|(name, _, _)| {
                if seen.contains(name) {
                    return false; // first address of each bridge
                }
                seen.push(name.clone());
                self.bridge(name).is_some_and(|b| is_sharing_bridge(&b, &shared, &wifi))
            })
            .collect()
    }

    fn usb_phones(&self) -> Vec<UsbPhone> {
        if !self.dynamic_store {
            return Vec::new();
        }
        crate::phone_link::discover::activate_all(&self.never_use);
        crate::phone_link::discover::phones()
            .into_iter()
            .map(|(serial, name, tethering)| UsbPhone { serial, name, tethering })
            .collect()
    }

    fn probe_lan(&self, bridge: &str, src: Ipv4Addr, targets: &[(Ipv4Addr, [u8; 6])]) -> Option<Vec<[u8; 6]>> {
        if !self.dynamic_store {
            return None; // unit tests: no live probing
        }
        match presence::arp_probe(
            bridge,
            src,
            targets,
            presence::TRIES,
            presence::SPACING,
        ) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("ARP probe on {bridge}: {e}");
                None
            }
        }
    }

    fn internet_reachable(&self, ifname: &str, servers: &[Ipv4Addr]) -> Option<bool> {
        if !self.dynamic_store || servers.is_empty() {
            return None; // unit tests: no live probing
        }
        // (443 as well: some networks take port 53 for themselves or block it)
        super::reach::any_answers(ifname, servers, &[53, 443], Duration::from_secs(5))
    }

    fn interface_bytes(&self, ifname: &str) -> Option<(u64, u64)> {
        counters::all().get(ifname).copied()
    }

    async fn hotspot_settings(&self) -> Result<Option<HotspotSettings>> {
        if !self.dynamic_store {
            return Ok(None); // unit tests: never read live system state
        }
        let h = hotspot::read();
        if h.is_none() {
            static TOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !TOLD.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let file = "/Library/Preferences/SystemConfiguration/com.apple.airport.preferences.plist";
                tracing::warn!(
                    "hotspot settings unreadable (SCError {}; file readable by this process: {:?})",
                    hotspot::last_sc_error(),
                    std::fs::read(file).map(|b| b.len()).map_err(|e| e.to_string())
                );
            }
        }
        Ok(h.map(|h| HotspotSettings {
            ssid: h.ssid,
            channel: h.channel,
            security: h.security,
            sharing_on: hotspot::sharing_enabled(),
        }))
    }

    async fn set_hotspot_settings(&self, s: &HotspotSettings, password: Option<&str>) -> Result<HotspotApplied> {
        if !self.dynamic_store {
            return Err(BackendError::Unsupported("hotspot settings in unit tests"));
        }
        // 1. password first: if the keychain refuses, nothing has changed yet.
        if let Some(pw) = password {
            hotspot::set_password(&self.wifi_ifname(), pw).map_err(BackendError::Other)?;
        }
        // 2. name / channel / security.
        let h = hotspot::Hotspot { ssid: s.ssid.clone(), channel: s.channel, security: s.security.clone() };
        if hotspot::read().as_ref() != Some(&h) {
            hotspot::write(&h).map_err(BackendError::Other)?;
        }
        // 3. Internet Sharing reads these when it starts: restart it once if it is on.
        if !hotspot::sharing_enabled() {
            return Ok(HotspotApplied { restarted: false, back_up: false });
        }
        tracing::info!("hotspot settings changed: restarting Internet Sharing once");
        let was = self.sharing_bridges_now();
        let (went_down, back_up) = self.restart_sharing(&was).await?;
        if !went_down {
            return Err(BackendError::Other(
                "Saved, but macOS did not restart Internet Sharing, so the hotspot still uses the old settings. Switch \
                 Internet Sharing off and on once from Lanloom's menu."
                    .into(),
            ));
        }
        Ok(HotspotApplied { restarted: true, back_up })
    }

    fn hold_awake(&self, reason: &str) -> Result<AwakeToken> {
        let id = power::assert_awake(reason).map_err(|code| BackendError::Os { op: "IOPMAssertionCreateWithName", code })?;
        let t = self.next.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut a) = self.awake.lock() {
            a.insert(t, id);
        }
        Ok(AwakeToken(t))
    }

    fn release_awake(&self, token: AwakeToken) -> Result<()> {
        let id = self.awake.lock().ok().and_then(|a| a.get(&token.0).copied());
        if let Some(id) = id {
            power::release(id).map_err(|code| BackendError::Os { op: "IOPMAssertionRelease", code })?;
            if let Ok(mut a) = self.awake.lock() {
                a.remove(&token.0);
            }
        }
        Ok(())
    }

    /// Acknowledge `WillSleep` (the watcher self-acks after 100 ms if this never comes).
    fn ack_sleep(&self, ack: SleepAckToken) -> Result<()> {
        if let Ok(a) = self.sleep_ack.lock()
            && let Some(a) = a.as_ref()
        {
            a.ack(ack.0);
        }
        Ok(())
    }

    fn airdrop_radio_up(&self) -> Option<bool> {
        if !self.dynamic_store {
            return None;
        }
        counters::if_flags(AWDL).map(|f| f & libc::IFF_UP as u32 != 0)
    }

    async fn pause_airdrop(&self) -> Result<()> {
        // Journal first (crash safety, like lid mode), then take the radio down. airportd may bring it back for
        // AirDrop / Handoff; the reconciler sees it up and pauses it again (rate-limited).
        self.write_state(AIRDROP_JOURNAL, AWDL)?;
        let o = self.run(&["ifconfig", AWDL, "down"])?;
        if o.status != 0 {
            if o.stderr.contains("does not exist") {
                return Err(BackendError::NotFound(AWDL.into()));
            }
            return Err(BackendError::Other(format!("ifconfig {AWDL} down → {}: {}", o.status, o.stderr.trim())));
        }
        Ok(())
    }

    async fn resume_airdrop(&self) -> Result<()> {
        let o = self.run(&["ifconfig", AWDL, "up"])?;
        // No such interface (Wi-Fi hardware gone): nothing to give back.
        if o.status != 0 && !o.stderr.contains("does not exist") {
            return Err(BackendError::Other(format!("ifconfig {AWDL} up → {}: {}", o.status, o.stderr.trim())));
        }
        self.clear_state(AIRDROP_JOURNAL);
        Ok(())
    }

    async fn enable_lid_mode(&self, spec: &LidModeSpec) -> Result<()> {
        // Journal first (crash safety, §5.5), then set.
        self.write_state("lid.journal", &format!("cutoff={}", spec.cutoff_percent))?;
        self.run_ok(&["pmset", "-a", "disablesleep", "1"]).map(|_| ())
    }

    async fn sleep_if_lid_closed(&self) -> Result<bool> {
        if !self.dynamic_store {
            return Ok(false);
        }
        // powerd re-evaluates the lid once sleep is allowed again; give it a moment
        tokio::time::sleep(Duration::from_secs(1)).await;
        let closed = oswatch::clamshell_closed() == Some(true);
        // false with an external display in use (closed-display mode): the Mac is in use, never sleep it then
        let lid_sleeps = oswatch::clamshell_causes_sleep() == Some(true);
        let idle = oswatch::user_idle().is_some_and(|d| d >= Duration::from_secs(60));
        if !(closed && lid_sleeps && idle) {
            return Ok(false);
        }
        tracing::info!("lid is closed and nothing keeps the Mac awake any more: sleeping now");
        self.run_ok(&["pmset", "sleepnow"])?;
        Ok(true)
    }

    async fn disable_lid_mode(&self) -> Result<()> {
        self.run_ok(&["pmset", "-a", "disablesleep", "0"])?;
        self.clear_state("lid.journal");
        Ok(())
    }

    async fn recover_from_crash(&self, resume: bool) -> Result<RecoveryReport> {
        let mut r = RecoveryReport::default();
        if self.read_state("lid.journal").is_some() {
            r.reverted_lid_mode = self.run_ok(&["pmset", "-a", "disablesleep", "0"]).is_ok();
            // kept after a failure: the next start and the 10-minute crash guard try again
            if r.reverted_lid_mode {
                self.clear_state("lid.journal");
            }
        }
        if self.read_state(AIRDROP_JOURNAL).is_some() {
            r.resumed_airdrop = self.resume_airdrop().await.is_ok();
        }
        let token = self.pf_token();
        if token.is_some() || self.read_state("pf.anchor").is_some() {
            let _ = self.run(&["pfctl", "-a", ANCHOR, "-F", "all"]);
            if let Some(t) = token {
                let _ = self.run(&["pfctl", "-X", &t]);
            }
            self.clear_state("pf.token");
            self.clear_state("pf.anchor");
            r.removed_stale_anchor = true;
        }
        if self.dynamic_store && sc::uplink_present() {
            r.removed_stale_uplink = sc::withdraw_uplink();
        }
        r.removed_stale_phone_link = host::sweep_stale(&self.state_dir).unwrap_or(false);
        if resume {
            // Routing resumes now: keep TetherSource (Internet Sharing's upstream) and the wired bridge membership as
            // they are; their journals stay valid for the next Stop.
            tracing::info!("recovery: resuming routing, TetherSource and wired members left as they are");
        } else if let Some(name) = self.read_state("carrier.journal") {
            r.disabled_stale_carrier =
                self.run_ok(&["networksetup", "-setnetworkserviceenabled", name.trim(), "off"]).is_ok();
            self.clear_state("carrier.journal");
        }
        if let Some(text) = self.read_state("wired.journal").filter(|_| !resume) {
            match serde_json::from_str::<WiredJournal>(&text) {
                Ok(j) => {
                    self.recover_wired(&j);
                    r.restored_wired_standalone = true;
                }
                Err(e) => tracing::warn!("unreadable wired journal ({e}); leaving the wired link as it is"),
            }
            self.clear_state("wired.journal");
        }
        if let Some(prev) = self.read_state("forwarding.prev") {
            let v = if prev.trim() == "1" { "net.inet.ip.forwarding=1" } else { "net.inet.ip.forwarding=0" };
            let _ = self.run(&["sysctl", "-w", v]);
            self.clear_state("forwarding.prev");
        }
        self.restore_redirect();
        Ok(r)
    }
}

/// Internet Sharing's own bridge: its access point, or a port selected in "To devices using", is a member.
/// The Wi-Fi's own interface does not count, although it is a port to select there: Internet Sharing uses its access point,
/// and a virtual machine may be bridged to the Wi-Fi.
fn is_sharing_bridge(b: &parse::BridgeInfo, shared: &[String], wifi: &str) -> bool {
    let vm = b.members.iter().any(|m| m.starts_with("vmenet"));
    b.members.iter().any(|m| m.starts_with("ap") || (!vm && m != wifi && shared.contains(m)))
}

/// Somebody else's bridge, a virtual machine's: it has members, and none is Internet Sharing's. (Internet Sharing's own is
/// empty for a moment while it starts.)
fn is_foreign_bridge(b: &parse::BridgeInfo, shared: &[String], wifi: &str) -> bool {
    !b.members.is_empty() && !is_sharing_bridge(b, shared, wifi)
}

/// The ports to offer in "To devices using": the ones System Settings offers, whatever they are called (a board on USB, an
/// Arduino UNO Q, is a network port named by its maker) and plugged in or not. Whatever is selected is always listed: it
/// can be unticked, and ticking another port does not silently drop it. A port that must not be shared to (a phone or a
/// router brings the internet in there) is refused with the reason when it is ticked, not hidden.
fn list_sharing_ports(
    ports: Vec<(String, String)>,
    in_bridge: &[String],
    wifi: &str,
    shared: &[String],
    present: impl Fn(&str) -> bool,
) -> Vec<SharingPort> {
    let mut out: Vec<SharingPort> = Vec::new();
    for (name, ifname) in ports {
        let selected = shared.contains(&ifname);
        let network = ifname.starts_with("en") || ifname.starts_with("bridge");
        if out.iter().any(|p| p.ifname == ifname) || !(selected || (network && !in_bridge.contains(&ifname))) {
            continue;
        }
        out.push(SharingPort { shared: selected, name, wifi: ifname == wifi, present: present(&ifname), ifname });
    }
    out.sort_by_key(|p| (!p.wifi, !p.present, p.name.clone(), p.ifname.clone()));
    out
}

/// A router is behind this port. One that is this Mac itself does not count: a port in the hotspot's network may get its
/// address from Internet Sharing.
fn leads_to_router(ifname: &str, addrs: &[(String, Ipv4Addr, u8)], routers: &[(String, Ipv4Addr)]) -> bool {
    routers.iter().any(|(i, r)| i == ifname && !r.is_unspecified() && !addrs.iter().any(|(_, a, _)| a == r))
}

/// A port that must not be shared to: a router or a tethering phone is behind it. Never the Wi-Fi: as a hotspot it leaves
/// the router's network (or runs an access point of its own), so the two networks never become one.
fn refused_port(ifname: &str, wifi: &str, addrs: &[(String, Ipv4Addr, u8)], routers: &[(String, Ipv4Addr)]) -> bool {
    ifname != wifi && leads_to_router(ifname, addrs, routers)
}

/// The wired ports with a router behind them.
fn behind_a_router(ports: Vec<EthernetPort>, addrs: &[(String, Ipv4Addr, u8)], routers: &[(String, Ipv4Addr)]) -> Vec<EthernetUplink> {
    ports
        .into_iter()
        .filter(|p| leads_to_router(&p.ifname, addrs, routers))
        .filter_map(|p| {
            let (addr, prefix) = p.ipv4.filter(|(a, _)| !a.is_link_local())?;
            Some(EthernetUplink { ifname: p.ifname, addr, prefix, shared: p.shared })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mac::cmd::RecordingRunner;

    fn backend() -> (MacBackend, Arc<RecordingRunner>, PathBuf) {
        let r = Arc::new(RecordingRunner::default());
        let dir = std::env::temp_dir().join(format!("lanloom-mac-{}-{}", std::process::id(), rand_suffix()));
        (MacBackend::with_runner(r.clone(), dir.to_string_lossy()).without_dynamic_store(), r, dir)
    }
    fn rand_suffix() -> u64 {
        // Unique per test even when parallel tests start in the same clock tick (they shared a state dir before).
        static N: AtomicU64 = AtomicU64::new(0);
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        t ^ (N.fetch_add(1, Ordering::Relaxed) << 48)
    }

    fn plan() -> FirewallPlan {
        FirewallPlan {
            uplink_guard: None,
            lan_ifname: "bridge100".into(),
            dns_redirect: None,
            nat: Some(NatSpec {
                ext_ifname: "feth0".into(),
                lan_cidrs: vec![(Ipv4Addr::new(192, 168, 2, 0), 24)],
                phone_net: Some((Ipv4Addr::new(10, 136, 188, 0), 24)),
                loop_guard: vec![],
                blocked: vec![],
                mac_shield: None,
            }),
        }
    }

    #[tokio::test]
    async fn firewall_hooks_missing_is_reported_not_forced() {
        let (b, r, _d) = backend();
        r.reply("pfctl -s rules", "pass all\n");
        r.reply("pfctl -s nat", "");
        assert!(matches!(b.apply_firewall(&plan()).await, Err(BackendError::FirewallHooksMissing)));
        assert!(!r.lines().iter().any(|l| l.contains("-f /etc/pf.conf")), "never automatic");
        let _ = std::fs::remove_dir_all(_d);
    }

    #[tokio::test]
    async fn firewall_apply_token_clear_cycle() {
        let (b, r, d) = backend();
        r.reply("pfctl -s rules", "anchor \"com.apple/*\" all\n");
        r.reply("pfctl -s nat", "nat-anchor \"com.apple/*\" all\nrdr-anchor \"com.apple/*\" all\n");
        r.reply("pfctl -E", "Token : 4242\n");
        b.apply_firewall(&plan()).await.unwrap();
        b.apply_firewall(&plan()).await.unwrap();
        let lines = r.lines();
        assert_eq!(lines.iter().filter(|l| *l == "pfctl -E").count(), 1, "one reference only");
        assert!(lines.iter().any(|l| l.starts_with("pfctl -a com.apple/400.lanloom -f - <<< ") && l.contains("nat on feth0")));
        b.clear_firewall().await.unwrap();
        assert!(r.lines().contains(&"pfctl -X 4242".to_string()));
        assert!(!r.lines().iter().any(|l| l == "pfctl -d" || l == "pfctl -F all"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn refused_firewall_load_is_an_error_and_a_disabled_pf_is_switched_on_again() {
        let (b, r, d) = backend();
        r.reply("pfctl -s rules", "anchor \"com.apple/*\" all\n");
        r.reply("pfctl -s nat", "nat-anchor \"com.apple/*\" all\nrdr-anchor \"com.apple/*\" all\n");
        r.reply("pfctl -E", "Token : 4242\n");
        r.reply("pfctl -s info", "Status: Enabled for 1 days\n");
        b.apply_firewall(&plan()).await.unwrap();
        r.fail("pfctl -a com.apple/400.lanloom -f -", 1);
        let e = b.apply_firewall(&plan()).await.unwrap_err();
        assert!(e.to_string().contains("loading the firewall rules"), "{e}");
        assert_eq!(r.lines().iter().filter(|l| *l == "pfctl -E").count(), 1);
        // loads again, but someone ran `pfctl -d` meanwhile
        r.reply("pfctl -a com.apple/400.lanloom -f -", "");
        r.reply("pfctl -s info", "Status: Disabled for 0 days\n");
        r.reply("pfctl -E", "Token : 5151\n");
        b.apply_firewall(&plan()).await.unwrap();
        assert!(r.lines().contains(&"pfctl -X 4242".to_string()), "the void reference is dropped");
        assert_eq!(b.pf_token().as_deref(), Some("5151"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_restart_of_sharing_cut_short_is_finished_and_the_users_off_is_respected() {
        assert_eq!(kick_step(true, false, false), KickStep::Restart);
        assert_eq!(kick_step(true, true, false), KickStep::Restart);
        assert_eq!(kick_step(true, false, true), KickStep::AlreadyUp);
        assert_eq!(kick_step(false, false, false), KickStep::LeaveOff, "the user's choice");
        assert_eq!(kick_step(false, true, false), KickStep::SwitchOn, "our own restart did not finish");
        assert_eq!(restart_age(None, 1000), None);
        assert_eq!(restart_age(Some("garbage"), 1000), None);
        assert_eq!(restart_age(Some("900\n"), 1000), Some(100));
        assert_eq!(restart_age(Some("1100"), 1000), Some(100), "clock corrected backwards");
        let (b, _r, d) = backend();
        assert!(!b.sharing_off_by_us());
        b.journal_sharing_restart().unwrap();
        assert!(b.sharing_off_by_us());
        b.write_state(SHARING_JOURNAL, &(unix_now() - SHARING_JOURNAL_MAX_AGE - 1).to_string()).unwrap();
        assert!(!b.sharing_off_by_us(), "too old: the user may have used the switch since");
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn an_unreadable_service_list_never_creates_a_second_tethersource() {
        let (b, r, d) = backend();
        let spec = CarrierSpec { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) };
        assert!(b.ensure_carrier(&spec).await.is_err());
        assert!(!r.lines().iter().any(|l| l.contains("-createnetworkservice")));
        let st = b.lan_status(&lan_mode(MemberAddrMode::KeepAddrWhileBridged)).await.unwrap();
        assert_ne!(st.upstream_carrier, CarrierHealth::Missing);
        r.reply("networksetup -listallnetworkservices", "An asterisk (*) denotes that a network service is disabled.\nWi-Fi\n");
        let st = b.lan_status(&lan_mode(MemberAddrMode::KeepAddrWhileBridged)).await.unwrap();
        assert_eq!(st.upstream_carrier, CarrierHealth::Missing, "really deleted");
        assert_eq!(b.ensure_carrier(&spec).await.unwrap().outcome, CarrierOutcome::Recreated);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn stock_restore_saves_asfound_first() {
        let (b, r, d) = backend();
        r.reply("pfctl -s rules", "pass all\n");
        b.restore_stock_firewall().await.unwrap();
        let l = r.lines();
        let save = l.iter().position(|x| x == "pfctl -s rules").unwrap();
        let load = l.iter().position(|x| x == "pfctl -f /etc/pf.conf").unwrap();
        assert!(save < load);
        assert!(std::fs::read_to_string(d.join("pf.asfound")).unwrap().contains("pass all"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn carrier_lifecycle_never_deletes() {
        let (b, r, d) = backend();
        let spec = CarrierSpec { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) };
        r.reply("networksetup -listallnetworkservices", "An asterisk (*) denotes that a network service is disabled.\nWi-Fi\n*TetherSource\n");
        r.reply("networksetup -getinfo TetherSource", "IP address: 172.20.42.42\n");
        let t = b.ensure_carrier(&spec).await.unwrap();
        assert_eq!(t.outcome, CarrierOutcome::Enabled);
        b.disable_carrier(&spec).await.unwrap();
        let l = r.lines();
        assert!(l.contains(&"networksetup -setnetworkserviceenabled TetherSource on".to_string()));
        assert!(l.contains(&"networksetup -setnetworkserviceenabled TetherSource off".to_string()));
        assert!(!l.iter().any(|x| x.contains("removenetworkservice")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn wired_mode_a_and_b() {
        let (b, r, d) = backend();
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n");
        let mut lan = LanSpec {
            bridge_ifname: "bridge100".into(),
            primary_cidr: (Ipv4Addr::new(192, 168, 2, 1), 24),
            legacy_alias: Some((Ipv4Addr::new(192, 168, 5, 2), 24)),
            wired_members: vec![WiredMember {
                ifname: "en11".into(),
                service_name: "Portncs 100Mbps".into(),
                standalone_addr: (Ipv4Addr::new(192, 168, 5, 2), 24),
                mode: MemberAddrMode::KeepAddrWhileBridged,
            }],
            wifi: None,
        };
        b.attach_wired(&lan).await.unwrap();
        assert!(r.lines().contains(&"ifconfig bridge100 addm en11".to_string()));
        assert!(!r.lines().iter().any(|l| l.contains("alias")), "mode B: no address move");
        let st = b.lan_status(&lan).await.unwrap();
        assert!(st.faults.contains(&LanFault::MemberMissing("en11".into())));
        lan.wired_members[0].mode = MemberAddrMode::MoveAddrToBridge;
        b.attach_wired(&lan).await.unwrap();
        b.restore_wired_standalone(&lan).await.unwrap();
        let l = r.lines();
        assert!(l.contains(&"networksetup -setnetworkserviceenabled Portncs 100Mbps off".to_string()));
        assert!(l.contains(&"ifconfig bridge100 alias 192.168.5.2/24".to_string()));
        assert!(l.contains(&"ifconfig bridge100 deletem en11".to_string()));
        assert!(l.contains(&"networksetup -setnetworkserviceenabled Portncs 100Mbps on".to_string()));
        assert!(!l.iter().any(|x| x.contains("destroy")));
        let _ = std::fs::remove_dir_all(d);
    }

    fn lan_mode(mode: MemberAddrMode) -> LanSpec {
        LanSpec {
            bridge_ifname: "bridge100".into(),
            primary_cidr: (Ipv4Addr::new(192, 168, 2, 1), 24),
            legacy_alias: Some((Ipv4Addr::new(192, 168, 5, 2), 24)),
            wired_members: vec![WiredMember {
                ifname: "en11".into(),
                service_name: "Portncs 100Mbps".into(),
                standalone_addr: (Ipv4Addr::new(192, 168, 5, 2), 24),
                mode,
            }],
            wifi: None,
        }
    }

    #[tokio::test]
    async fn crash_while_bridged_restores_en11_standalone_at_next_start() {
        let (b, r, d) = backend();
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n");
        b.attach_wired(&lan_mode(MemberAddrMode::MoveAddrToBridge)).await.unwrap();
        assert!(d.join("wired.journal").exists());
        // crash + reboot: bridge has en11; the service config is the user's (a /16 here) and en11 has no address yet
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n\tmember: en11 flags=3<>\n");
        r.reply("networksetup -getinfo Portncs 100Mbps", "Manual Configuration\nIP address: 192.168.5.2\nSubnet mask: 255.255.0.0\n");
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        let rep = b2.recover_from_crash(false).await.unwrap();
        assert!(rep.restored_wired_standalone);
        let l = r.lines();
        assert!(l.contains(&"ifconfig bridge100 deletem en11".to_string()));
        assert!(l.contains(&"ifconfig bridge100 -alias 192.168.5.2".to_string()));
        assert!(l.contains(&"networksetup -setnetworkserviceenabled Portncs 100Mbps on".to_string()));
        assert!(!l.iter().any(|x| x.contains("-setmanual")), "never rewrites the user's service config");
        assert!(!d.join("wired.journal").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn wired_recovery_keeps_an_intact_address_and_attach_is_idempotent() {
        let (b, r, d) = backend();
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n\tmember: en11 flags=3<>\n");
        b.attach_wired(&lan_mode(MemberAddrMode::KeepAddrWhileBridged)).await.unwrap();
        assert!(!r.lines().iter().any(|l| l.contains("addm")), "already a member: no addm");
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        b2.recover_from_crash(false).await.unwrap();
        let l = r.lines();
        assert!(l.contains(&"ifconfig bridge100 deletem en11".to_string()));
        assert!(!l.iter().any(|x| x.contains("-setmanual")), "service config untouched");
        assert!(!l.iter().any(|x| x.contains("-setnetworkserviceenabled")), "mode B never toggles the service");
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn unplugged_wired_adapter_is_absent_not_missing() {
        let (b, r, d) = backend();
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n");
        r.fail("ifconfig en11", 1);
        let lan = lan_mode(MemberAddrMode::KeepAddrWhileBridged);
        b.attach_wired(&lan).await.unwrap();
        assert!(!r.lines().iter().any(|l| l.contains("addm")), "nothing to add while unplugged");
        let st = b.lan_status(&lan).await.unwrap();
        assert_eq!(st.absent_members, vec!["en11".to_string()]);
        assert!(!st.faults.iter().any(|f| matches!(f, LanFault::MemberMissing(_))), "{:?}", st.faults);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn anchor_journaled_before_load_is_flushed_even_without_token() {
        let (b, r, d) = backend();
        r.reply("pfctl -s rules", "anchor \"com.apple/*\" all\n");
        r.reply("pfctl -s nat", "nat-anchor \"com.apple/*\" all\nrdr-anchor \"com.apple/*\" all\n");
        r.reply("pfctl -E", ""); // crash before a token is recorded
        assert!(b.apply_firewall(&plan()).await.is_err());
        assert!(d.join("pf.anchor").exists() && !d.join("pf.token").exists());
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        assert!(b2.recover_from_crash(false).await.unwrap().removed_stale_anchor);
        assert!(r.lines().contains(&"pfctl -a com.apple/400.lanloom -F all".to_string()));
        assert!(!d.join("pf.anchor").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn airdrop_pause_is_journaled_and_given_back_after_a_crash() {
        let (b, r, d) = backend();
        b.pause_airdrop().await.unwrap();
        assert!(d.join("airdrop.journal").exists());
        assert_eq!(r.lines().last().map(String::as_str), Some("ifconfig awdl0 down"));
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        assert!(b2.recover_from_crash(false).await.unwrap().resumed_airdrop);
        assert!(r.lines().contains(&"ifconfig awdl0 up".to_string()));
        assert!(!d.join("airdrop.journal").exists());
        // nothing paused: recovery leaves the radio alone
        let n = r.lines().len();
        MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store().recover_from_crash(false).await.unwrap();
        assert!(!r.lines()[n..].iter().any(|l| l.contains("awdl0")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn carrier_journaled_before_enable_and_disabled_on_recovery() {
        let (b, r, d) = backend();
        let spec = CarrierSpec { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) };
        r.reply("networksetup -listallnetworkservices", "An asterisk (*) denotes that a network service is disabled.\n*TetherSource\n");
        b.ensure_carrier(&spec).await.unwrap();
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        assert!(b2.recover_from_crash(false).await.unwrap().disabled_stale_carrier);
        let l = r.lines();
        assert_eq!(l.last().map(String::as_str), Some("networksetup -setnetworkserviceenabled TetherSource off"));
        assert!(!l.iter().any(|x| x.contains("removenetworkservice")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn restart_that_resumes_routing_keeps_tethersource_and_the_bridge() {
        let (b, r, d) = backend();
        let spec = CarrierSpec { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) };
        r.reply("networksetup -listallnetworkservices", "An asterisk (*) denotes that a network service is disabled.\n*TetherSource\n");
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n\tmember: en11 flags=3<>\n");
        b.ensure_carrier(&spec).await.unwrap();
        b.attach_wired(&lan_mode(MemberAddrMode::KeepAddrWhileBridged)).await.unwrap();
        let n = r.lines().len();
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        let rep = b2.recover_from_crash(true).await.unwrap();
        assert!(!rep.disabled_stale_carrier && !rep.restored_wired_standalone);
        let after = &r.lines()[n..];
        assert!(!after.iter().any(|l| l.contains("TetherSource off") || l.contains("deletem")), "{after:?}");
        assert!(d.join("carrier.journal").exists() && d.join("wired.journal").exists(), "journals kept for the next Stop");
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn icmp_redirects_are_put_back_on_stop_and_after_a_crash() {
        for crash in [false, true] {
            let (b, r, d) = backend();
            r.reply("sysctl -n net.inet.ip.redirect", "1\n");
            b.set_ip_forwarding(true).await.unwrap();
            if crash {
                let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
                b2.recover_from_crash(false).await.unwrap();
            } else {
                b.set_ip_forwarding(false).await.unwrap();
            }
            assert_eq!(r.lines().last().unwrap(), "sysctl -w net.inet.ip.redirect=1", "crash: {crash}");
            assert!(!d.join("redirect.prev").exists());
            let _ = std::fs::remove_dir_all(d);
        }
        // off before: left off
        let (b, r, d) = backend();
        r.reply("sysctl -n net.inet.ip.redirect", "0\n");
        b.set_ip_forwarding(true).await.unwrap();
        b.set_ip_forwarding(false).await.unwrap();
        assert!(!r.lines().contains(&"sysctl -w net.inet.ip.redirect=1".to_string()));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn lid_journal_then_crash_recovery_reverts() {
        let (b, r, d) = backend();
        b.enable_lid_mode(&LidModeSpec { cutoff_percent: 20 }).await.unwrap();
        assert!(d.join("lid.journal").exists());
        // simulate a crash: new backend over the same state dir
        let b2 = MacBackend::with_runner(r.clone(), d.to_string_lossy()).without_dynamic_store();
        let rep = b2.recover_from_crash(false).await.unwrap();
        assert!(rep.reverted_lid_mode);
        assert!(!d.join("lid.journal").exists());
        assert_eq!(r.lines().iter().filter(|l| *l == "pmset -a disablesleep 0").count(), 1);
        let _ = std::fs::remove_dir_all(d);
    }

    /// The service was never created (making it failed): there is nothing to switch off, and stopping must come to an end.
    #[tokio::test]
    async fn switching_off_a_carrier_that_does_not_exist_is_done() {
        let spec = CarrierSpec { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) };
        for (services, ok) in [
            ("An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nPortncs 100Mbps\n", true),
            ("An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nTetherSource\n", false), // it exists: a real failure
            ("", false),                                                                                        // the list cannot be read
        ] {
            let (b, r, d) = backend();
            r.fail("networksetup -setnetworkserviceenabled TetherSource off", 4);
            r.reply("networksetup -listallnetworkservices", services);
            assert_eq!(b.disable_carrier(&spec).await.is_ok(), ok, "{services:?}");
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn whose_bridge_it_is() {
        let b = |m: &[&str]| parse::BridgeInfo { members: m.iter().map(|s| s.to_string()).collect(), ..Default::default() };
        let shared = ["en0".to_owned(), "en7".to_owned()];
        for (members, sharing, foreign) in [
            (&["vmenet0"][..], false, true), // VMware, 26 December: bridge100
            (&["vmenet1", "vmenet2"], false, true),
            (&["vmenet3", "en0"], false, true), // … bridge102: a machine bridged to the Wi-Fi, which is ticked for sharing
            (&["vmenet3", "en7"], false, true),
            (&["en0"], false, true), // the hotspot's bridge has the access point, never the Wi-Fi itself
            (&["ap1"], true, false),
            (&["ap1", "en11"], true, false),
            (&["en7"], true, false),
            (&[], false, false), // Internet Sharing's, just being made
        ] {
            assert_eq!((is_sharing_bridge(&b(members), &shared, "en0"), is_foreign_bridge(&b(members), &shared, "en0")), (sharing, foreign), "{members:?}");
        }
    }

    /// The Mac of 31 December: an Arduino UNO Q on USB; adapters and a phone known from before.
    #[test]
    fn every_port_of_system_settings_is_offered() {
        let list = |shared: &[&str]| {
            let ports = [
                ("Wi-Fi", "en0"),
                ("V2437", "en8"),
                ("V2437", "en9"),
                ("Thunderbolt Bridge", "bridge0"),
                ("Ethernet Adapter (en5)", "en5"),
                ("UNO Q", "en13"),
                ("Loopback", "lo0"),
                ("io.tailscale.ipn.macsys", ""),
                // the hardware ports: some again, some without a service
                ("Ethernet Adapter (en3)", "en3"),
                ("UNO Q", "en13"),
                ("Thunderbolt 1", "en1"),
            ]
            .map(|(hw, dev)| (hw.to_owned(), dev.to_owned()));
            let shared: Vec<String> = shared.iter().map(|s| s.to_string()).collect();
            list_sharing_ports(ports.to_vec(), &["en1".into(), "en2".into()], "en0", &shared, |d| !["en8", "en9"].contains(&d))
        };
        let p = list(&["en13", "en9"]);
        assert_eq!(p.iter().map(|p| p.ifname.as_str()).collect::<Vec<_>>(), ["en0", "en3", "en5", "bridge0", "en13", "en8", "en9"]);
        assert_eq!(p.iter().filter(|p| p.shared).map(|p| p.ifname.as_str()).collect::<Vec<_>>(), ["en13", "en9"]);
        assert_eq!(p.iter().filter(|p| !p.present).map(|p| p.ifname.as_str()).collect::<Vec<_>>(), ["en8", "en9"]);
        assert!(list(&["en1"]).iter().any(|p| p.ifname == "en1" && p.shared), "selected: always listed");
    }

    #[test]
    fn ports_with_a_router_behind_them() {
        let port = |i: &str, ipv4: Option<[u8; 4]>, shared| EthernetPort {
            ifname: i.into(),
            service: i.into(),
            hardware: "USB 10/100 LAN".into(),
            present: true,
            ipv4: ipv4.map(|a| (Ipv4Addr::from(a), 24)),
            shared,
        };
        let ip = Ipv4Addr::new;
        let addrs = [("en11".to_owned(), ip(192, 168, 0, 107), 24), ("bridge100".to_owned(), ip(192, 168, 2, 1), 24)];
        let ports = vec![
            port("en4", Some([169, 254, 3, 4]), false), // a PC without DHCP: an address of its own making
            port("en5", None, false),
            port("en6", Some([192, 168, 5, 2]), false), // set by hand, no router
            port("en7", Some([192, 168, 2, 9]), false), // in the hotspot's network: the "router" is this Mac
            port("en10", Some([10, 0, 0, 5]), true),
            port("en11", Some([192, 168, 0, 107]), false),
        ];
        let routers = [
            ("en0".to_owned(), ip(192, 168, 0, 1)),
            ("en4".to_owned(), ip(169, 254, 0, 1)),
            ("en5".to_owned(), ip(192, 168, 0, 1)),
            ("en7".to_owned(), ip(192, 168, 2, 1)),
            ("en10".to_owned(), ip(10, 0, 0, 1)),
            ("en11".to_owned(), ip(192, 168, 0, 1)),
        ];
        let got = behind_a_router(ports, &addrs, &routers);
        assert_eq!(got.iter().map(|e| (e.ifname.as_str(), e.shared)).collect::<Vec<_>>(), [("en10", true), ("en11", false)]);
        assert_eq!((got[1].addr, got[1].prefix), (ip(192, 168, 0, 107), 24));
        // ticking a port: the same, whatever it is called, but the Wi-Fi may always become the hotspot
        for (port, refused) in [("en0", false), ("en11", true), ("en10", true), ("en7", false), ("en13", false)] {
            assert_eq!(refused_port(port, "en0", &addrs, &routers), refused, "{port}");
        }
    }

    #[tokio::test]
    async fn a_wired_port_never_joins_a_virtual_machines_bridge() {
        let (b, r, d) = backend();
        r.reply("ifconfig bridge100", "bridge100: flags=8a63<UP>\n\tmember: vmenet0 flags=3<LEARNING,DISCOVER>\n");
        let lan = lan_mode(MemberAddrMode::KeepAddrWhileBridged);
        assert!(b.attach_wired(&lan).await.is_err());
        assert!(b.repair_lan(&lan, RepairAction::ReAddMember("en11".into())).await.is_err());
        assert!(!r.lines().iter().any(|l| l.contains("addm")), "{:?}", r.lines());
        let _ = std::fs::remove_dir_all(d);
    }

    /// Given back, a port gets no hotspot rules any more: "only hotspot addresses may come in here" cut the port to the
    /// router off.
    #[tokio::test]
    async fn no_rules_for_a_port_that_was_given_back() {
        let (b, r, d) = backend();
        r.reply("ifconfig bridge100", "bridge100: flags=8863<UP>\n\tmember: ap1 flags=3<>\n");
        let lan = lan_mode(MemberAddrMode::KeepAddrWhileBridged);
        b.attach_wired(&lan).await.unwrap();
        assert_eq!(*b.wired.lock().unwrap(), ["en11"]);
        b.restore_wired_standalone(&lan).await.unwrap();
        assert!(b.wired.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(d);
    }
}
