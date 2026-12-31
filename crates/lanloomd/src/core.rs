//! The broker's single-threaded owner of state: lease, enabled flag, lid desire, supervisor.
//!
//! Routing runs whenever `enabled` (the menu's Routing toggle, persisted) is on and the user has not explicitly
//! stopped it ("Stop Sharing & Quit", persisted until the app is opened again). It does NOT depend on the app being
//! alive: a missed heartbeat, an app crash or no app at all (boot before login) never tears the network down. Every
//! teardown disables TetherSource, which makes macOS stop Internet Sharing, so only the user may cause one. The lease
//! now only decides which app instance may change settings.
//!
//! With Routing off, the power-cut backup (a setting, off by default) may run it for the length of a power cut; that
//! is never written to the persisted `enabled`.
//!
//! Event-driven (M6): a reconcile pass runs on a state-changing IPC request, an OS event (debounced), a phone-link
//! state change, the lease deadline, a data-plane restart deadline, wake, and a 60 s safety tick (pf intact, power
//! sanity) — never on a fixed short poll. Heartbeats only refresh the lease.

use std::path::PathBuf;
use std::sync::Arc;

use std::time::Duration;

use platform::{PlatformBackend, PlatformEvent, PowerEvent};
use router_core::backup::{self, Backup};
use router_core::follow::{self, Follow};
use router_core::config::UplinkSource;
use router_core::ipc::{ErrorCode, PROTOCOL_VERSION, Request, Response, Status};
use router_core::lease::{ConnId, Lease, LeaseError};
use router_core::lid::{HeatFilter, PowerFacts};
use router_core::supervisor::{DataPlane, Supervisor};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

pub enum CoreMsg {
    Request { conn: ConnId, req: Request, reply: oneshot::Sender<Response> },
    Disconnected(ConnId),
}

pub type PowerFn = Box<dyn Fn() -> PowerFacts + Send>;

/// Belt-and-braces pass (pf tamper has no notification; power facts re-read).
pub const SAFETY_TICK: Duration = Duration::from_secs(60);
/// OS events come in bursts (one interface change touches several keys): coalesce them.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

pub struct Core<B: PlatformBackend, D: DataPlane> {
    sup: Supervisor<B, D>,
    lease: Lease,
    enabled: bool,
    /// The user chose "Stop Sharing & Quit"; cleared when the app connects again.
    stopped: bool,
    lease_seen: bool,
    /// Last sign the hotspot is used (a device on it, sharing started, the lid opened, the battery took over):
    /// on battery the Mac may sleep once it has been quiet for `idle_sleep_minutes`.
    last_activity: tokio::time::Instant,
    /// Facts the activity clock follows (edges reset it).
    was_run: bool,
    /// When routing last started.
    run_since: tokio::time::Instant,
    was_on_ac: Option<bool>,
    /// When a battery-powered Mac stops being kept awake (wakes the loop then).
    awake_deadline: Option<tokio::time::Instant>,
    heat: HeatFilter,
    backup: Backup,
    /// Setting "Stop the hotspot without internet".
    follow: Follow,
    internet: router_core::internet::Internet,
    /// `BACKUP_MARK` was last written then, with this content (`None`: there is none).
    backup_marked: Option<(tokio::time::Instant, &'static str)>,
    /// Wall clock at the last `WillSleep` (the monotonic clock stands still during sleep).
    slept_at: Option<std::time::SystemTime>,
    state_dir: PathBuf,
    power: PowerFn,
    events: broadcast::Sender<Status>,
    last: Option<Status>,
    phone_macs: Vec<[u8; 6]>,
    leases_path: String,
    /// Per-device choices (blocked, custom names), persisted in `devices.json`.
    devices: router_core::devices::DevicePrefs,
    leases: Vec<router_core::leases::LeaseEntry>,
    hotspot: Option<router_core::hotspot::HotspotView>,
    meter: router_core::usage::Meter,
    meter_at: Option<tokio::time::Instant>,
    meter_samples: u32,
    notifier: router_core::notify::Notifier,
    presence: router_core::presence::Presence,
    probe_inflight: bool,
    /// Last logged probe mode (Some(true) = ARP probing works).
    probe_mode: Option<bool>,
    data_warning_mb: u64,
    phones: Vec<platform::UsbPhone>,
    ethernet_ports: Vec<platform::EthernetPort>,
    sharing_ports: Vec<platform::SharingPort>,
    sharing_on: Option<bool>,
    /// A sharing change runs in the background (Internet Sharing restarts); its result arrives on `sharing_rx`.
    sharing_applying: bool,
    sharing_error: Option<String>,
    sharing_tx: mpsc::Sender<Result<platform::HotspotApplied, String>>,
    sharing_rx: Option<mpsc::Receiver<Result<platform::HotspotApplied, String>>>,
    probe_asked: Vec<[u8; 6]>,
    local_names: Vec<(String, std::net::Ipv4Addr)>,
    /// (mac, ip) from the ARP table (fixed-address devices), refreshed with each presence probe.
    arp: Vec<([u8; 6], std::net::Ipv4Addr)>,
    probe_answered: String,
}

/// Live speed sampling period (counters only; no reconcile).
pub const METER_TICK: Duration = Duration::from_secs(2);
/// In the state dir while the power-cut backup shares, touched every so often: a broker that restarts goes on with it.
const BACKUP_MARK: &str = "backup_active";
/// Routing that started this recently counts as sharing for staying awake, whether the hotspot is up yet or not.
const STARTING: Duration = Duration::from_secs(120);
const BACKUP_MARK_EVERY: Duration = Duration::from_secs(30);
/// Usage is saved at most this often (and at shutdown).
const METER_SAVE_EVERY: u32 = 30;
/// How often the phones on USB are listed for the app while none is connected (in samples): there is no event for them.
const PHONES_EVERY: u32 = 3;

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn now() -> std::time::Instant {
    tokio::time::Instant::now().into_std()
}

impl<B: PlatformBackend, D: DataPlane> Core<B, D> {
    pub fn new(backend: Arc<B>, dataplane: D, mut cfg: router_core::config::Config, power: PowerFn, events: broadcast::Sender<Status>) -> Self {
        let state_dir = PathBuf::from(&cfg.ipc.state_dir);
        let (sharing_tx, sharing_rx) = mpsc::channel(1);
        // Settings window choices (validated on save; an invalid file is ignored) override the config file.
        let saved = router_core::settings::Settings::load(&state_dir.join("settings.json"));
        if let Some(s) = &saved {
            s.apply_to(&mut cfg);
        }
        let data_warning_mb = saved.as_ref().map(|s| s.daily_data_warning_mb).unwrap_or(0);
        // The user's choice from the menu (Advanced ▸ Phone Link Engine) overrides the config file.
        match std::fs::read_to_string(state_dir.join("engine_placement")).as_deref().map(str::trim) {
            Ok("broker") => cfg.phone.engine_placement = platform::EnginePlacement::Broker,
            Ok("dataplane") => cfg.phone.engine_placement = platform::EnginePlacement::Dataplane,
            _ => {}
        }
        let enabled = match std::fs::read_to_string(state_dir.join("enabled")).as_deref().map(str::trim) {
            Ok("0") => false,
            Ok("1") => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true, // a new install
            // damaged: a hotspot that starts by itself (and takes the Mac's Wi-Fi) is the worse surprise
            other => {
                tracing::warn!("the saved Routing switch is unreadable ({other:?}): off");
                false
            }
        };
        let stopped = state_dir.join("stopped").exists();
        let mut backup = Backup::default();
        let mark = std::fs::metadata(state_dir.join(BACKUP_MARK)).and_then(|m| m.modified()).ok();
        if mark.is_some_and(|t| t.elapsed().is_ok_and(|age| age < backup::RESUME_WITHIN)) {
            let was = std::fs::read_to_string(state_dir.join(BACKUP_MARK)).unwrap_or_default();
            tracing::info!("a power cut was going on until just now ({}): going on", was.trim());
            backup.resume(tokio::time::Instant::now(), was.trim());
        }
        let phone_macs = cfg.loop_guard.phone_wifi_macs.iter().filter_map(|m| router_core::config::parse_mac(m)).collect();
        let leases_path = cfg.ipc.bootpd_leases.clone();
        let devices = router_core::devices::DevicePrefs::load(&state_dir.join("devices.json"));
        let mut notifier = router_core::notify::Notifier::new(devices.seen.clone());
        notifier.set_data_warning_mb(data_warning_mb);

        let meter = router_core::usage::Meter::new(router_core::usage::Usage::load(&state_dir.join("usage.json")));
        Self {
            sup: Supervisor::new(backend, dataplane, cfg),
            lease: Lease::new(),
            enabled,
            stopped,
            lease_seen: false,
            last_activity: tokio::time::Instant::now(),
            was_run: false,
            run_since: tokio::time::Instant::now(),
            was_on_ac: None,
            awake_deadline: None,
            heat: HeatFilter::default(),
            backup,
            follow: Follow::default(),
            internet: Default::default(),
            backup_marked: mark.map(|_| (tokio::time::Instant::now(), "")),
            slept_at: None,
            state_dir,
            power,
            events,
            last: None,
            phone_macs,
            leases_path,
            devices,
            leases: Vec::new(),
            hotspot: None,
            meter,
            meter_at: None,
            meter_samples: 0,
            notifier,
            presence: router_core::presence::Presence::default(),
            probe_inflight: false,
            probe_mode: None,
            data_warning_mb,
            phones: Vec::new(),
            ethernet_ports: Vec::new(),
            sharing_ports: Vec::new(),
            sharing_on: None,
            sharing_applying: false,
            sharing_error: None,
            sharing_tx,
            sharing_rx: Some(sharing_rx),
            probe_asked: Vec::new(),
            local_names: Vec::new(),
            arp: Vec::new(),
            probe_answered: String::new(),
        }
    }

