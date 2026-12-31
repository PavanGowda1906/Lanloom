//! Executes reconciler plans against a `PlatformBackend` (generic, static dispatch). Tested against backend-fake.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use platform::{
    AwakeToken, BackendError, FirewallPlan, LidModeSpec, NatSpec, PhoneLinkHandle, PhoneLinkState, PlatformBackend,
    RepairAction, UplinkSpec, UplinkToken,
};

use crate::config::Config;
use crate::faults::RouterState;
use crate::ipc::{LanView, PhoneStatus, PowerView, RepairKind, Status, WiredView};
use crate::lid::PowerFacts;
use crate::reconcile::{self, Action, Applied, Desired, Observed, Plan};

/// Result of `DataPlane::ensure`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DpOutcome {
    /// The data-plane process runs (with the phone-link engine when it was given link fds).
    pub running: bool,
    /// DNS port actually bound (53, or the fallback port needing an `rdr`); `None` = not serving DNS yet.
    pub dns_port: Option<u16>,
    pub error: Option<String>,
}

/// Link fds for a (re)spawn: called only when the data plane actually starts a new process.
pub type LinkFds<'a> = dyn FnMut() -> std::io::Result<Vec<platform::PlatformFd>> + 'a;

/// Data-plane control (the daemon spawns/stops `lanloom-dataplane`; tests use a fake).
pub trait DataPlane: Send {
    /// Make sure the data plane runs: DNS when its address can be bound now, plus the phone-link engine when
    /// `link_fds` yields fds (§7 Q6 `Dataplane` placement). DNS that cannot bind yet (Internet Sharing off → no
    /// 192.168.2.1) must never keep the engine down: the process then runs without DNS, and a later call restarts
    /// it with DNS once the address exists.
    fn ensure(&mut self, link_fds: &mut LinkFds<'_>) -> DpOutcome;
    fn stop(&mut self);
    /// False once a started process has exited on its own (crash). In-process fakes are always alive.
    fn alive(&mut self) -> bool {
        true
    }
    /// The phone's DHCP DNS changed (forwarder fallback, §7 Q1).
    fn set_phone_dns(&mut self, _servers: Vec<Ipv4Addr>) {}
    /// Settings changed the DNS servers / phone-DNS fallback (live, no restart).
    fn set_dns(&mut self, _upstreams: Vec<Ipv4Addr>, _phone_fallback: bool) {}
    /// The LAN subnets allowed to use DNS changed (live).
    fn set_allowed(&mut self, _nets: Vec<(Ipv4Addr, u8)>) {}
    /// Local names (`name.lan`) changed (live, no restart).
    fn set_local_names(&mut self, _records: Vec<(String, Ipv4Addr)>) {}
    /// The phone link the engine must drive (the resolved phone), for `Dataplane` placement. Set before `ensure`.
    fn set_link_spec(&mut self, _spec: Option<platform::PhoneLinkSpec>) {}
    /// Serve DNS (routing on) or carry only the phone-link engine (routing off, the Mac online through the phone:
    /// nothing listens on port 53 then). Takes effect at the next `ensure` (one engine re-open when it changes).
    fn set_dns_wanted(&mut self, _on: bool) {}
}

/// Why no phone link can be opened right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoPhone {
    Absent,
    TetheringOff,
}

/// Data-plane restart backoff after crashes in quick succession (a crash loop must not spin the broker).
pub fn dataplane_backoff(consecutive_crashes: u32) -> Duration {
    match consecutive_crashes {
        0 | 1 => Duration::ZERO,
        n => Duration::from_secs(1u64 << (n - 2).min(6)).min(Duration::from_secs(60)),
    }
}
const DP_STABLE_AFTER: Duration = Duration::from_secs(30);
/// Minimum spacing of drift repairs outside deep passes.
pub const REPAIR_MIN_INTERVAL: Duration = Duration::from_secs(30);
/// Internet Sharing switched on but not running is restarted only after it has stayed down this long: it takes
/// 10–30 s to start after any change (ours, System Settings', a wake), and restarting it then would only delay it.
pub const SHARING_GRACE: Duration = Duration::from_secs(25);
/// After this many restarts in a row that did not bring it back, the failure is shown as an error (still retried).
pub const SHARING_KICKS_BEFORE_ERROR: u32 = 3;
/// A restarted Internet Sharing counts as fixed only after running this long: one that comes up and dies again
/// within seconds (2026-12-21: up 14 s, then its upstream vanished) keeps its restart count, so the backoff grows.
pub const SHARING_STABLE_AFTER: Duration = Duration::from_secs(120);

/// Wait after the nth restart of a stalled Internet Sharing before the next one: 45 s, 90 s, 3 min, 5 min, then
/// every 10 min. Each restart drops the hotspot for a moment, so a sharing that will not stay up is not hammered.
pub fn sharing_restart_backoff(kicks: u32) -> Duration {
    match kicks {
        0 | 1 => Duration::from_secs(45),
        2 => Duration::from_secs(90),
        3 => Duration::from_secs(180),
        4 => Duration::from_secs(300),
        _ => Duration::from_secs(600),
    }
}

/// Restarts of an Internet Sharing that is switched on but not running.
#[derive(Debug, Default)]
struct SharingKick {
    /// When it was first seen switched on but not running (cleared when it runs or is switched off).
    stalled_since: Option<Instant>,
    /// Restarts since it last ran stably (SHARING_STABLE_AFTER).
    kicks: u32,
    /// Running again after restarts, since when (the count is cleared once it has run long enough).
    up_since: Option<Instant>,
    next: Option<Instant>,
    /// A sharing change requested by the user is being applied: do not restart it under that change.
    hold: bool,
    /// Skip the grace period once (Repair Connections).
    force: bool,
}