    /// Tests: drive the supervisor directly (shutdown path).
    pub fn sup_mut(&mut self) -> &mut Supervisor<B, D> {
        &mut self.sup
    }

    pub fn status(&self) -> Status {
        let mut st = self.sup.status(self.enabled || self.backup.active(), self.lease.held(now()));
        st.backup = self.backup.view(tokio::time::Instant::now());
        st.waiting_for_source = self.follow.waiting();
        if self.internet.offline() && st.phone.is_some() {
            st.faults.push(router_core::faults::Fault::PhoneNoInternet);
        }
        st.hotspot = self.hotspot.clone();
        st.traffic = Some(self.meter.view(&crate::local_date()));
        st.notices = self.notifier.notices();
        st.settings = Some(router_core::settings::Settings::from_config(self.sup.config(), self.data_warning_mb));
        st.phones = self.phones.clone();
        st.ethernet_ports = self.ethernet_ports.clone();
        st.sharing_ports = self.sharing_ports.clone();
        st.sharing_on = self.sharing_on;
        st.sharing_applying = self.sharing_applying;
        st.sharing_error = self.sharing_error.clone();
        st.phone_name = self.sup.link_serial().map(|serial| {
            self.phones.iter().find(|p| p.serial == serial).map(|p| p.name.clone()).unwrap_or_else(|| serial.to_owned())
        });
        if st.lan.as_ref().is_some_and(|l| l.bridge_present) || !self.devices.blocked.is_empty() {
            let now = tokio::time::Instant::now();
            let presence = &self.presence;
            let cidrs = self.sup.lan_cidrs();
            let facts = self.lan_facts(&cidrs);
            st.devices = router_core::devices::list(self.sup.lan_clients(), &facts, &self.devices, &|m| presence.online(now, m, true));
        }
        st
    }

    async fn refresh_hotspot(&mut self) {
        self.sharing_on = self.sup.backend().internet_sharing_on();
        self.hotspot = match self.sup.backend().hotspot_settings().await {
            Ok(Some(h)) => Some(router_core::hotspot::HotspotView {
                ssid: h.ssid,
                channel: h.channel,
                security: h.security,
                sharing_on: h.sharing_on,
            }),
            _ => None,
        };
    }