pub struct Supervisor<B: PlatformBackend, D: DataPlane> {
    backend: Arc<B>,
    dataplane: D,
    cfg: Config,
    pub desired: Desired,
    pub observed: Observed,
    pub applied: Applied,
    link: Option<B::PhoneLink>,
    /// Serial of the phone the open link drives.
    link_serial: Option<String>,
    /// `lan.bridge` was empty in the config: follow Internet Sharing's live bridge and subnet.
    auto_bridge: bool,
    uplink: Option<UplinkToken>,
    /// Normally one; more only while giving one back fails.
    awake: Vec<AwakeToken>,
    dns_port: u16,
    last: Option<Plan>,
    seq: u64,
    /// Expensive checks (pf) only on the safety tick, wake, repair and the first pass.
    deep_check: bool,
    dp_started_at: Option<Instant>,
    dp_crashes: u32,
    dp_backoff_until: Option<Instant>,
    dp_restarts: u32,
    lan: Option<LanView>,
    /// Bumped whenever `link` is replaced (open/close), so watchers re-subscribe exactly once per link.
    link_gen: u64,
    /// Re-run the idempotent apply calls for everything in `applied` on the next pass (wake, repair). `applied`
    /// itself is never cleared for this: it is the record of what Stop must undo.
    reassert: bool,
    lan_clients: Vec<platform::LanClient>,
    lan_clients_at: Instant,
    /// Last attempt of each repeatable repair action (rate limit: our own writes fire OS events → next pass).
    last_repair: std::collections::HashMap<&'static str, (Instant, u64)>,
    sharing_kick: SharingKick,
    /// The broker is stopping (full teardown): never put the Mac to sleep then.
    shutting_down: bool,
    /// Wired ports of the settings that turned out to have a router behind them. Never joined to the hotspot's network
    /// again, also while the router is silent (a power cut), until the ports are set anew.
    routed: std::collections::BTreeSet<String>,
    /// The number of the interface the hotspot's traffic goes out of, when the rules were loaded: they name it.
    rules_index: Option<u32>,
}

impl<B: PlatformBackend, D: DataPlane> Supervisor<B, D> {
    pub fn new(backend: Arc<B>, dataplane: D, mut cfg: Config) -> Self {
        let auto_bridge = cfg.lan.bridge.is_empty();
        if auto_bridge {
            cfg.lan.bridge = "bridge100".into(); // Internet Sharing's usual bridge until the live one is seen
        }
        Self {
            backend,
            dataplane,
            cfg,
            desired: Desired::default(),
            observed: Observed::default(),
            applied: Applied::default(),
            link: None,
            link_serial: None,
            auto_bridge,
            uplink: None,
            awake: Vec::new(),
            dns_port: 53,
            last: None,
            seq: 0,
            deep_check: true,
            dp_started_at: None,
            dp_crashes: 0,
            dp_backoff_until: None,
            dp_restarts: 0,
            lan: None,
            link_gen: 0,
            reassert: false,
            lan_clients: Vec::new(),
            lan_clients_at: Instant::now(),
            last_repair: std::collections::HashMap::new(),
            sharing_kick: SharingKick::default(),
            shutting_down: false,
            routed: Default::default(),
            rules_index: None,
        }
    }

    /// The broker is stopping: tear everything down, including the Mac's own uplink, and never sleep the Mac.
    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        self.desired.run = false;
        self.desired.mac_online = false;
        self.desired.standby = false;
        self.desired.lid_mode = false;
        self.desired.keep_awake = false;
    }

    /// The broker is applying a user's Internet Sharing change (it restarts sharing itself): don't restart it
    /// under that change. Released, the grace period starts over.
    pub fn hold_sharing_repair(&mut self, hold: bool) {
        self.sharing_kick.hold = hold;
        if !hold {
            self.sharing_kick.stalled_since = None;
            self.sharing_kick.up_since = None;
            self.sharing_kick.kicks = 0;
            self.sharing_kick.next = None;
        }
    }

    /// Restarts of a stalled Internet Sharing since it last ran (status, tests).
    pub fn sharing_restarts(&self) -> u32 {
        self.sharing_kick.kicks
    }

    /// When a stalled Internet Sharing may next be restarted (the broker runs a pass then; no polling).
    pub fn sharing_retry_at(&self) -> Option<Instant> {
        let k = &self.sharing_kick;
        let since = k.stalled_since?;
        if k.hold {
            return None;
        }
        let grace = if k.force { since } else { since + SHARING_GRACE };
        // a moment after the deadline, so the pass it wakes is past it. Only a future deadline: one already past
        // was handled by the last pass (or the plan chose not to restart), and must not wake the loop again at once.
        Some(k.next.map_or(grace, |n| n.max(grace)) + Duration::from_millis(50)).filter(|t| *t > Instant::now())
    }

    fn sharing_restart_allowed(&mut self) -> bool {
        let k = &mut self.sharing_kick;
        let now = Instant::now();
        let Some(since) = k.stalled_since else { return false };
        if k.hold {
            return false;
        }
        let grace_over = k.force || now.saturating_duration_since(since) >= SHARING_GRACE;
        if !grace_over || k.next.is_some_and(|t| now < t) {
            return false;
        }
        k.force = false;
        k.kicks = k.kicks.saturating_add(1);
        k.next = Some(now + sharing_restart_backoff(k.kicks));
        tracing::info!("Internet Sharing is switched on but not running: restarting it (attempt {})", k.kicks);
        true
    }

    /// Track "switched on but not running" from the latest LAN status.
    fn track_sharing_stall(&mut self, stalled: bool) {
        let running = self.lan.as_ref().is_some_and(|l| l.bridge_present);
        let k = &mut self.sharing_kick;
        let now = Instant::now();
        if stalled {
            k.stalled_since.get_or_insert(now);
            k.up_since = None;
        } else if running && k.kicks > 0 {
            // back up after our restarts: keep the count (and its backoff) until it has stayed up a while
            k.stalled_since = None;
            let since = *k.up_since.get_or_insert_with(|| {
                tracing::info!("Internet Sharing is running again (after {} restart(s))", k.kicks);
                now
            });
            if now.saturating_duration_since(since) >= SHARING_STABLE_AFTER {
                k.kicks = 0;
                k.next = None;
                k.up_since = None;
            }
        } else {
            // running without our help, switched off, or routing stopped: nothing pending
            k.stalled_since = None;
            k.up_since = None;
            k.kicks = 0;
            k.next = None;
        }
    }

    /// Changes whenever the phone link object is replaced; pair with `phone_watch`.
    pub fn link_generation(&self) -> u64 {
        self.link_gen
    }

    /// The data-plane controller (tests inject crashes through it).
    pub fn dataplane_mut(&mut self) -> &mut D {
        &mut self.dataplane
    }

    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    /// A receiver on the current phone link's state. The caller keeps it until `link_generation` changes (a fresh
    /// clone per loop would report the same change forever).
    pub fn phone_watch(&self) -> Option<tokio::sync::watch::Receiver<PhoneLinkState>> {
        // Not marked seen: a change between the last pass and this call must still wake the caller (worst case one
        // extra pass).
        self.link.as_ref().map(|l| l.state())
    }

    /// Run the expensive checks (pf intact) on the next pass.
    pub fn request_deep_check(&mut self) {
        self.deep_check = true;
    }

    /// After wake (§5.5): anything the OS may have dropped while asleep is re-asserted on the next pass. Every
    /// re-apply is idempotent (uplink keys re-set, anchor reloaded without a second `pfctl -E`, sysctl rewritten,
    /// TetherSource re-checked); LAN membership is re-read by `lan_status`.
    pub fn after_wake(&mut self) {
        self.deep_check = true;
        self.reassert = true;
        // Internet Sharing goes through its own restart at every wake. Restarts counted before the sleep say nothing
        // about it now, and a wait begun then must not end (or go on) by them: grace first, then one try.
        self.sharing_kick = SharingKick { hold: self.sharing_kick.hold, ..SharingKick::default() };
    }

    /// User "Repair" (menu): re-run the matching start steps from scratch.
    pub async fn repair(&mut self, kind: RepairKind) {
        self.deep_check = true;
        let all = kind == RepairKind::All;
        if (all || kind == RepairKind::PhoneLink) && self.link.is_some() {
            // The engine (in the data plane for `Dataplane` placement) holds the old link's fds: restart both.
            self.dataplane.stop();
            self.applied.dns = false;
            self.applied.dataplane = false;
            self.link_gen += 1;
            self.link_serial = None;
            if let Some(l) = self.link.take()
                && let Err(e) = self.backend.close_phone_link(l).await
            {
                tracing::warn!("repair: close phone link: {e}");
            }
            self.applied.phone_link = false;
            self.observed.phone = PhoneLinkState::Absent;
            self.dp_backoff_until = None;
            self.dp_crashes = 0;
        }
        if all || kind == RepairKind::Firewall {
            self.observed.firewall_hooks_missing = false;
        }
        // Firewall / carrier / LAN: re-run the idempotent applies (applied state kept for Stop).
        self.reassert = true;
        self.last_repair.clear();
        if all || kind == RepairKind::Lan {
            self.sharing_kick.force = true;
            self.sharing_kick.next = None;
        }
    }

    /// Wake / repair: re-run the idempotent backend calls for what is applied. Failures become faults; nothing is
    /// marked un-applied, so Stop still undoes all of it.
    async fn reassert_applied(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        let mut redo: Vec<Action> = Vec::new();
        if self.applied.carrier {
            redo.push(Action::EnsureCarrier);
        }
        if self.applied.wired {
            redo.push(Action::AttachWired);
        }
        if self.applied.forwarding {
            redo.push(Action::SetForwarding(true));
        }
        let phone_live = matches!(self.observed.phone, PhoneLinkState::Up { .. } | PhoneLinkState::Holding { .. });
        if let Some(k) = self.applied.uplink.clone()
            && phone_live
        {
            redo.push(Action::InstallUplink(k));
        }
        if let Some(k) = self.applied.firewall.clone() {
            redo.push(Action::ApplyFirewall(k));
        }
        for a in &redo {
            if let Err(e) = self.exec(a).await {
                tracing::warn!("re-assert {a:?}: {e}");
                errors.push(format!("{}: {e}", action_name(a)));
            }
        }
        errors
    }

    /// Repeatable repairs triggered by observed drift (TetherSource off, member missing). Each run writes system
    /// state, which fires an OS event and another pass: without a limit a fix that does not stick would loop.
    fn repair_allowed(&mut self, a: &Action, deep: bool) -> bool {
        let key = match a {
            Action::EnsureCarrier if self.applied.carrier => "carrier",
            Action::RepairLan(RepairAction::ReAddMember(_)) => "member",
            Action::RepairLan(RepairAction::RestoreAlias) => "alias",
            Action::RepairLan(RepairAction::StartSharing) => return self.sharing_restart_allowed(),
            // macOS may keep bringing the radio back (AirDrop opened): do not fight it on every event.
            Action::PauseAirDrop if self.applied.airdrop_paused => "airdrop",
            _ => return true,
        };
        let now = Instant::now();
        // A deep pass may retry once (not once per round); otherwise at most every REPAIR_MIN_INTERVAL.
        let ok = match self.last_repair.get(key) {
            None => true,
            Some((t, seq)) => (deep && *seq != self.seq) || now.saturating_duration_since(*t) >= REPAIR_MIN_INTERVAL,
        };
        if ok {
            self.last_repair.insert(key, (now, self.seq));
        }
        ok
    }

    pub fn set_power(&mut self, p: PowerFacts) {
        self.observed.power = p;
    }

    pub fn set_loop_guard_ips(&mut self, ips: Vec<Ipv4Addr>) {
        self.observed.loop_guard_ips = ips;
    }

    pub fn set_blocked_ips(&mut self, ips: Vec<Ipv4Addr>) {
        self.observed.blocked_ips = ips;
    }

    /// `Some(allowed)`: shield the Mac from LAN devices except `allowed` (wired devices); `None`: no shield.
    pub fn set_mac_shield(&mut self, shield: Option<Vec<Ipv4Addr>>) {
        self.observed.mac_shield = shield;
    }

    /// The phone link's interface (while a link is open).
    pub fn phone_ifname(&self) -> Option<String> {
        self.link.as_ref().map(|l| l.ifname().to_owned())
    }

    /// The forwarder's local names (Settings names + automatic device names), live.
    pub fn set_local_names(&mut self, records: Vec<(String, Ipv4Addr)>) {
        self.dataplane.set_local_names(records);
    }

    /// Every LAN subnet as of the last pass (hotspot + own-network ports' live subnets).
    pub fn lan_cidrs(&self) -> Vec<(Ipv4Addr, u8)> {
        if self.observed.lan_cidrs.is_empty() { self.cfg.nat_cidrs() } else { self.observed.lan_cidrs.clone() }
    }

    /// Wired ports of the settings with a router behind them (kept out of the hotspot's network).
    pub fn routed_ports(&self) -> &std::collections::BTreeSet<String> {
        &self.routed
    }

    /// Devices the LAN bridge saw on the last pass.
    pub fn lan_clients(&self) -> &[platform::LanClient] {
        &self.lan_clients
    }

    /// When `lan_clients` was read (its idle times are relative to this, not to "now").
    pub fn lan_clients_at(&self) -> Instant {
        self.lan_clients_at
    }

    /// The phone to use: the configured serial, or (automatic) the first phone with USB tethering on that is not
    /// on the never-use list.
    pub fn choose_phone(&self) -> Result<String, NoPhone> {
        if !self.cfg.phone.usb_serial.is_empty() {
            return Ok(self.cfg.phone.usb_serial.clone());
        }
        let phones: Vec<platform::UsbPhone> =
            self.backend.usb_phones().into_iter().filter(|p| !self.cfg.phone.never_use.contains(&p.serial)).collect();
        if let Some(p) = phones.iter().find(|p| p.tethering) {
            return Ok(p.serial.clone());
        }
        Err(if phones.is_empty() { NoPhone::Absent } else { NoPhone::TetheringOff })
    }

    /// No link is open, or the one that is has lost its phone, but a usable phone is on USB now (it was just plugged in,
    /// or tethering was just switched on): a pass should open it. There is no USB hot-plug event, so the broker asks
    /// this every few seconds.
    pub fn phone_waiting(&self) -> bool {
        if !(self.desired.run || self.desired.mac_online) {
            return false;
        }
        let serial = &self.cfg.phone.usb_serial;
        if let Some(l) = &self.link {
            let lost = matches!(*l.state().borrow(), PhoneLinkState::Absent | PhoneLinkState::TetheringOff | PhoneLinkState::InUse { .. });
            return serial.is_empty() && lost && self.choose_phone().is_ok_and(|s| self.link_serial.as_ref() != Some(&s));
        }
        if serial.is_empty() {
            return self.choose_phone().is_ok();
        }
        // a chosen phone: only when it is actually plugged in with tethering on
        self.backend.usb_phones().iter().any(|p| &p.serial == serial && p.tethering)
    }

    /// Serial of the phone the open link drives.
    pub fn link_serial(&self) -> Option<&str> {
        self.link_serial.as_deref()
    }

    /// Automatic bridge: adopt Internet Sharing's live bridge and its address (bridge name, LAN subnet, DNS target).
    fn follow_bridge(&mut self) {
        if !self.auto_bridge {
            return;
        }
        match self.backend.lan_bridges().into_iter().next() {
            Some((name, ip, prefix)) if self.cfg.lan.bridge != name || self.cfg.lan.primary_cidr != (ip, prefix) => {
                tracing::info!("hotspot LAN: {name} {ip}/{prefix}");
                self.cfg.lan.bridge = name;
                self.cfg.lan.primary_cidr = (ip, prefix);
                self.cfg.dns.listen = ip;
            }
            Some(_) => {}
            // Not up yet, and a virtual machine has the name we would expect: our rules and ports must not go to its
            // network. The next free name is the one macOS will give.
            None if self.backend.foreign_bridge(&self.cfg.lan.bridge) => {
                if let Some(free) = (100..200).map(|n| format!("bridge{n}")).find(|b| !self.backend.foreign_bridge(b)) {
                    tracing::info!("{} belongs to a virtual machine: expecting the hotspot on {free}", self.cfg.lan.bridge);
                    self.cfg.lan.bridge = free;
                }
            }
            None => {}
        }
    }

    /// Find the wired ports of the settings that have a router behind them.
    fn note_routed_ports(&mut self) {
        self.observed.ethernet = self.backend.ethernet_uplinks();
        for e in &self.observed.ethernet {
            if self.cfg.lan.wired.iter().any(|w| w.ifname == e.ifname) && self.routed.insert(e.ifname.clone()) {
                tracing::warn!("{} has a router behind it: kept out of the hotspot's network", e.ifname);
            }
        }
    }

    /// The hotspot's network as set up, without ports that lead to a router: joined, its devices would get addresses
    /// from the Mac, and the hotspot's from the router.
    fn lan_spec(&self) -> platform::LanSpec {
        let mut s = self.cfg.lan_spec();
        s.wired_members.retain(|m| !self.routed.contains(&m.ifname));
        s
    }

    /// A port with a router behind it is part of the hotspot's network now (the cable was moved): take it out. Every pass
    /// until it is.
    async fn take_out_routed_ports(&mut self) {
        let mut spec = self.cfg.lan_spec();
        spec.wired_members.retain(|m| {
            self.routed.contains(&m.ifname) && self.lan.as_ref().is_some_and(|l| l.members.contains(&m.ifname))
        });
        if spec.wired_members.is_empty() {
            return;
        }
        if let Err(e) = self.backend.restore_wired_standalone(&spec).await {
            tracing::warn!("taking a port to a router out of the hotspot's network: {e}");
            return;
        }
        if let Some(l) = &mut self.lan {
            l.members.retain(|m| !spec.wired_members.iter().any(|w| w.ifname == *m));
        }
        self.applied.wired = false; // the others: joined again, and the rules without this port
        self.observed.firewall_stale = true;
    }

    /// Re-read facts the backend owns. Errors become faults, never panics.
    async fn refresh(&mut self, deep: bool) {
        self.follow_bridge();
        self.note_routed_ports();
        // an adapter plugged in again can have another number, and its old one may go to some other interface
        if let Some(f) = self.applied.firewall.as_ref().filter(|f| !f.guard_only && !f.ext_ifname.is_empty())
            && self.backend.interface_index(&f.ext_ifname) != self.rules_index
        {
            self.observed.firewall_stale = true;
        }
        self.observed.lan_ifname = self.cfg.lan.bridge.clone();
        let mut cidrs = self.cfg.nat_cidrs();
        // "Own network" wired ports: NAT the port's live subnet (from its own address), not a hard-coded one.
        for w in self.cfg.lan.wired.iter().filter(|w| !self.routed.contains(&w.ifname)) {
            for (ip, p) in self.backend.interface_ipv4(&w.ifname) {
                let net = (crate::config::network(ip, p), p);
                if !cidrs.contains(&net) {
                    cidrs.push(net);
                }
            }
        }
        self.dataplane.set_allowed(cidrs.clone());
        self.observed.lan_cidrs = cidrs;
        // Automatic phone choice: if the phone in use is gone from USB and another phone is tethering, switch.
        if self.cfg.phone.usb_serial.is_empty()
            && let Some(cur) = self.link_serial.clone()
            && matches!(
                self.link.as_ref().map(|l| l.state().borrow().clone()),
                Some(PhoneLinkState::Absent | PhoneLinkState::TetheringOff | PhoneLinkState::InUse { .. })
            )
            && let Ok(next) = self.choose_phone()
            && next != cur
        {
            tracing::info!("phone {cur} is gone; switching to {next} (automatic)");
            self.repair(RepairKind::PhoneLink).await;
        }
        if let Some(l) = &self.link
            && l.state().has_changed().is_err()
        {
            // Every state sender is gone: the link's engine/reporter ended. Close it; the next pass reopens.
            tracing::warn!("phone link engine ended; reopening");
            self.link_gen += 1;
            self.link_serial = None;
            if let Some(l) = self.link.take()
                && let Err(e) = self.backend.close_phone_link(l).await
            {
                tracing::warn!("close dead phone link: {e}");
            }
            self.applied.phone_link = false;
            if self.applied.dataplane || self.applied.dns {
                self.dataplane.stop();
                self.applied.dns = false;
                self.applied.dataplane = false;
            }
        }
        self.observed.phone = match &self.link {
            Some(l) => l.state().borrow().clone(),
            None if (self.desired.run || self.desired.mac_online) && self.choose_phone() == Err(NoPhone::TetheringOff) => {
                PhoneLinkState::TetheringOff
            }
            None => PhoneLinkState::Absent,
        };
        if (self.applied.dns || self.applied.dataplane) && !self.dataplane.alive() {
            self.on_dataplane_exit();
        }
        if self.applied.carrier {
            match self.backend.lan_status(&self.lan_spec()).await {
                Ok(s) => {
                    let wired = self
                        .cfg
                        .lan
                        .wired
                        .iter()
                        .map(|w| WiredView {
                            ifname: w.ifname.clone(),
                            bridged: s.members.contains(&w.ifname),
                            present: !s.absent_members.contains(&w.ifname),
                        })
                        .collect();
                    self.lan = Some(LanView {
                        bridge_present: s.bridge_present,
                        ap_active: s.ap_active,
                        members: s.members.clone(),
                        wired,
                    });
                    self.observed.ap_active = s.ap_active;
                    self.lan_clients = s.clients;
                    self.lan_clients_at = Instant::now();
                    let stalled = s.faults.iter().any(|f| matches!(f, platform::LanFault::SharingStalled { .. }));
                    self.observed.lan_faults = s.faults;
                    // the live upstream check is the authority; "recreated" only shows until it has been read
                    if s.upstream_carrier != platform::CarrierHealth::NotPrimaryForSharing {
                        self.observed.sharing_needs_reselect = false;
                    }
                    self.observed.carrier = Some(s.upstream_carrier);
                    self.track_sharing_stall(stalled);
                    self.take_out_routed_ports().await;
                }
                Err(e) => tracing::warn!("lan_status: {e}"),
            }
        } else {
            self.lan = None;
            self.lan_clients.clear();
            self.observed.ap_active = false;
            self.track_sharing_stall(false);
        }
        self.observed.airdrop_up = self.backend.airdrop_radio_up();
        self.observed.wifi = self.backend.wifi_uplink();
        if deep && self.applied.firewall.is_some() {
            self.observed.firewall_intact = self.backend.firewall_intact().await.unwrap_or(false);
        }
        self.observed.vpn_active = self.backend.vpn_primary_active().await.unwrap_or(false);
        let reset = self.applied.forwarding && self.backend.ip_forwarding_enabled().await.ok().flatten() == Some(false);
        if reset && !self.observed.forwarding_reset {
            tracing::warn!("IP forwarding was switched off by someone else (Internet Sharing toggled?): re-enabling");
        }
        self.observed.forwarding_reset = reset;
    }

    /// The data plane ended by itself since the last pass (hotspot devices have no DNS until a pass restarts it).
    pub fn dataplane_died(&mut self) -> bool {
        (self.applied.dns || self.applied.dataplane) && !self.dataplane.alive()
    }

    /// The data plane died (crash, OOM, killed): DNS and — for `Dataplane` placement — the link engine are gone.
    /// Restart on this pass unless it keeps crashing right after start (then back off).
    fn on_dataplane_exit(&mut self) {
        self.dataplane.stop(); // reap
        self.applied.dns = false;
        self.applied.dataplane = false;
        let now = Instant::now();
        let quick = self.dp_started_at.is_some_and(|t| now.saturating_duration_since(t) < DP_STABLE_AFTER);
        self.dp_crashes = if quick { self.dp_crashes.saturating_add(1) } else { 1 };
        self.dp_restarts = self.dp_restarts.saturating_add(1);
        let wait = dataplane_backoff(self.dp_crashes);
        self.dp_backoff_until = (!wait.is_zero()).then(|| now + wait);
        tracing::warn!("data plane exited (crash #{} in a row); restarting in {wait:?}", self.dp_crashes);
    }

    /// When the data plane is waiting out a crash backoff.
    pub fn dataplane_retry_at(&self) -> Option<Instant> {
        self.dp_backoff_until.filter(|t| *t > Instant::now())
    }

    /// One reconcile pass: refresh, plan, execute in order (stop at the first failure; next pass retries).
    /// A failed action does not block independent ones (e.g. Internet Sharing off must not keep the Mac offline,
    /// §4.3 / §7 Q3); every failure becomes a fault and is retried next pass.
    pub async fn step(&mut self) -> &Plan {
        let deep = std::mem::take(&mut self.deep_check);
        self.desired.pause_airdrop = self.cfg.lan.pause_airdrop;
        self.desired.source = self.cfg.phone.uplink_source;
        self.desired.engine_in_dataplane = self.cfg.phone.engine_placement == platform::EnginePlacement::Dataplane;
        self.refresh(deep).await;
        let mut errors: Vec<String> = Vec::new();
        if std::mem::take(&mut self.reassert) && (self.desired.run || self.desired.mac_online) && self.applied.recovered {
            errors.extend(self.reassert_applied().await);
        }
        for _round in 0..4 {
            let p = reconcile::plan(&self.desired, &self.observed, &self.applied, self.cfg.power.lid_cutoff_percent);
            if p.actions.is_empty() {
                self.last = Some(p);
                break;
            }
            let mut progressed = false;
            for a in &p.actions {
                if !self.repair_allowed(a, deep) {
                    continue;
                }
                match self.exec(a).await {
                    Ok(()) => progressed = true,
                    Err(e) => {
                        // Log a failure when it starts or changes, not on every pass while it persists.
                        let msg = format!("{}: {e}", action_name(a));
                        if self.observed.action_errors.contains(&msg) {
                            tracing::debug!("action {a:?} still failing: {e}");
                        } else {
                            tracing::warn!("action {a:?} failed: {e}");
                        }
                        if matches!(e, BackendError::FirewallHooksMissing) {
                            self.observed.firewall_hooks_missing = true;
                        } else if matches!(&e, BackendError::NotFound(w) if w == "phone") {
                            // no usable phone: already shown as PhoneAbsent / PhoneTetheringOff, not an error
                        } else {
                            let msg = format!("{}: {e}", action_name(a));
                            if !errors.contains(&msg) {
                                errors.push(msg);
                            }
                        }
                    }
                }
            }
            self.last = Some(p);
            if !progressed {
                break;
            }
            // Actions such as OpenPhoneLink change facts: re-read before the next round.
            self.refresh(false).await;
        }
        if self.sharing_kick.kicks >= SHARING_KICKS_BEFORE_ERROR && self.sharing_kick.stalled_since.is_some() {
            // stable text between attempts (a changing one would re-announce the fault on every pass)
            errors.push(format!(
                "Internet Sharing does not stay on ({} restarts so far); Lanloom keeps retrying, Repair Connections tries now",
                self.sharing_kick.kicks
            ));
        }
        self.observed.action_errors = errors;
        self.seq += 1;
        // Final view after execution.
        let p = reconcile::plan(&self.desired, &self.observed, &self.applied, self.cfg.power.lid_cutoff_percent);
        self.last = Some(p);
        match &self.last {
            Some(p) => p,
            None => unreachable_plan(),
        }
    }

    async fn exec(&mut self, a: &Action) -> Result<(), BackendError> {
        let b = Arc::clone(&self.backend);
        match a {
            Action::RecoverFromCrash => {
                let r = b.recover_from_crash(self.desired.run).await?;
                tracing::info!("recover_from_crash: {r:?}");
                self.applied.recovered = true;
            }
            Action::EnsureCarrier => {
                self.applied.tried.carrier = true;
                let t = b.ensure_carrier(&self.cfg.carrier_spec()).await?;
                self.observed.sharing_needs_reselect = t.outcome == platform::CarrierOutcome::Recreated;
                self.applied.carrier = true;
            }
            Action::AttachWired => {
                // No "own network" ports configured: nothing to attach (and no errors while Sharing is off).
                let spec = self.lan_spec();
                if !spec.wired_members.is_empty() {
                    self.applied.tried.wired = true;
                    b.attach_wired(&spec).await?;
                }
                self.applied.wired = true;
            }
            Action::SetForwarding(on) => {
                self.applied.tried.forwarding = true;
                self.applied.forwarding = false;
                b.set_ip_forwarding(*on).await?;
                self.applied.tried.forwarding = *on;
                self.applied.forwarding = *on;
            }
            Action::OpenPhoneLink => {
                let serial = self.choose_phone().map_err(|_| BackendError::NotFound("phone".into()))?;
                let mut spec = self.cfg.phone_link_spec();
                spec.usb_serial = serial.clone();
                tracing::info!("opening the phone link to {serial}");
                let link = b.open_phone_link(&spec).await?;
                self.dataplane.set_link_spec(Some(spec));
                self.link = Some(link);
                self.link_serial = Some(serial);
                self.link_gen += 1;
                // A reopened link (new feth pair) can have a new interface index: rebuild the NAT rules that name it.
                if self.applied.firewall.is_some() {
                    self.reassert = true;
                }
                self.applied.phone_link = true;
            }
            Action::ClosePhoneLink => {
                self.link_gen += 1;
                self.link_serial = None;
                // closed or not, the link is gone from here: a later pass must open a new one, not wait for this one
                self.applied.phone_link = false;
                if let Some(l) = self.link.take() {
                    b.close_phone_link(l).await?;
                }
            }
            Action::StartDns => {
                if let Some(t) = self.dataplane_retry_at() {
                    return Err(BackendError::Other(format!(
                        "data plane crashed {} times in a row; retry in {:?}",
                        self.dp_crashes,
                        t.saturating_duration_since(Instant::now())
                    )));
                }
                let was_running = self.applied.dataplane;
                let link = &self.link;
                let mut fds = || match link {
                    Some(l) => l.transferable_fds(),
                    None => Ok(Vec::new()),
                };
                // the data plane was built from the config file: give it the live settings before it (re)starts
                self.dataplane.set_dns(self.cfg.dns.upstreams.clone(), self.cfg.dns.phone_dns_fallback);
                self.dataplane.set_dns_wanted(self.desired.run);
                let o = self.dataplane.ensure(&mut fds);
                if o.running && (!was_running || o.dns_port.is_some()) {
                    self.dp_started_at = Some(Instant::now());
                }
                self.applied.dataplane = o.running;
                if let Some(port) = o.dns_port.filter(|_| self.desired.run) {
                    if self.dns_port != port && self.applied.firewall.is_some() {
                        self.observed.firewall_stale = true; // the rules redirect port 53 to the old port
                    }
                    self.dns_port = port;
                    self.observed.dns_error = None;
                    self.applied.dns = true;
                }
                if let Some(e) = o.error {
                    if !self.desired.run && o.running {
                        // engine-only data plane: no DNS is wanted, so a DNS error is no error
                        return Ok(());
                    }
                    self.observed.dns_error = Some(e.clone());
                    return Err(BackendError::Other(e));
                }
            }
            Action::StopDns => {
                self.applied.dns = false;
                if self.desired.mac_online && self.desired.engine_in_dataplane && self.link.is_some() {
                    // Routing off, the Mac stays online: keep the engine, drop DNS (engine-only data plane).
                    self.dataplane.set_dns_wanted(false);
                    let link = &self.link;
                    let mut fds = || match link {
                        Some(l) => l.transferable_fds(),
                        None => Ok(Vec::new()),
                    };
                    let o = self.dataplane.ensure(&mut fds);
                    self.applied.dataplane = o.running;
                    if o.running {
                        self.dp_started_at = Some(Instant::now());
                    }
                    if let Some(e) = o.error {
                        return Err(BackendError::Other(e));
                    }
                } else {
                    self.dataplane.stop();
                    self.applied.dataplane = false;
                }
            }
            Action::InstallUplink(k) => {
                self.dataplane.set_phone_dns(k.phone_dns.clone());
                let mut dns = self.cfg.dns.upstreams.clone();
                if self.cfg.dns.phone_dns_fallback {
                    dns.extend(k.phone_dns.iter().copied());
                }
                let spec = UplinkSpec {
                    ifname: k.ifname.clone(),
                    addr: k.addr,
                    prefix: k.prefix,
                    gateway: k.gateway,
                    dns,
                    make_primary: true,
                };
                self.applied.tried.uplink = true;
                self.uplink = Some(b.install_uplink(&spec).await?);
                self.applied.uplink = Some(k.clone());
            }
            Action::RemoveUplink => {
                // (no token: an attempt that reported a failure. There is only ever one uplink.)
                self.applied.uplink = None;
                if self.applied.tried.uplink {
                    b.remove_uplink(self.uplink.unwrap_or(UplinkToken(0))).await?;
                }
                self.uplink = None;
                self.applied.tried.uplink = false;
            }
            Action::ApplyFirewall(k) => {
                let redirect = (self.dns_port != 53)
                    .then(|| (SocketAddrV4::new(self.cfg.dns.listen, 53), self.dns_port));
                let plan = if k.guard_only {
                    FirewallPlan { lan_ifname: String::new(), dns_redirect: None, nat: None, uplink_guard: Some(k.ext_ifname.clone()) }
                } else {
                    FirewallPlan {
                        lan_ifname: k.lan_ifname.clone(),
                        dns_redirect: redirect,
                        nat: Some(NatSpec {
                            ext_ifname: k.ext_ifname.clone(),
                            lan_cidrs: k.lan_cidrs.clone(),
                            phone_net: k.phone_net,
                            loop_guard: k.loop_guard.clone(),
                            blocked: k.blocked.clone(),
                            mac_shield: k.mac_shield.clone(),
                        }),
                        uplink_guard: None,
                    }
                };
                self.rules_index = b.interface_index(&k.ext_ifname);
                self.applied.tried.firewall = true;
                if let Err(e) = b.apply_firewall(&plan).await {
                    // also when re-loading rules that `applied` already counts as loaded: the next pass tries again
                    self.observed.firewall_stale = true;
                    return Err(e);
                }
                self.observed.firewall_stale = false;
                self.observed.firewall_intact = true;
                self.applied.firewall = Some(k.clone());
            }
            Action::ClearFirewall => {
                self.applied.firewall = None;
                b.clear_firewall().await?;
                self.applied.tried.firewall = false;
                self.observed.firewall_stale = false;
            }
            Action::RepairLan(r) => b.repair_lan(&self.lan_spec(), r.clone()).await?,
            Action::HoldAwake => {
                self.applied.tried.awake = true;
                let new = b.hold_awake("lanloom routing")?;
                self.awake.retain(|old| b.release_awake(*old).is_err()); // (left by a release that failed)
                self.awake.push(new);
                self.applied.awake = true;
            }
            Action::ReleaseAwake => {
                self.applied.awake = false;
                while let Some(t) = self.awake.last() {
                    b.release_awake(*t)?; // failed: still held, the next pass tries again
                    self.awake.pop();
                }
                self.applied.tried.awake = false;
            }
            Action::EnableLid => {
                self.applied.tried.lid_mode = true;
                b.enable_lid_mode(&LidModeSpec { cutoff_percent: self.cfg.power.lid_cutoff_percent }).await?;
                self.applied.lid_mode = true;
            }
            Action::DisableLid => {
                self.applied.lid_mode = false;
                b.disable_lid_mode().await?;
                self.applied.tried.lid_mode = false;
                // Nothing keeps it awake any more: a Mac whose lid is already closed would stay awake until it is
                // opened (macOS does not re-check a closed lid). Never while the broker shuts down (a restart or
                // shutdown is under way then).
                if !self.shutting_down {
                    match b.sleep_if_lid_closed().await {
                        Ok(true) => tracing::info!("lid closed: the Mac was put to sleep"),
                        Ok(false) => {}
                        Err(e) => tracing::warn!("sleep with the lid closed: {e}"),
                    }
                }
            }
            // A comfort feature, never a router fault: failures are logged, not shown as "degraded".
            Action::PauseAirDrop => match b.pause_airdrop().await {
                Ok(()) => {
                    if self.applied.airdrop_paused {
                        tracing::info!("AirDrop radio was up again (macOS brought it back): paused it again");
                    } else {
                        tracing::info!("AirDrop radio paused while the hotspot is on");
                    }
                    self.applied.airdrop_paused = true;
                }
                Err(e) => {
                    tracing::warn!("pausing the AirDrop radio: {e}");
                    // journaled before the attempt: Stop (or crash recovery) gives it back either way
                    self.applied.airdrop_paused = true;
                }
            },
            Action::ResumeAirDrop => {
                match b.resume_airdrop().await {
                    Ok(()) => tracing::info!("AirDrop radio given back"),
                    // the journal stays, so the next start retries
                    Err(e) => tracing::warn!("giving the AirDrop radio back: {e}"),
                }
                self.applied.airdrop_paused = false;
            }
            Action::RestoreWired => {
                self.applied.wired = false;
                b.restore_wired_standalone(&self.cfg.lan_spec()).await?;
                self.applied.tried.wired = false;
            }
            Action::DisableCarrier => {
                self.applied.carrier = false;
                b.disable_carrier(&self.cfg.carrier_spec()).await?;
                self.applied.tried.carrier = false;
            }
        }
        Ok(())
    }

    /// User-confirmed pf restore (§7 Q3). Clears the sticky hooks-missing fact so the next step re-applies NAT.
    pub async fn restore_stock_firewall(&mut self) -> Result<(), BackendError> {
        self.backend.restore_stock_firewall().await?;
        self.observed.firewall_hooks_missing = false;
        Ok(())
    }

    /// Apply Settings: phone change reopens the link; DNS changes go to the forwarder live and the Mac's resolver
    /// list is re-published; the rest is read from the config on every pass.
    pub async fn apply_settings(&mut self, s: &crate::settings::Settings, changes: crate::settings::Changes) {
        if changes.wired && (self.applied.wired || self.applied.tried.wired) && !self.cfg.lan.wired.is_empty() {
            // take the old ports out of the bridge first; the next pass attaches the new set
            if let Err(e) = self.backend.restore_wired_standalone(&self.cfg.lan_spec()).await {
                tracing::warn!("settings: restoring the old wired ports: {e}");
            }
        }
        if changes.wired {
            self.applied.wired = false;
            self.observed.firewall_stale = true; // the rules name the ports
            self.routed.clear(); // the next pass looks again before it joins anything
        }
        s.apply_to(&mut self.cfg);
        // (local names are merged with the automatic ones and pushed by the broker core)
        if changes.dns {
            self.dataplane.set_dns(self.cfg.dns.upstreams.clone(), self.cfg.dns.phone_dns_fallback);
            self.reassert = true;
        }
        if changes.phone {
            tracing::info!("settings: phone changed to {}: reopening the link", self.cfg.phone.usb_serial);
            self.repair(RepairKind::PhoneLink).await;
        }
    }

    /// Where the phone-link engine runs; takes effect by reopening the link (and the data plane), ~1–2 s.
    pub async fn set_engine_placement(&mut self, p: platform::EnginePlacement) {
        if self.cfg.phone.engine_placement == p {
            return;
        }
        tracing::info!("phone-link engine placement → {p:?}: reopening the link");
        self.cfg.phone.engine_placement = p;
        self.repair(RepairKind::PhoneLink).await;
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn status(&self, enabled: bool, lease_held: bool) -> Status {
        let phone = match &self.observed.phone {
            PhoneLinkState::Up { ifname, addr, prefix, gateway, .. } => Some(PhoneStatus {
                ifname: ifname.clone(),
                addr: format!("{addr}/{prefix}"),
                gateway: gateway.to_string(),
                holding: false,
            }),
            PhoneLinkState::Holding { ifname, .. } => Some(PhoneStatus {
                ifname: ifname.clone(),
                addr: String::new(),
                gateway: String::new(),
                holding: true,
            }),
            _ => None,
        };
        let (state, faults) = match &self.last {
            Some(p) => (Some(p.state.clone()), p.faults.clone()),
            None => (Some(RouterState::Off), Vec::new()),
        };
        let p = self.observed.power;
        let power = PowerView {
            battery_percent: p.battery_percent,
            on_ac: p.on_ac,
            thermal_critical: p.thermal_critical,
            cutoff_percent: self.cfg.power.lid_cutoff_percent,
        };
        Status {
            state,
            faults,
            enabled,
            lease_held,
            lid_mode: self.applied.lid_mode,
            // paused as far as the user can tell: held by us and actually down right now
            airdrop_paused: self.applied.airdrop_paused && self.observed.airdrop_up == Some(false),
            active_source: if self.applied.uplink.is_some() {
                Some("phone".into())
            } else {
                self.applied.firewall.as_ref().filter(|f| !f.ext_ifname.is_empty()).and_then(|f| {
                    if self.observed.wifi.as_ref().is_some_and(|w| w.ifname == f.ext_ifname) {
                        Some("wifi".into())
                    } else if self.observed.ethernet.iter().any(|e| e.ifname == f.ext_ifname) {
                        Some("ethernet".into())
                    } else if matches!(self.observed.phone, PhoneLinkState::Up { .. } | PhoneLinkState::Holding { .. }) {
                        Some("phone".into()) // VPN owns the Mac's route; shared traffic still goes out the phone
                    } else {
                        None
                    }
                })
            },
            sharing_ports: Vec::new(), // filled by the broker core
            sharing_on: None,          // filled by the broker core
            sharing_applying: false,   // filled by the broker core
            sharing_error: None,       // filled by the broker core
            phone,
            uplink_installed: self.applied.uplink.is_some(),
            firewall_applied: self.applied.firewall.is_some(),
            dns_running: self.applied.dns,
            seq: self.seq,
            power: Some(power),
            lan: self.lan.clone(),
            vpn_active: self.observed.vpn_active,
            dataplane_restarts: self.dp_restarts,
            devices: Vec::new(), // filled by the broker core (leases + user choices)
            hotspot: None,       // filled by the broker core
            traffic: None,       // filled by the broker core (meter)
            notices: Vec::new(), // filled by the broker core (notifier)
            waiting_for_source: false, // filled by the broker core
            engine_placement: Some(self.cfg.phone.engine_placement),
            settings: None,      // filled by the broker core
            phones: Vec::new(),  // filled by the broker core
            ethernet_ports: Vec::new(), // filled by the broker core
            phone_name: None,           // filled by the broker core
            backup: Default::default(), // filled by the broker core
        }
    }
}