    /// Validate everything before touching anything; the backend then writes the password first, the settings
    /// next and restarts Internet Sharing once.
    async fn set_hotspot(&mut self, ssid: String, channel: u32, security: String, password: Option<String>) -> Result<(), (ErrorCode, String)> {
        use router_core::hotspot as hs;
        let bad = |m: String| (ErrorCode::BadRequest, m);
        let cur = self.hotspot.clone().unwrap_or_default();
        hs::check_ssid(&ssid).map_err(bad)?;
        hs::check_channel(channel, cur.channel).map_err(bad)?;
        hs::check_security(&security, &cur.security).map_err(bad)?;
        if let Some(p) = &password {
            hs::check_password(p).map_err(bad)?;
        }
        let s = platform::HotspotSettings { ssid, channel, security, sharing_on: cur.sharing_on };
        let r = self.sup.backend().set_hotspot_settings(&s, password.as_deref()).await;
        self.refresh_hotspot().await;
        // it restarted Internet Sharing itself: the stall grace period starts over from here
        self.sup.hold_sharing_repair(false);
        match r {
            Ok(a) if a.restarted && !a.back_up => Err((
                ErrorCode::Internal,
                "Saved. Internet Sharing has not come back yet; Lanloom keeps restarting it on its own.".into(),
            )),
            Ok(a) => {
                tracing::info!("hotspot settings applied (sharing restarted: {})", a.restarted);
                Ok(())
            }
            Err(e) => Err((ErrorCode::Internal, e.to_string())),
        }
    }

    /// Internet Sharing on/off and "To devices using": only ports Lanloom listed are accepted.
    async fn set_sharing(&mut self, enabled: bool, mut ports: Vec<String>) -> Result<(), (ErrorCode, String)> {
        self.sharing_ports = self.sup.backend().sharing_ports();
        ports.sort();
        ports.dedup();
        if let Some(bad) = ports.iter().find(|p| !self.sharing_ports.iter().any(|s| &s.ifname == *p)) {
            return Err((ErrorCode::BadRequest, format!("{bad} is not a port Internet Sharing can share to.")));
        }
        if enabled && ports.is_empty() {
            return Err((ErrorCode::BadRequest, "Choose at least one port to share to, or switch Internet Sharing off.".into()));
        }
        if enabled {
            let new = ports.iter().filter(|p| !self.sharing_ports.iter().any(|s| s.ifname == **p && s.shared));
            self.refuse_routed(new.cloned())?;
        }
        if self.sharing_applying {
            return Err((ErrorCode::BadRequest, "Still applying the last change to Internet Sharing; try again in a moment.".into()));
        }
        // Internet Sharing takes 10–30 s to restart: do it in the background so status keeps flowing (the app shows
        // "applying" from `sharing_applying`) and other requests are not held up.
        self.sharing_applying = true;
        self.sharing_error = None;
        self.sup.hold_sharing_repair(true);
        let (b, tx) = (Arc::clone(self.sup.backend()), self.sharing_tx.clone());
        // only unplugged ports ticked: nothing can come up yet, and that is no error
        let plugged = self.sharing_ports.iter().any(|s| s.present && ports.contains(&s.ifname));
        tokio::spawn(async move {
            let r = b.set_internet_sharing(enabled, &ports).await.map_err(|e| e.to_string()).and_then(|a| {
                if enabled && plugged && a.restarted && !a.back_up {
                    Err("Internet Sharing has not come back yet; Lanloom keeps restarting it on its own.".into())
                } else {
                    Ok(a)
                }
            });
            let _ = tx.send(r).await;
        });
        Ok(())
    }

    /// The background sharing change finished.
    pub async fn sharing_done(&mut self, r: Result<platform::HotspotApplied, String>) {
        self.sharing_applying = false;
        self.sup.hold_sharing_repair(false);
        if let Err(e) = &r {
            tracing::warn!("Internet Sharing change: {e}");
        }
        self.sharing_error = r.err();
        self.sharing_ports = self.sup.backend().sharing_ports();
        self.sup.request_deep_check();
        self.tick().await;
    }

    /// Tests: wait for the background sharing change and apply its result.
    pub async fn finish_sharing(&mut self) {
        let Some(mut rx) = self.sharing_rx.take() else { return };
        if let Some(r) = rx.recv().await {
            self.sharing_done(r).await;
        }
        self.sharing_rx = Some(rx);
    }

    fn lan_facts<'a>(&'a self, cidrs: &'a [(std::net::Ipv4Addr, u8)]) -> router_core::devices::LanFacts<'a> {
        router_core::devices::LanFacts {
            leases: &self.leases,
            arp: &self.arp,
            subnet: Some(self.sup.config().lan.primary_cidr),
            lan_cidrs: cidrs,
        }
    }

    fn save_devices(&self) -> Result<(), (ErrorCode, String)> {
        self.devices
            .save(&self.state_dir.join("devices.json"))
            .map_err(|e| (ErrorCode::Internal, format!("saving device settings: {e}")))
    }

    fn persist_stopped(&self) {
        let p = self.state_dir.join("stopped");
        if !self.stopped {
            let _ = std::fs::remove_file(p);
        } else if let Err(e) = router_core::files::save(&p, b"1") {
            tracing::warn!("saving that Lanloom was stopped (after a restart of the Mac it would run again): {e}");
        }
    }

    /// Keep the Mac awake (and, with automatic lid mode, running with the lid closed) only while it is useful: see
    /// `lid::keep_awake`. On power without limit; on battery until no device has used the hotspot for the timeout.
    fn plan_awake(&mut self, run: bool) {
        let now = tokio::time::Instant::now();
        let st = self.status();
        let lan_up = st.lan.as_ref().is_some_and(|l| l.bridge_present);
        let starting = st.faults.iter().any(|f| matches!(f, router_core::faults::Fault::SharingStarting));
        // The backup counts from its first moment, before the hotspot is up: a closed Mac allowed to sleep in between
        // would be asleep for the whole power cut. (Not with Internet Sharing switched off: nothing would come up.)
        let switched_on = run && !self.was_run;
        if switched_on {
            self.run_since = now;
        }
        // The same when routing has just started: the first pass knows no hotspot yet, and the stay-awake of waiting for
        // the phone is over with it.
        let fresh = now.saturating_duration_since(self.run_since) < STARTING;
        let backup = (self.backup.active() || fresh) && self.sharing_on != Some(false);
        let sharing = run && (lan_up || starting || backup);
        let standby = self.sup.desired.standby;
        let p = self.sup.observed.power;
        // Only devices on the Wi-Fi hotspot count: a wired server (always answering) would otherwise keep a
        // battery-powered Mac awake for ever. On power there is no timeout anyway.
        let in_use = st.devices.iter().any(|d| d.online && !d.wired);
        let unplugged = self.was_on_ac == Some(true) && !p.on_ac;
        // Routing switched on (not a sharing restart: a wake or a repair must not buy a closed Mac another window)
        if in_use || switched_on || unplugged {
            self.last_activity = now;
        }
        self.was_run = run;
        self.was_on_ac = Some(p.on_ac);
        let power = self.sup.config().power.clone();
        // No idle limit in a power cut: phones doze for an hour and more, and a closed Mac that slept meanwhile could
        // not be woken by them. Down to the battery cutoff. (Standby has its own, shorter limits.)
        let idle = (power.idle_sleep_minutes > 0 && run && !self.backup.active())
            .then(|| Duration::from_secs(u64::from(power.idle_sleep_minutes) * 60));
        let quiet = now.saturating_duration_since(self.last_activity);
        let keep = router_core::lid::keep_awake(sharing || standby, p, power.lid_cutoff_percent, idle, quiet);
        if keep != self.sup.desired.keep_awake {
            tracing::info!(
                "keep awake: {} (sharing {sharing}, standby {standby}, on power {}, battery {:?}%, quiet {} min)",
                if keep { "on" } else { "off" },
                p.on_ac,
                p.battery_percent,
                quiet.as_secs() / 60
            );
        }
        self.awake_deadline = match idle {
            Some(t) if keep && !p.on_ac => Some(self.last_activity + t + Duration::from_millis(50)),
            _ => None,
        };
        self.sup.desired.keep_awake = keep;
        self.sup.desired.lid_mode = keep && power.auto_lid;
    }