fn action_name(a: &Action) -> &'static str {
    match a {
        Action::RecoverFromCrash => "recover",
        Action::EnsureCarrier => "carrier",
        Action::AttachWired => "attach wired",
        Action::SetForwarding(_) => "forwarding",
        Action::OpenPhoneLink => "open phone link",
        Action::StartDns => "start dns",
        Action::InstallUplink(_) => "install uplink",
        Action::RemoveUplink => "remove uplink",
        Action::ApplyFirewall(_) => "apply firewall",
        Action::ClearFirewall => "clear firewall",
        Action::RepairLan(RepairAction::StartSharing) => "restart internet sharing",
        Action::RepairLan(_) => "repair lan",
        Action::HoldAwake => "hold awake",
        Action::ReleaseAwake => "release awake",
        Action::EnableLid => "enable lid mode",
        Action::DisableLid => "disable lid mode",
        Action::PauseAirDrop => "pause airdrop",
        Action::ResumeAirDrop => "resume airdrop",
        Action::StopDns => "stop dns",
        Action::ClosePhoneLink => "close phone link",
        Action::RestoreWired => "restore wired",
        Action::DisableCarrier => "disable carrier",
    }
}

fn unreachable_plan() -> &'static Plan {
    static EMPTY: std::sync::OnceLock<Plan> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| Plan { actions: Vec::new(), faults: Vec::new(), state: RouterState::Off })
}