    fn persist_enabled(&self) -> std::io::Result<()> {
        let (p, now) = (self.state_dir.join("enabled"), if self.enabled { "1" } else { "0" });
        if std::fs::read_to_string(&p).is_ok_and(|saved| saved == now) {
            return Ok(());
        }
        router_core::files::save(&p, now.as_bytes()).inspect_err(|e| tracing::warn!("saving the Routing switch: {e}"))
    }

    /// Should routing run now? Asks the power-cut backup too (it judges on facts of this very moment).
    fn plan_run(&mut self) -> bool {
        let now = tokio::time::Instant::now();
        let cfg = self.sup.config();
        let (source, keep_online) = (cfg.phone.uplink_source, cfg.phone.keep_mac_online);
        let armed = cfg.power.power_cut_backup && !self.enabled && !self.stopped && !matches!(source, UplinkSource::Wifi | UplinkSource::Ethernet);
        let facts = backup::Facts {
            armed,
            on_ac: self.sup.observed.power.on_ac,
            wifi: armed && self.sup.backend().wifi_uplink().is_some(),
            phone_up: matches!(self.sup.observed.phone, platform::PhoneLinkState::Up { .. }),
        };
        let was = self.backup.view(now);
        self.backup.observe(now, facts);
        let view = self.backup.view(now);
        if view != was {
            tracing::info!("power-cut backup: {was:?} -> {view:?} ({facts:?})");
        }
        self.mark_backup(now);
        let cfg = self.sup.config();
        let armed = cfg.phone.stop_without_source && self.enabled && !self.stopped && follow::applies(source);
        let facts = follow::Facts {
            armed,
            source: if self.wifi_serves_ports(source) {
                follow::Source::Up
            } else {
                router_core::reconcile::source_there(source, &self.sup.observed)
            },
            sharing: armed && !self.follow.armed() && (self.sup.desired.run || !self.sup.backend().lan_bridges().is_empty()),
            on_ac: self.sup.observed.power.on_ac,
        };
        let was = self.follow.waiting();
        self.follow.observe(now, facts);
        let waiting = self.follow.waiting();
        if waiting != was {
            tracing::info!("hotspot {} ({facts:?})", if waiting { "waits for a phone or a cable" } else { "no longer waits" });
        }
        let run = ((self.enabled && !waiting) || self.backup.active()) && !self.stopped;
        if run != self.sup.desired.run {
            tracing::info!(
                "routing {} (enabled: {}, stopped by the user: {}, waiting for a source: {waiting}, power-cut backup: {view:?})",
                if run { "starts" } else { "stops" },
                self.enabled,
                self.stopped
            );
        }
        self.sup.desired.run = run;
        // looking for the phone needs the link, whatever the setting says about normal times
        self.sup.desired.mac_online = keep_online || self.backup.pending() || waiting;
        self.sup.desired.standby = self.backup.standby(now) || (self.follow.standby(now) && self.sharing_on != Some(false));
        run
    }

    /// The Mac's own Wi-Fi is the source and only wired ports are shared: nobody needs the radio for a hotspot.
    fn wifi_serves_ports(&self, source: UplinkSource) -> bool {
        let mut shared = self.sharing_ports.iter().filter(|p| p.shared).peekable();
        source == UplinkSource::Auto && self.sup.observed.wifi.is_some() && shared.peek().is_some() && shared.all(|p| !p.wifi)
    }

    /// Keep `BACKUP_MARK` fresh during a power cut; remove it afterwards.
    fn mark_backup(&mut self, now: tokio::time::Instant) {
        let p = self.state_dir.join(BACKUP_MARK);
        if let Some(m) = self.backup.mark() {
            if self.backup_marked.is_none_or(|(t, was)| was != m || now.saturating_duration_since(t) >= BACKUP_MARK_EVERY) {
                let _ = std::fs::create_dir_all(&self.state_dir);
                if let Err(e) = std::fs::write(&p, m) {
                    tracing::warn!("writing {}: {e}", p.display());
                }
                self.backup_marked = Some((now, m));
            }
        } else if self.backup_marked.take().is_some() {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Refresh inputs, reconcile once, broadcast if anything changed.
    pub async fn tick(&mut self) {
        let power = self.heat.settle(tokio::time::Instant::now(), (self.power)());
        self.sup.set_power(power);
        if let Ok(text) = std::fs::read_to_string(&self.leases_path) {
            self.leases = router_core::leases::parse(&text);
        }
        if !self.phone_macs.is_empty() {
            self.sup.set_loop_guard_ips(router_core::leases::guarded_ips(&self.leases, &self.phone_macs));
        }
        let cidrs = self.sup.lan_cidrs();
        let blocked = router_core::devices::blocked_ips(&self.lan_facts(&cidrs), &self.devices);
        self.sup.set_blocked_ips(blocked);
        let shield = (!self.sup.config().lan.allow_lan_to_mac)
            .then(|| router_core::devices::wired_ips(self.sup.lan_clients(), &self.lan_facts(&cidrs)));
        self.sup.set_mac_shield(shield);
        self.refresh_hotspot().await;
        let held = self.lease.held(now());
        if self.lease_seen && !held {
            tracing::info!("the app stopped heartbeating (menu open, crashed or quit without stopping): routing continues");
        }
        self.lease_seen = held;
        let run = self.plan_run();
        self.plan_awake(run);
        self.sup.step().await;
        // The pass just read the phone and the bridge: a phone that came up starts the backup now, and a device that
        // joined counts now, not a pass later.
        let before = self.sup.desired.clone();
        let run = self.plan_run();
        self.plan_awake(run);
        if self.sup.desired != before {
            self.sup.step().await;
        }
        self.drop_routed_ports().await;
        // The device list was just refreshed: feed its traffic signal to presence before publishing, so a device
        // that just joined is never shown (or announced) as away for the moment until the next meter sample.
        self.observe_bridge_snapshot();
        self.publish();
    }

    /// Ports with a router behind them leave the settings: the supervisor keeps them out of the hotspot's network, but only
    /// as long as it runs, and after a power cut the Mac may be up before the router shows itself.
    async fn drop_routed_ports(&mut self) {
        let old = router_core::settings::Settings::from_config(self.sup.config(), self.data_warning_mb);
        let routed = self.sup.routed_ports().clone();
        let mut new = old.clone();
        new.wired_ports.retain(|p| !routed.contains(&p.ifname));
        if new == old {
            return;
        }
        if let Err(e) = new.save(&self.state_dir.join("settings.json")) {
            tracing::warn!("saving the settings without a port to a router: {e}"); // the next pass tries again
            return;
        }
        for p in old.wired_ports.iter().filter(|p| routed.contains(&p.ifname)) {
            tracing::warn!("settings: {} ({}) leads to a router, no longer one of the hotspot's ports", p.ifname, p.service_name);
            self.notifier.port_leads_to_router(&p.service_name, unix_ms());
        }
        self.sup.apply_settings(&new, router_core::settings::diff(&old, &new)).await;
    }

    /// Joining a port to the hotspot's network when a router is behind it would make one network out of two, each with
    /// its own DHCP server.
    fn refuse_routed(&self, ports: impl Iterator<Item = String>) -> Result<(), (ErrorCode, String)> {
        match ports.into_iter().find(|p| self.sup.backend().leads_to_router(p)) {
            Some(p) => Err((
                ErrorCode::BadRequest,
                format!("{p} is connected to a router or a tethering phone: it can bring this Mac the internet, but it cannot be a port of the hotspot."),
            )),
            None => Ok(()),
        }
    }

    /// The last pass's bridge list, timed from when it was read (re-feeding it never makes a device look newer).
    fn observe_bridge_snapshot(&mut self) {
        let clients: Vec<([u8; 6], u32)> = self.sup.lan_clients().iter().map(|c| (c.mac, c.idle_secs)).collect();
        self.presence.observe_bridge(self.sup.lan_clients_at(), &clients);
    }

    /// Broadcast the status to subscribers if anything visible changed.
    fn publish(&mut self) {
        let mut st = self.status();
        // name.lan for every device (custom or announced name) plus the user's names; pushed when it changes
        let user: Vec<(String, std::net::Ipv4Addr)> =
            self.sup.config().dns.local_records.iter().map(|r| (r.name.clone(), r.addr)).collect();
        let names = router_core::devices::local_names(&user, &st.devices);
        if names != self.local_names {
            tracing::info!("local names: {}", names.iter().map(|(n, ip)| format!("{n}.lan={ip}")).collect::<Vec<_>>().join(", "));
            self.local_names = names.clone();
            self.sup.set_local_names(names);
        }
        let unix_ms = unix_ms();
        if self.notifier.observe(&st, tokio::time::Instant::now(), unix_ms) {
            if let Some(n) = self.notifier.notices().last() {
                tracing::info!("notice: {} — {}", n.title, n.body);
            }
            st.notices = self.notifier.notices();
        }
        if self.notifier.take_seen_dirty() {
            self.devices.seen = self.notifier.seen.clone();
            let _ = self.save_devices();
        }
        let changed = match &self.last {
            Some(prev) => {
                let mut p = prev.clone();
                p.seq = st.seq;
                p != st
            }
            None => true,
        };
        if changed {
            st.seq = st.seq.max(1);
            let _ = self.events.send(st.clone());
            self.last = Some(st);
        }
    }

    /// Every minute, while the phone is the source: does anything come back from the internet through it?
    pub fn check_internet(&mut self, done: &mpsc::Sender<InternetResult>) {
        use platform::PhoneLinkState as P;
        let up = match &self.sup.observed.phone {
            P::Holding { .. } => return, // a USB blink: whatever was known stays
            P::Up { .. } => !matches!(self.sup.config().phone.uplink_source, UplinkSource::Wifi | UplinkSource::Ethernet),
            _ => false,
        };
        let servers = router_core::internet::targets(&self.sup.config().dns.upstreams);
        let ifname = self.sup.phone_ifname();
        if !self.internet.start(tokio::time::Instant::now(), up && ifname.is_some() && !servers.is_empty()) {
            return;
        }
        let (b, tx, ifname) = (Arc::clone(self.sup.backend()), done.clone(), ifname.unwrap_or_default());
        tokio::task::spawn_blocking(move || {
            let reached = b.internet_reachable(&ifname, &servers);
            let _ = tx.blocking_send(InternetResult { reached, received: b.interface_bytes(&ifname).map(|(rx, _)| rx) });
        });
    }

    pub fn internet_checked(&mut self, r: InternetResult) {
        if self.internet.done(tokio::time::Instant::now(), r.reached, r.received) {
            tracing::info!("the phone's internet: {}", if self.internet.offline() { "nothing comes back" } else { "back" });
            self.publish();
        }
    }

    /// Start an ARP presence probe of the hotspot's devices on a blocking thread (≈1 s); the answer comes back
    /// through `done` and is applied by `probe_done`. Never more than one in flight.
    pub fn start_probe(&mut self, done: &mpsc::Sender<ProbeResult>) {
        if self.probe_inflight {
            return;
        }
        let (bridge_net, prefix) = self.sup.config().lan.primary_cidr;
        let cidrs = self.sup.lan_cidrs();
        let facts = self.lan_facts(&cidrs);
        // probe devices on the hotspot subnet (leased or fixed-address); others follow the bridge list
        let targets: Vec<(std::net::Ipv4Addr, [u8; 6])> = self
            .sup
            .lan_clients()
            .iter()
            .filter_map(|c| facts.ip_of(&c.mac).map(|ip| (ip, c.mac)))
            .filter(|(ip, _)| {
                router_core::config::network(*ip, prefix) == router_core::config::network(bridge_net, prefix) && *ip != bridge_net
            })
            .collect();
        // Always run (even with nothing to ask): it also re-reads the bridge cache and the ARP table, which is how
        // a fixed-address device first gets an IP (and so becomes a target).
        self.probe_inflight = true;
        self.probe_asked = targets.iter().map(|(_, m)| *m).collect();
        let lan = &self.sup.config().lan;
        let (b, bridge, src, tx) = (Arc::clone(self.sup.backend()), lan.bridge.clone(), lan.primary_cidr.0, done.clone());
        tokio::task::spawn_blocking(move || {
            let answered = if targets.is_empty() { Some(Vec::new()) } else { b.probe_lan(&bridge, src, &targets) };
            let r = ProbeResult {
                answered,
                clients: b.bridge_clients(&bridge),
                arp: b.arp_table().into_iter().map(|(_, ip, mac)| (mac, ip)).collect(),
            };
            let _ = tx.blocking_send(r);
        });
    }

    pub fn probe_done(&mut self, r: ProbeResult) {
        self.probe_inflight = false;
        let ProbeResult { answered, clients: fresh, arp } = r;
        self.arp = arp;
        let now = tokio::time::Instant::now();
        if let Some(c) = &fresh {
            let v: Vec<([u8; 6], u32)> = c.iter().map(|c| (c.mac, c.idle_secs)).collect();
            self.presence.observe_bridge(now, &v);
        }
        let works = answered.is_some();
        if self.probe_mode != Some(works) {
            self.probe_mode = Some(works);
            if works {
                tracing::info!("device presence: ARP probing works (joins/leaves are detected within ~1 min)");
            } else {
                tracing::warn!("device presence: ARP probing unavailable; using the bridge list (leaves noticed only after ~20 min)");
            }
        }
        if let Some(a) = &answered {
            // per device: answered ARP? seconds since its last bridge traffic. Logged when it changes (the idle
            // value is bucketed so a quiet device does not log every round). Settles which signal is reliable.
            let clients = fresh.as_deref().unwrap_or(self.sup.lan_clients());
            let line = self
                .probe_asked
                .iter()
                .map(|m| {
                    let idle = clients.iter().find(|c| c.mac == *m).map(|c| c.idle_secs);
                    let bucket = match idle {
                        None => "gone".to_owned(),
                        Some(i) if i <= 5 => "<=5s".to_owned(),
                        Some(i) if i <= 30 => "<=30s".to_owned(),
                        Some(_) => ">30s".to_owned(),
                    };
                    format!("{}:{}/bridge {}", &router_core::devices::mac_str(m)[9..], if a.contains(m) { "arp" } else { "-" }, bucket)
                })
                .collect::<Vec<_>>()
                .join(" ");
            if self.probe_answered != line {
                tracing::info!("presence: {}/{} answered · {line}", a.len(), self.probe_asked.len());
                self.probe_answered = line;
            }
        }
        let asked = std::mem::take(&mut self.probe_asked);
        self.presence.observe_probe(now, &asked, answered.as_deref());
        self.presence.prune(now);
        self.publish();
    }

    /// One meter sample: interface counters → speed + today's usage. Never reconciles.
    pub fn meter_tick(&mut self) {
        self.observe_bridge_snapshot();
        let now = tokio::time::Instant::now();
        let secs = self.meter_at.map(|t| now.saturating_duration_since(t).as_secs_f64()).unwrap_or(0.0);
        self.meter_at = Some(now);
        let b = self.sup.backend();
        let phone = self.sup.phone_ifname().map(|n| (n.clone(), b.interface_bytes(&n)));
        let bridge_name = self.sup.config().lan.bridge.clone();
        let bridge = b.interface_bytes(&bridge_name);
        let sample = |c: Option<(u64, u64)>| c.map(|(rx, tx)| router_core::usage::Sample { rx, tx });
        let phone = phone.and_then(|(n, c)| sample(c).map(|s| (n, s)));
        // (publish runs every sample even when the numbers are unchanged: the notifier's 5 s settle timing relies
        // on being called regularly; publish only broadcasts real changes)
        let _ = self.meter.observe(
            &crate::local_date(),
            secs,
            phone.as_ref().map(|(n, s)| (n.as_str(), *s)),
            sample(bridge).map(|s| (bridge_name.as_str(), s)),
        );
        self.meter_samples = self.meter_samples.wrapping_add(1);
        if self.meter_samples.is_multiple_of(METER_SAVE_EVERY) {
            self.save_usage();
        }
        let connected = matches!(self.sup.observed.phone, platform::PhoneLinkState::Up { .. } | platform::PhoneLinkState::Holding { .. });
        let looking = (self.sup.desired.run || self.sup.desired.mac_online) && !connected;
        if looking && self.meter_samples.is_multiple_of(PHONES_EVERY) {
            self.list_phones();
        }
        self.publish();
    }

    fn save_usage(&mut self) {
        if self.meter.take_dirty()
            && let Err(e) = self.meter.usage.save(&self.state_dir.join("usage.json"))
        {
            tracing::warn!("saving data usage: {e}");
        }
    }

    pub async fn handle(&mut self, conn: ConnId, req: Request) -> Response {
        let t = now();
        let r = match req {
            Request::Hello { .. } => return Response::Hello { version: PROTOCOL_VERSION },
            Request::GetStatus | Request::Subscribe => return Response::Status(self.status()),
            Request::AcquireLease => self.lease.acquire(conn, t).map_err(lease_err).map(|()| {
                if self.stopped {
                    tracing::info!("app opened again: resuming routing");
                    self.stopped = false;
                    self.persist_stopped();
                }
            }),
            Request::Heartbeat => {
                // A heartbeat only extends the lease; reconcile only if it (re)starts one we had lost.
                let was = self.lease.held(t);
                return match self.lease.heartbeat(conn, t) {
                    Ok(()) => {
                        if !was {
                            self.tick().await;
                        }
                        Response::Ok
                    }
                    Err(e) => {
                        let (code, message) = lease_err(e);
                        Response::Error { code, message }
                    }
                };
            }
            Request::ReleaseLease => self.lease.release(conn).map_err(lease_err).map(|()| {
                // Explicit "Stop Sharing & Quit": the only app action that tears the network down.
                tracing::info!("stopped by the user (Stop Sharing & Quit)");
                self.backup.dismiss();
                self.stopped = true;
                self.persist_stopped();
            }),
            Request::SetEnabled { enabled } => {
                if self.enabled != enabled {
                    tracing::info!("routing switched {} from the menu", if enabled { "on" } else { "off" });
                }
                if !enabled {
                    self.backup.dismiss(); // not again before the power is back
                }
                self.enabled = enabled;
                if let Err(e) = self.persist_enabled() {
                    self.tick().await; // it does apply now
                    let on = if enabled { "on" } else { "off" };
                    let message = format!("Routing is {on}, but this could not be saved ({e}): a restart of the Mac undoes it.");
                    return Response::Error { code: ErrorCode::Internal, message };
                }
                Ok(())
            }
            Request::SetLidMode { enabled } => {
                // Older apps' menu switch: it now turns automatic lid mode on or off (a setting).
                let mut s = router_core::settings::Settings::from_config(self.sup.config(), self.data_warning_mb);
                s.auto_lid = enabled;
                self.set_settings(s).await
            }
            Request::Repair { action } => {
                tracing::info!("repair requested: {action:?}");
                self.sup.repair(action).await;
                Ok(())
            }
            Request::SetDeviceBlocked { mac, blocked } => match router_core::devices::parse_mac(&mac) {
                Some(m) => {
                    tracing::info!("device {} {}", router_core::devices::mac_str(&m), if blocked { "blocked" } else { "allowed" });
                    self.devices.set_blocked(&m, blocked);
                    self.save_devices()
                }
                None => Err((ErrorCode::BadRequest, format!("bad MAC address {mac:?}"))),
            },
            Request::SetDeviceName { mac, name } => match router_core::devices::parse_mac(&mac) {
                Some(m) => {
                    self.devices.set_name(&m, name.as_deref());
                    self.save_devices()
                }
                None => Err((ErrorCode::BadRequest, format!("bad MAC address {mac:?}"))),
            },
            Request::SetSettings { settings } => self.set_settings(settings).await,
            Request::SetEnginePlacement { placement } => {
                let name = match placement {
                    platform::EnginePlacement::Broker => "broker",
                    platform::EnginePlacement::Dataplane => "dataplane",
                };
                let _ = router_core::files::save(&self.state_dir.join("engine_placement"), name.as_bytes());
                self.sup.set_engine_placement(placement).await;
                Ok(())
            }
            Request::SetSharing { enabled, ports } => self.set_sharing(enabled, ports).await,
            Request::SetHotspot { ssid, channel, security, password } => {
                self.set_hotspot(ssid, channel, security, password.map(|p| p.0)).await
            }
            Request::RestoreStockFirewall { confirmed } => {
                if !confirmed {
                    Err((ErrorCode::NotConfirmed, "restore requires explicit confirmation".to_string()))
                } else {
                    self.sup.restore_stock_firewall().await.map_err(|e| (ErrorCode::Internal, e.to_string()))
                }
            }
        };
        match r {
            Ok(()) => {
                self.tick().await;
                Response::Ok
            }
            Err((code, message)) => Response::Error { code, message },
        }
    }

    pub async fn disconnected(&mut self, conn: ConnId) {
        self.lease.disconnected(conn, now());
    }

    /// An OS event. Sleep is acknowledged at once (never behind a reconcile: macOS waits for it); wake forces every
    /// applied fact to be re-asserted.
    pub async fn on_platform_event(&mut self, e: PlatformEvent) {
        tracing::info!("platform event: {e:?}");
        match e {
            PlatformEvent::Power(PowerEvent::WillSleep { ack }) => {
                let _ = self.persist_enabled();
                self.slept_at = Some(std::time::SystemTime::now());
                if let Err(err) = self.sup.backend().ack_sleep(ack) {
                    tracing::warn!("ack sleep: {err}");
                }
                tracing::info!("system will sleep (acknowledged)");
            }
            PlatformEvent::Power(PowerEvent::DidWake) => {
                tracing::info!("system woke: full re-assert");
                // unknown (no WillSleep seen, or the clock was set back): as if it had been long
                let slept = self.slept_at.take().and_then(|t| t.elapsed().ok()).unwrap_or(Duration::MAX);
                self.backup.after_wake(slept);
                self.follow.after_wake(tokio::time::Instant::now());
                self.notifier.after_wake(tokio::time::Instant::now());
                self.sup.after_wake();
                self.tick().await;
            }
            PlatformEvent::Power(PowerEvent::ClamshellChanged { closed }) => {
                if !closed {
                    // someone opened the lid: the Mac is in use, give the hotspot a fresh window
                    self.last_activity = tokio::time::Instant::now();
                    self.follow.lid_opened(self.last_activity);
                }
                self.tick().await;
            }
            PlatformEvent::FirewallTampered => {
                self.sup.request_deep_check();
                self.tick().await;
            }
            _ => self.tick().await,
        }
    }

    /// Refresh what the app shows of ports and phones: read-only, at start and on the safety tick.
    pub fn refresh_phones(&mut self) {
        self.ethernet_ports = self.sup.backend().ethernet_ports();
        self.sharing_ports = self.sup.backend().sharing_ports();
        self.list_phones();
    }

    fn list_phones(&mut self) {
        let never = self.sup.config().phone.never_use.clone();
        self.phones = self.sup.backend().usb_phones().into_iter().filter(|p| !never.contains(&p.serial)).collect();
    }

    async fn set_settings(&mut self, new: router_core::settings::Settings) -> Result<(), (ErrorCode, String)> {
        new.validate().map_err(|e| (ErrorCode::BadRequest, e))?;
        if self.sup.config().phone.never_use.contains(&new.usb_serial) {
            return Err((ErrorCode::BadRequest, format!("{} is on the never-use list.", new.usb_serial)));
        }
        let old = router_core::settings::Settings::from_config(self.sup.config(), self.data_warning_mb);
        if new.wired_ports != old.wired_ports {
            self.refuse_routed(new.wired_ports.iter().filter(|p| !old.wired_ports.contains(p)).map(|p| p.ifname.clone()))?;
            let real: Vec<(String, String)> =
                self.sup.backend().ethernet_ports().into_iter().map(|p| (p.ifname, p.service)).collect();
            router_core::settings::check_new_wired_ports(&old.wired_ports, &new.wired_ports, &real)
                .map_err(|e| (ErrorCode::BadRequest, e))?;
        }
        let changes = router_core::settings::diff(&old, &new);
        new.save(&self.state_dir.join("settings.json")).map_err(|e| (ErrorCode::Internal, format!("saving settings: {e}")))?;
        self.data_warning_mb = new.daily_data_warning_mb;
        self.notifier.set_data_warning_mb(new.daily_data_warning_mb);
        tracing::info!("settings saved ({changes:?})");
        self.sup.apply_settings(&new, changes).await;
        Ok(())
    }

    /// The 60 s safety pass.
    pub async fn safety_tick(&mut self) {
        self.refresh_phones();
        self.sup.request_deep_check();
        self.tick().await;
    }

    /// Main loop. On shutdown: stop routing (full teardown) and return.
    pub async fn run(mut self, mut rx: mpsc::Receiver<CoreMsg>, mut platform: mpsc::Receiver<PlatformEvent>, mut shutdown: watch::Receiver<bool>) {
        let mut safety = tokio::time::interval(SAFETY_TICK);
        let mut meter = tokio::time::interval(METER_TICK);
        let mut probe = tokio::time::interval(router_core::presence::PROBE_EVERY);
        probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let (probe_tx, mut probe_rx) = mpsc::channel::<ProbeResult>(2);
        let (net_tx, mut net_rx) = mpsc::channel::<InternetResult>(2);
        let mut sharing_rx = self.sharing_rx.take().unwrap_or_else(|| mpsc::channel(1).1);
        meter.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        safety.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut platform_open = true;
        let (mut phone, mut phone_gen) = (None, u64::MAX);
        let mut last_phone_try: Option<tokio::time::Instant> = None;
        loop {
            if self.sup.link_generation() != phone_gen {
                phone_gen = self.sup.link_generation();
                phone = self.sup.phone_watch();
            }
            let lease_deadline = self.lease.expires_at(now()).map(tokio::time::Instant::from_std);
            let dp_retry = self.sup.dataplane_retry_at();
            let sharing_retry = self.sup.sharing_retry_at();
            let awake_deadline = self.awake_deadline;
            let (backup_check, follow_check) = (self.backup.next_check(), self.follow.next_check());
            tokio::select! {
                m = rx.recv() => match m {
                    Some(CoreMsg::Request { conn, req, reply }) => {
                        let r = self.handle(conn, req).await;
                        let _ = reply.send(r);
                    }
                    Some(CoreMsg::Disconnected(c)) => self.disconnected(c).await,
                    None => break,
                },
                e = platform.recv(), if platform_open => match e {
                    Some(PlatformEvent::Power(p)) => self.on_platform_event(PlatformEvent::Power(p)).await,
                    Some(first) => {
                        tracing::info!("platform event: {first:?}");
                        // Coalesce a burst; power events inside it are still handled individually.
                        let mut deep = matches!(first, PlatformEvent::FirewallTampered);
                        let until = tokio::time::Instant::now() + DEBOUNCE;
                        while let Ok(Some(next)) = tokio::time::timeout_at(until, platform.recv()).await {
                            match next {
                                PlatformEvent::Power(p) => self.on_platform_event(PlatformEvent::Power(p)).await,
                                PlatformEvent::FirewallTampered => deep = true,
                                _ => {}
                            }
                        }
                        if deep {
                            self.sup.request_deep_check();
                        }
                        self.tick().await;
                    }
                    None => {
                        tracing::warn!("platform watchers stopped; relying on the safety tick");
                        platform_open = false;
                    }
                },
                r = changed(&mut phone) => {
                    if r {
                        self.tick().await;
                    } else {
                        // The link's engine is gone; the supervisor reopens it. Pace that (rare) path, and stop
                        // watching the dead channel until the link is replaced.
                        phone = None;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        self.tick().await;
                    }
                }
                _ = sleep_until(lease_deadline) => self.tick().await,
                _ = sleep_until(dp_retry) => self.tick().await,
                _ = sleep_until(sharing_retry) => self.tick().await,
                _ = sleep_until(awake_deadline) => self.tick().await,
                _ = sleep_until(backup_check) => self.tick().await,
                _ = sleep_until(follow_check) => self.tick().await,
                _ = safety.tick() => self.safety_tick().await,
                _ = meter.tick() => {
                    self.meter_tick();
                    self.check_internet(&net_tx);
                    let paced = last_phone_try.is_none_or(|t: tokio::time::Instant| t.elapsed() >= Duration::from_secs(5));
                    if self.sup.dataplane_died() {
                        self.tick().await;
                    } else if paced && self.sup.phone_waiting() {
                        tracing::info!("a phone is ready on USB: connecting");
                        last_phone_try = Some(tokio::time::Instant::now());
                        self.tick().await;
                    }
                }
                _ = probe.tick() => self.start_probe(&probe_tx),
                Some(r) = probe_rx.recv() => self.probe_done(r),
                Some(r) = net_rx.recv() => self.internet_checked(r),
                Some(r) = sharing_rx.recv() => self.sharing_done(r).await,
                _ = stop_asked(&mut shutdown) => break,
            }
        }
        tracing::info!("broker stopping: tearing down");
        self.save_usage();
        self.enabled = false;
        // full teardown, the Mac's own uplink included, and never a sleep (a restart or shutdown is under way)
        self.sup.begin_shutdown();
        self.sup.step().await;
    }
}

/// An internet check's result (from a blocking thread).
#[derive(Debug, Clone, Copy)]
pub struct InternetResult {
    pub reached: Option<bool>,
    /// Bytes received through the phone so far.
    pub received: Option<u64>,
}

/// A presence round's result (from a blocking thread).
#[derive(Debug, Default)]
pub struct ProbeResult {
    /// Who answered ARP; `None` = probing unavailable.
    pub answered: Option<Vec<[u8; 6]>>,
    /// The bridge cache as read just now.
    pub clients: Option<Vec<platform::LanClient>>,
    /// The ARP table (mac, ip).
    pub arp: Vec<([u8; 6], std::net::Ipv4Addr)>,
}

/// Resolves when the phone link's state changes (`true`), or its sender is gone (`false`); pends without a link.
async fn changed(rx: &mut Option<watch::Receiver<platform::PhoneLinkState>>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Resolves when the broker is asked to stop. Never, if nobody can ask (the signal handler could not be installed): it
/// goes on routing then, and does not spin.
async fn stop_asked(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn sleep_until(t: Option<tokio::time::Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

fn lease_err(e: LeaseError) -> (ErrorCode, String) {
    match e {
        LeaseError::HeldByOther => (ErrorCode::LeaseHeld, e.to_string()),
        LeaseError::NotHolder => (ErrorCode::NotLeaseHolder, e.to_string()),
    }
}
