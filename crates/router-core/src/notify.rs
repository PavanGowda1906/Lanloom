//! Which state changes are worth a notification (pure, debounced). Fed every status the broker publishes; produces
//! a short queue the app shows. A USB blink (Holding) or a short drop never notifies; nothing notifies while routing
//! is off; the first state after start is taken as given, not announced.

use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::backup::BackupView;
use crate::faults::{Fault, RouterState};
use crate::ipc::Status;

/// A link or hotspot change must last this long before it is announced.
pub const SETTLE: Duration = Duration::from_secs(5);
/// After wake the phone re-enumerates on USB and Internet Sharing may restart: link/hotspot "down" notices wait this
/// long, and are given only if the problem is still there then.
pub const WAKE_QUIET: Duration = Duration::from_secs(60);
/// Notices kept in the status (the app shows those it has not shown yet).
pub const KEEP: usize = 20;
/// Devices remembered as "seen". A client cycling random MACs could otherwise grow `devices.json` (rewritten on
/// every new MAC) and the "new device" notices without end; once full, unknown MACs are neither stored nor announced.
pub const MAX_SEEN: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    PhoneDisconnected,
    PhoneConnected,
    TetheringOff,
    /// Another program on the Mac holds the phone's USB tethering.
    PhoneInUse,
    /// The phone is connected but has no internet; and it is back.
    PhoneNoInternet,
    PhoneInternetBack,
    HotspotDown,
    HotspotUp,
    NewDevice,
    DeviceJoined,
    DeviceLeft,
    LidReverted,
    DataWarning,
    /// Power-cut backup: started, waiting for the phone, over.
    PowerCut,
    /// A wired port of the settings has a router behind it: taken off the hotspot's ports.
    WiredPort,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// Increasing across broker restarts (wall-clock based), so the app can remember what it showed.
    pub id: u64,
    pub kind: NoticeKind,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Up,
    Holding,
    Absent,
    TetheringOff,
    InUse,
}

/// Who holds the phone, when another program does.
fn in_use_by(s: &Status) -> Option<&str> {
    s.faults.iter().find_map(|f| match f {
        Fault::PhoneInUse(by) => Some(by.as_str()),
        _ => None,
    })
}

fn link_of(s: &Status) -> Link {
    match &s.phone {
        Some(p) if p.holding => Link::Holding,
        Some(_) => Link::Up,
        None if s.faults.contains(&Fault::PhoneTetheringOff) => Link::TetheringOff,
        None if in_use_by(s).is_some() => Link::InUse,
        None => Link::Absent,
    }
}

#[derive(Debug, Default)]
pub struct Notifier {
    link: Option<(Link, Instant)>,
    link_was_up: bool,
    /// The last link notice was a "down" one (so the next Up is announced).
    link_down_told: bool,
    offline_told: bool,
    hotspot: Option<(bool, Instant)>,
    hotspot_was_up_since: Option<Instant>,
    hotspot_down_told: bool,
    /// Told that the hotspot stopped for lack of internet (`Status::waiting_for_source`).
    waiting_told: bool,
    lid_faults: BTreeSet<String>,
    /// Hotspot devices online at the last observation (mac → name); `None` until the first one (quiet start).
    present: Option<std::collections::BTreeMap<String, String>>,
    /// Device MACs ever seen on the hotspot (persisted by the caller).
    pub seen: BTreeSet<String>,
    seen_dirty: bool,
    queue: VecDeque<Notice>,
    next_id: u64,
    /// Daily mobile-data warning threshold in bytes (0 = off) and the day it was last given.
    data_warn_bytes: u64,
    data_warned_day: Option<String>,
    quiet_until: Option<Instant>,
    /// Power-cut backup at the last observation (`None` until the first one: quiet start).
    backup: Option<BackupView>,
}

impl Notifier {
    /// `seen`: devices already known (from disk). An empty set on a first-ever run is filled silently.
    pub fn new(seen: BTreeSet<String>) -> Self {
        Self { seen, ..Default::default() }
    }

    /// The Mac just woke: hold link/hotspot "down" notices for `WAKE_QUIET`.
    pub fn after_wake(&mut self, now: Instant) {
        self.quiet_until = Some(now + WAKE_QUIET);
    }

    pub fn set_data_warning_mb(&mut self, mb: u64) {
        self.data_warn_bytes = mb.saturating_mul(1_000_000);
    }

    pub fn notices(&self) -> Vec<Notice> {
        self.queue.iter().cloned().collect()
    }

    /// Add a MAC to `seen` (true if it was new); a full list stays as it is.
    fn remember(&mut self, mac: &str) -> bool {
        if self.seen.contains(mac) || self.seen.len() >= MAX_SEEN {
            return false;
        }
        self.seen.insert(mac.to_owned());
        self.seen_dirty = true;
        true
    }

    /// New devices were added to `seen` since the last call.
    pub fn take_seen_dirty(&mut self) -> bool {
        std::mem::take(&mut self.seen_dirty)
    }

    fn push(&mut self, unix_ms: u64, kind: NoticeKind, title: impl Into<String>, body: impl Into<String>) {
        self.next_id = self.next_id.max(unix_ms.saturating_mul(1000)) + 1;
        self.queue.push_back(Notice { id: self.next_id, kind, title: title.into(), body: body.into() });
        while self.queue.len() > KEEP {
            self.queue.pop_front();
        }
    }

    /// A wired port of the settings turned out to lead to a router.
    pub fn port_leads_to_router(&mut self, port: &str, unix_ms: u64) {
        self.push(
            unix_ms,
            NoticeKind::WiredPort,
            format!("{port} is connected to a router"),
            "It can bring this Mac the internet, but it is no longer one of the hotspot's own ports. Set it again in Settings when a device is behind it.",
        );
    }

    /// Returns true when a notice was added.
    pub fn observe(&mut self, s: &Status, now: Instant, unix_ms: u64) -> bool {
        let before = self.queue.len();
        self.observe_backup(s, unix_ms);
        self.observe_waiting(s, unix_ms);
        self.observe_data(s, unix_ms);
        let running = matches!(s.state, Some(RouterState::Running) | Some(RouterState::Degraded(_)));
        if !running {
            // Routing off (by the user): forget link/hotspot history so turning it back on is quiet.
            self.link = None;
            self.hotspot = None;
            self.link_down_told = false;
            self.offline_told = false;
            self.hotspot_down_told = false;
            self.hotspot_was_up_since = None;
            self.present = None;
            return self.queue.len() != before;
        }

        // ---- phone link
        let l = link_of(s);
        let own = s.active_source.as_deref().filter(|x| matches!(*x, "ethernet" | "wifi"));
        let since = match self.link {
            Some((prev, t)) if prev == l => t,
            _ => {
                self.link = Some((l, now));
                now
            }
        };
        let waking = self.quiet_until.is_some_and(|t| now < t);
        let settled = now.saturating_duration_since(since) >= SETTLE && !waking;
        match l {
            Link::Up => {
                if self.link_down_told {
                    self.push(unix_ms, NoticeKind::PhoneConnected, "Phone connected", "Internet through the USB cable is back.");
                    self.link_down_told = false;
                }
                self.link_was_up = true;
            }
            Link::Holding => {}
            // the hotspot stops soon, and `observe_waiting` tells (or the phone is back by then, and nothing happened)
            Link::Absent if own.is_none() && s.settings.as_ref().is_some_and(|x| x.stop_without_source) => {}
            Link::Absent if settled && self.link_was_up && !self.link_down_told => {
                let body = match own {
                    Some("ethernet") => "The hotspot now uses the cable to the router.",
                    Some(_) => "The internet now comes over this Mac's own Wi-Fi.",
                    None => "The hotspot stays on, but has no internet until the phone is back.",
                };
                self.push(unix_ms, NoticeKind::PhoneDisconnected, "Phone disconnected", body);
                self.link_down_told = true;
            }
            Link::TetheringOff if settled && !self.link_down_told => {
                self.push(
                    unix_ms,
                    NoticeKind::TetheringOff,
                    "USB tethering is off on the phone",
                    "Turn on USB tethering on the phone to share its internet.",
                );
                self.link_down_told = true;
            }
            // Told even if the link was never up (at boot the other program can win the race before we ever connect).
            Link::InUse if settled && !self.link_down_told => {
                let by = in_use_by(s).unwrap_or("Another program").to_owned();
                self.push(
                    unix_ms,
                    NoticeKind::PhoneInUse,
                    "Another app is using the phone",
                    format!(
                        "{by} holds the phone's USB tethering, so hotspot devices have no internet. Quit it; Lanloom \
                         connects as soon as it lets go."
                    ),
                );
                self.link_down_told = true;
            }
            _ => {}
        }

        // ---- the phone is there, its internet is not
        let offline = s.faults.contains(&Fault::PhoneNoInternet);
        match l {
            Link::Up if offline && !self.offline_told && !waking => {
                self.push(
                    unix_ms,
                    NoticeKind::PhoneNoInternet,
                    "The phone has no internet",
                    "It is connected, but nothing comes back through it. Check its signal, mobile data and data balance.",
                );
                self.offline_told = true;
            }
            Link::Up if !offline && self.offline_told => {
                self.push(unix_ms, NoticeKind::PhoneInternetBack, "The phone's internet is back", "Everything works again.");
                self.offline_told = false;
            }
            Link::Up | Link::Holding => {}
            _ => self.offline_told = false,
        }

        // ---- hotspot (Internet Sharing's bridge)
        let up = s.lan.as_ref().is_some_and(|x| x.bridge_present);
        let hs_since = match self.hotspot {
            Some((prev, t)) if prev == up => t,
            _ => {
                self.hotspot = Some((up, now));
                now
            }
        };
        if up {
            self.hotspot_was_up_since.get_or_insert(hs_since);
            if self.hotspot_down_told {
                self.push(unix_ms, NoticeKind::HotspotUp, "Hotspot is back", "Devices can connect again.");
                self.hotspot_down_told = false;
            }
        } else if !waking
            && now.saturating_duration_since(hs_since) >= SETTLE
            && self.hotspot_was_up_since.is_some_and(|t| hs_since.saturating_duration_since(t) >= SETTLE)
            && !self.hotspot_down_told
        {
            let faults = match &s.state {
                Some(RouterState::Degraded(f)) => f.as_slice(),
                _ => s.faults.as_slice(),
            };
            let why = if faults.contains(&Fault::SharingStarting) {
                "Internet Sharing stopped on its own. Lanloom is restarting it; devices reconnect by themselves."
            } else if faults.contains(&Fault::SharingPausedForWifi) {
                "The Mac's own internet now comes over its Wi-Fi, so the Wi-Fi hotspot is paused. It comes back when the \
                 phone does."
            } else if faults.contains(&Fault::SharingNoPorts) {
                "None of the ports Internet Sharing shares to is plugged in. It comes back when one is."
            } else {
                "Internet Sharing is off. Switch it on from Lanloom's menu (Internet Sharing) to bring it back."
            };
            self.push(unix_ms, NoticeKind::HotspotDown, "Hotspot is off", why);
            self.hotspot_down_told = true;
            self.hotspot_was_up_since = None;
        }

        // ---- devices joining / leaving the hotspot (presence: ARP probes + traffic, see presence.rs)
        // While the hotspot itself is down or the Mac just woke, devices vanish and come back together: that is
        // the hotspot's story (told above), not each device's. Forget the baseline so the return is quiet too.
        if !up || waking {
            self.present = None;
            for d in s.devices.iter().filter(|d| d.online) {
                self.remember(&d.mac);
            }
            return self.finish_lid_and_count(s, unix_ms, before);
        }
        let first_run = self.seen.is_empty();
        let now_online: std::collections::BTreeMap<String, String> =
            s.devices.iter().filter(|d| d.online).map(|d| (d.mac.clone(), d.name.clone())).collect();
        let quiet = self.present.is_none(); // first look after start: these were already connected
        let before_online = self.present.take().unwrap_or_default();
        for d in s.devices.iter().filter(|d| d.online) {
            let ip = d.ip.as_deref().map(|i| format!(" ({i})")).unwrap_or_default();
            let full = self.seen.len() >= MAX_SEEN && !self.seen.contains(&d.mac);
            let new = self.remember(&d.mac);
            if quiet || first_run || full || before_online.contains_key(&d.mac) {
                continue;
            }
            if new {
                self.push(unix_ms, NoticeKind::NewDevice, "New device on the hotspot", format!("{}{ip} joined for the first time.", d.name));
            } else {
                self.push(unix_ms, NoticeKind::DeviceJoined, format!("{} connected", d.name), format!("{}{ip} joined the hotspot.", d.name));
            }
        }
        if !quiet {
            for (mac, name) in &before_online {
                // never announced as joined (the seen list was full): not announced as leaving either
                if !now_online.contains_key(mac) && self.seen.contains(mac) {
                    self.push(unix_ms, NoticeKind::DeviceLeft, format!("{name} left"), format!("{name} disconnected from the hotspot."));
                }
            }
        }
        self.present = Some(now_online);

        self.finish_lid_and_count(s, unix_ms, before)
    }

    /// Daily data warning, once per day. Also with Routing or the hotspot off: this Mac can use the phone's data then too.
    fn observe_data(&mut self, s: &Status, unix_ms: u64) {
        if self.data_warn_bytes > 0
            && let Some(t) = &s.traffic
            && t.today_mobile_bytes >= self.data_warn_bytes
            && let Some(today) = t.days.first().map(|d| d.date.clone())
            && self.data_warned_day.as_deref() != Some(today.as_str())
        {
            let gb = |b: u64| b as f64 / 1e9;
            self.push(
                unix_ms,
                NoticeKind::DataWarning,
                "Daily data warning",
                format!("{:.2} GB of mobile data used today (warning at {:.2} GB).", gb(t.today_mobile_bytes), gb(self.data_warn_bytes)),
            );
            self.data_warned_day = Some(today);
        }
    }

    /// Power-cut backup, told whether routing runs or not.
    fn observe_backup(&mut self, s: &Status, unix_ms: u64) {
        let Some(was) = self.backup.replace(s.backup).filter(|b| *b != s.backup) else { return };
        let on_ac = s.power.is_some_and(|p| p.on_ac);
        // (while Lanloom itself changes the sharing, it may be off for a moment)
        let sharing_off = s.sharing_on == Some(false) && !s.sharing_applying;
        let (title, body) = match (was, s.backup) {
            (_, BackupView::Sharing) if sharing_off => {
                ("Power cut: Internet Sharing is off", "Switch Internet Sharing on in Lanloom's menu to share the phone's internet.")
            }
            (_, BackupView::WaitingForPhone) if sharing_off => (
                "Power cut: the phone is missing",
                "Plug it into this Mac, turn on USB tethering, and switch Internet Sharing on in Lanloom's menu.",
            ),
            (_, BackupView::Sharing) => {
                ("Power cut: sharing the phone's internet", "The hotspot is starting. It stops by itself once the power has been back for 3 minutes.")
            }
            (_, BackupView::WaitingForPhone) => {
                ("Power cut: the phone is missing", "Plug it into this Mac and turn on USB tethering; the hotspot then starts by itself.")
            }
            // (on battery it was the user who stopped it)
            (BackupView::Sharing, _) if on_ac => ("Power is back", "Sharing stopped; this Mac returns to your Wi-Fi."),
            _ => return,
        };
        self.push(unix_ms, NoticeKind::PowerCut, title, body);
    }

    /// The hotspot stopped because there is nothing to share, and started again. (Routing switched on without a source:
    /// the menu says so.)
    fn observe_waiting(&mut self, s: &Status, unix_ms: u64) {
        let hotspot_was_up = self.hotspot.is_some_and(|(up, _)| up);
        if s.waiting_for_source {
            if hotspot_was_up && !self.waiting_told {
                self.push(
                    unix_ms,
                    NoticeKind::HotspotDown,
                    "Hotspot is off: no internet to share",
                    "It starts again by itself when a phone or a cable brings internet. Until then this Mac can use Wi-Fi itself.",
                );
                self.waiting_told = true;
            }
        } else if std::mem::take(&mut self.waiting_told) && s.enabled && s.settings.as_ref().is_some_and(|x| x.stop_without_source) {
            self.push(unix_ms, NoticeKind::HotspotUp, "Hotspot is starting", "There is internet to share again.");
        }
    }

    /// Lid-closed-mode revert notices; returns whether any notice was added during this observation.
    fn finish_lid_and_count(&mut self, s: &Status, unix_ms: u64, before: usize) -> bool {
        // ---- lid-closed mode reverted
        let lid: BTreeSet<String> = s
            .faults
            .iter()
            .filter_map(|f| match f {
                Fault::BatteryCutoff => Some("battery".to_string()),
                Fault::ThermalRevert => Some("thermal".to_string()),
                _ => None,
            })
            .collect();
        for f in lid.difference(&self.lid_faults).cloned().collect::<Vec<_>>() {
            let why = if f == "battery" { "the battery is low" } else { "the Mac is too hot" };
            self.push(unix_ms, NoticeKind::LidReverted, "Lid-Closed Mode turned off", format!("Turned off because {why}. The Mac will sleep when the lid closes."));
        }
        self.lid_faults = lid;

        self.queue.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{DeviceView, LanView, PhoneStatus};

    fn st(phone: Option<bool>, faults: Vec<Fault>, bridge: bool) -> Status {
        Status {
            state: Some(if faults.iter().any(|f| !f.is_informational()) { RouterState::Degraded(faults.clone()) } else { RouterState::Running }),
            faults,
            phone: phone.map(|holding| PhoneStatus { ifname: "feth0".into(), addr: "10.136.188.36/24".into(), gateway: "10.136.188.61".into(), holding }),
            lan: Some(LanView { bridge_present: bridge, ..Default::default() }),
            ..Default::default()
        }
    }
    const UP: Option<bool> = Some(false);
    const HOLD: Option<bool> = Some(true);

    fn run(n: &mut Notifier, t0: Instant, secs: u64, s: &Status) -> Vec<NoticeKind> {
        let before = n.notices().len();
        n.observe(s, t0 + Duration::from_secs(secs), 1_000 + secs);
        n.notices()[before..].iter().map(|x| x.kind).collect()
    }

    #[test]
    fn blinks_are_quiet_real_disconnects_are_announced_once() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        assert!(run(&mut n, t, 0, &st(UP, vec![], true)).is_empty(), "start is not announced");
        // USB blink: Holding for 3 s then Up
        assert!(run(&mut n, t, 10, &st(HOLD, vec![Fault::PhoneLinkHolding], true)).is_empty());
        assert!(run(&mut n, t, 13, &st(UP, vec![], true)).is_empty());
        // unplugged: Absent; announced only after it settles, once
        assert!(run(&mut n, t, 20, &st(None, vec![Fault::PhoneAbsent], true)).is_empty());
        assert_eq!(run(&mut n, t, 26, &st(None, vec![Fault::PhoneAbsent], true)), vec![NoticeKind::PhoneDisconnected]);
        assert!(run(&mut n, t, 40, &st(None, vec![Fault::PhoneAbsent], true)).is_empty(), "once");
        assert_eq!(run(&mut n, t, 50, &st(UP, vec![], true)), vec![NoticeKind::PhoneConnected]);
        assert!(run(&mut n, t, 51, &st(UP, vec![], true)).is_empty());
    }

    #[test]
    fn a_hotspot_that_stops_without_internet_says_so_once() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        let settings = crate::settings::Settings { stop_without_source: true, ..Default::default() };
        let on = |s: Status| Status { enabled: true, settings: Some(settings.clone()), ..s };
        let waiting = || on(Status { state: Some(RouterState::Off), waiting_for_source: true, ..Default::default() });
        let gone = || on(st(None, vec![Fault::PhoneAbsent], true));
        assert!(run(&mut n, t, 0, &waiting()).is_empty(), "switched on without a source: the menu says it");
        assert!(run(&mut n, t, 5, &on(st(UP, vec![], false))).is_empty());
        assert!(run(&mut n, t, 20, &on(st(UP, vec![], true))).is_empty());
        assert!(run(&mut n, t, 30, &gone()).is_empty());
        assert!(run(&mut n, t, 60, &gone()).is_empty(), "one message, and only if it does stop");
        assert_eq!(run(&mut n, t, 90, &waiting()), [NoticeKind::HotspotDown]);
        assert!(run(&mut n, t, 200, &waiting()).is_empty());
        assert_eq!(run(&mut n, t, 300, &on(st(UP, vec![], false))), [NoticeKind::HotspotUp]);
        assert!(run(&mut n, t, 320, &on(st(UP, vec![], true))).is_empty());
        // Routing switched off while it waits: the user did that
        run(&mut n, t, 400, &waiting());
        assert!(run(&mut n, t, 410, &Status { state: Some(RouterState::Off), settings: Some(settings.clone()), ..Default::default() }).is_empty());
    }

    #[test]
    fn a_lost_phone_is_told_with_what_carries_the_hotspot_now() {
        for (source, says) in [(None, "no internet until"), (Some("ethernet"), "the cable"), (Some("wifi"), "own Wi-Fi")] {
            let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
            let t = Instant::now();
            run(&mut n, t, 0, &st(UP, vec![], true));
            let now = Status { active_source: source.map(Into::into), ..st(None, vec![], true) };
            run(&mut n, t, 20, &now);
            assert_eq!(run(&mut n, t, 26, &now), [NoticeKind::PhoneDisconnected]);
            assert!(n.notices().last().unwrap().body.contains(says), "{:?}", n.notices().last());
        }
    }

    #[test]
    fn a_phone_without_internet_is_told_once_and_a_blink_is_not_its_return() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        let off = || vec![Fault::PhoneNoInternet];
        run(&mut n, t, 0, &st(UP, vec![], true));
        assert_eq!(run(&mut n, t, 60, &st(UP, off(), true)), [NoticeKind::PhoneNoInternet]);
        assert!(run(&mut n, t, 62, &st(UP, off(), true)).is_empty());
        assert!(run(&mut n, t, 64, &st(HOLD, vec![Fault::PhoneLinkHolding], true)).is_empty());
        assert!(run(&mut n, t, 66, &st(UP, off(), true)).is_empty());
        assert_eq!(run(&mut n, t, 90, &st(UP, vec![], true)), [NoticeKind::PhoneInternetBack]);
        // the phone is unplugged while offline: that is told, and a new one starts afresh
        assert_eq!(run(&mut n, t, 100, &st(UP, off(), true)), [NoticeKind::PhoneNoInternet]);
        run(&mut n, t, 110, &st(None, vec![Fault::PhoneAbsent], true));
        assert_eq!(run(&mut n, t, 120, &st(None, vec![Fault::PhoneAbsent], true)), [NoticeKind::PhoneDisconnected]);
        assert_eq!(run(&mut n, t, 130, &st(UP, vec![], true)), [NoticeKind::PhoneConnected]);
    }

    #[test]
    fn power_cut_notices_say_what_happens_and_what_is_missing() {
        let told = |sharing_on: Option<bool>, applying: bool, views: &[(BackupView, bool)]| {
            let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
            let t = Instant::now();
            for (i, (view, on_ac)) in views.iter().enumerate() {
                let mut s = st(UP, vec![], false);
                (s.backup, s.sharing_on, s.sharing_applying) = (*view, sharing_on, applying);
                s.power = Some(crate::ipc::PowerView { on_ac: *on_ac, ..Default::default() });
                run(&mut n, t, i as u64, &s);
            }
            n.notices().iter().filter(|x| x.kind == NoticeKind::PowerCut).map(|x| format!("{}. {}", x.title, x.body)).collect::<Vec<_>>()
        };
        use BackupView::*;
        let t = told(Some(true), false, &[(Ready, true), (NotReady, false), (WaitingForPhone, false), (Sharing, false), (Sharing, true), (NotReady, true), (Ready, true)]);
        assert_eq!(t.len(), 3, "{t:?}");
        assert!(t[0].contains("phone is missing") && t[1].contains("hotspot is starting") && t[2].contains("Power is back"));
        // Internet Sharing is off: nothing would start, and saying so is the only useful thing
        let t = told(Some(false), false, &[(Ready, true), (WaitingForPhone, false), (Sharing, false)]);
        assert!(t.len() == 2 && t.iter().all(|x| x.contains("Internet Sharing") && !x.contains("by itself") && !x.contains("is starting")), "{t:?}");
        // off only for a moment, by Lanloom's own change
        assert!(told(Some(false), true, &[(Ready, true), (Sharing, false)])[0].contains("hotspot is starting"));
        // the user stopped it; a broker that starts in the middle repeats nothing
        assert_eq!(told(Some(true), false, &[(Sharing, false), (NotReady, false)]).len(), 0);
    }

    #[test]
    fn phone_held_by_another_app_is_told_once_and_not_as_a_disconnect() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        let busy = || vec![Fault::PhoneInUse("AndroidTether (pid 526)".into())];
        run(&mut n, t, 0, &st(UP, vec![], true));
        run(&mut n, t, 10, &st(HOLD, vec![Fault::PhoneLinkHolding], true));
        // the other app took the phone during the hold: when the hold ends the link is "in use", never "disconnected"
        run(&mut n, t, 40, &st(None, busy(), true));
        assert_eq!(run(&mut n, t, 46, &st(None, busy(), true)), vec![NoticeKind::PhoneInUse]);
        assert!(n.notices().last().unwrap().body.starts_with("AndroidTether (pid 526) holds"));
        assert!(run(&mut n, t, 100, &st(None, busy(), true)).is_empty(), "once");
        assert_eq!(run(&mut n, t, 120, &st(UP, vec![], true)), vec![NoticeKind::PhoneConnected]);
        // at boot, before the link was ever up: still told (the other app won the race)
        let mut m = Notifier::new(BTreeSet::from(["x".to_string()]));
        run(&mut m, t, 0, &st(None, busy(), true));
        assert_eq!(run(&mut m, t, 6, &st(None, busy(), true)), vec![NoticeKind::PhoneInUse]);
    }

    #[test]
    fn tethering_off_and_phone_never_seen() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        run(&mut n, t, 0, &st(None, vec![Fault::PhoneAbsent], true));
        assert!(run(&mut n, t, 30, &st(None, vec![Fault::PhoneAbsent], true)).is_empty(), "never up: no nagging");
        run(&mut n, t, 31, &st(None, vec![Fault::PhoneTetheringOff], true));
        assert_eq!(run(&mut n, t, 37, &st(None, vec![Fault::PhoneTetheringOff], true)), vec![NoticeKind::TetheringOff]);
        assert_eq!(run(&mut n, t, 40, &st(UP, vec![], true)), vec![NoticeKind::PhoneConnected]);
    }

    #[test]
    fn hotspot_down_and_back() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        run(&mut n, t, 0, &st(UP, vec![], true));
        run(&mut n, t, 10, &st(UP, vec![Fault::SharingOff], false));
        assert_eq!(run(&mut n, t, 16, &st(UP, vec![Fault::SharingOff], false)), vec![NoticeKind::HotspotDown]);
        assert_eq!(run(&mut n, t, 30, &st(UP, vec![], true)), vec![NoticeKind::HotspotUp]);
        // a brief flap (< 5 s) is quiet
        run(&mut n, t, 60, &st(UP, vec![Fault::SharingOff], false));
        assert!(run(&mut n, t, 62, &st(UP, vec![], true)).is_empty());
    }

    #[test]
    fn routing_off_is_silent_and_resets() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        run(&mut n, t, 0, &st(UP, vec![], true));
        let off = Status { state: Some(RouterState::Off), ..Default::default() };
        assert!(run(&mut n, t, 10, &off).is_empty());
        assert!(run(&mut n, t, 100, &off).is_empty());
    }

    #[test]
    fn a_mac_cycling_client_cannot_grow_the_seen_list_or_flood_notices() {
        let dev = |i: usize| DeviceView { mac: format!("02:00:00:00:{:02x}:{:02x}", i / 256, i % 256), name: "x".into(), online: true, ..Default::default() };
        let full: BTreeSet<String> = (0..MAX_SEEN).map(|i| format!("seen-{i}")).collect();
        let mut n = Notifier::new(full);
        let t = Instant::now();
        let mut s = st(UP, vec![], true);
        run(&mut n, t, 0, &s);
        for i in 0..50 {
            s.devices = vec![dev(i)];
            let k = run(&mut n, t, 1 + i as u64, &s);
            assert!(k.is_empty(), "no joined / left notices for MACs it cannot remember: {k:?}");
        }
        assert_eq!(n.seen.len(), MAX_SEEN, "the list does not grow");
        assert!(!n.take_seen_dirty(), "nothing to rewrite on disk");
    }

    #[test]
    fn new_devices_and_first_run_and_lid() {
        let dev = |mac: &str| DeviceView { mac: mac.into(), name: "Moto".into(), ip: Some("192.168.2.16".into()), online: true, ..Default::default() };
        let mut n = Notifier::new(BTreeSet::new());
        let t = Instant::now();
        let mut s = st(UP, vec![], true);
        s.devices = vec![dev("aa:aa:aa:aa:aa:01")];
        assert!(run(&mut n, t, 0, &s).is_empty(), "first-ever run learns silently");
        assert!(n.take_seen_dirty());
        s.devices.push(dev("aa:aa:aa:aa:aa:02"));
        let k = run(&mut n, t, 1, &s);
        assert_eq!(k, vec![NoticeKind::NewDevice]);
        assert_eq!(n.notices().last().unwrap().body, "Moto (192.168.2.16) joined for the first time.");
        assert!(run(&mut n, t, 2, &s).is_empty());
        let mut s2 = st(UP, vec![Fault::BatteryCutoff], true);
        s2.devices = s.devices.clone();
        assert_eq!(run(&mut n, t, 3, &s2), vec![NoticeKind::LidReverted]);
        assert!(run(&mut n, t, 4, &s2).is_empty());
        let ids: Vec<u64> = n.notices().iter().map(|x| x.id).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids increase");
    }

    #[test]
    fn known_devices_joining_and_leaving_are_announced_but_not_at_start() {
        let dev = |mac: &str, name: &str, online: bool| DeviceView { mac: mac.into(), name: name.into(), ip: Some("192.168.2.19".into()), online, ..Default::default() };
        let mut n = Notifier::new(BTreeSet::from(["a".to_string(), "b".to_string()]));
        let t = Instant::now();
        let mut s = st(UP, vec![], true);
        s.devices = vec![dev("a", "Realme", true)];
        assert!(run(&mut n, t, 0, &s).is_empty(), "already connected at start: quiet");
        s.devices = vec![dev("a", "Realme", true), dev("b", "iPhone", true)];
        assert_eq!(run(&mut n, t, 1, &s), vec![NoticeKind::DeviceJoined]);
        assert_eq!(n.notices().last().unwrap().title, "iPhone connected");
        s.devices = vec![dev("a", "Realme", false), dev("b", "iPhone", true)];
        assert_eq!(run(&mut n, t, 2, &s), vec![NoticeKind::DeviceLeft]);
        assert_eq!(n.notices().last().unwrap().title, "Realme left");
        s.devices = vec![dev("b", "iPhone", true)]; // gone from the list entirely: nothing more to say
        assert!(run(&mut n, t, 3, &s).is_empty());
        s.devices = vec![];
        assert_eq!(run(&mut n, t, 4, &s), vec![NoticeKind::DeviceLeft]);
        let off = Status { state: Some(RouterState::Off), ..Default::default() };
        run(&mut n, t, 5, &off);
        s.devices = vec![dev("b", "iPhone", true)];
        assert!(run(&mut n, t, 6, &s).is_empty(), "after routing is switched back on: quiet again");
    }

    #[test]
    fn sharing_restart_or_wake_is_not_a_flood_of_device_notices() {
        let dev = |mac: &str| DeviceView { mac: mac.into(), name: mac.into(), online: true, ..Default::default() };
        let mut n = Notifier::new(BTreeSet::from(["a".to_string(), "b".to_string()]));
        let t = Instant::now();
        let mut s = st(UP, vec![], true);
        s.devices = vec![dev("a"), dev("b")];
        run(&mut n, t, 0, &s);
        // Sharing restarts (Hotspot Settings Apply): bridge gone, devices gone, then all back
        let down = st(UP, vec![Fault::SharingOff], false);
        let k = run(&mut n, t, 10, &down);
        assert!(!k.contains(&NoticeKind::DeviceLeft), "{k:?}");
        let k = run(&mut n, t, 12, &s);
        assert!(!k.contains(&NoticeKind::DeviceJoined), "{k:?}");
        // wake: list empty then back, inside the quiet window
        n.after_wake(t + Duration::from_secs(100));
        let mut empty = s.clone();
        empty.devices.clear();
        assert!(run(&mut n, t, 100, &empty).is_empty());
        assert!(run(&mut n, t, 130, &s).is_empty());
        // after the window, a real leave is told again
        run(&mut n, t, 200, &s);
        let mut one = s.clone();
        one.devices = vec![dev("a")];
        assert_eq!(run(&mut n, t, 210, &one), vec![NoticeKind::DeviceLeft]);
    }

    #[test]
    fn wake_reconnect_is_quiet_but_a_real_outage_after_wake_is_still_told() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        run(&mut n, t, 0, &st(UP, vec![], true));
        // wake: the phone is gone for 20 s while USB re-enumerates, then back — no notices
        n.after_wake(t + Duration::from_secs(100));
        run(&mut n, t, 100, &st(None, vec![Fault::PhoneAbsent], false));
        assert!(run(&mut n, t, 115, &st(None, vec![Fault::PhoneAbsent], false)).is_empty());
        assert!(run(&mut n, t, 120, &st(UP, vec![], true)).is_empty(), "back within the quiet window");
        // next wake: the phone does not come back — told once the window ends
        n.after_wake(t + Duration::from_secs(300));
        run(&mut n, t, 300, &st(None, vec![Fault::PhoneAbsent], true));
        assert!(run(&mut n, t, 340, &st(None, vec![Fault::PhoneAbsent], true)).is_empty());
        assert_eq!(run(&mut n, t, 361, &st(None, vec![Fault::PhoneAbsent], true)), vec![NoticeKind::PhoneDisconnected]);
    }

    #[test]
    fn data_warning_once_per_day() {
        use crate::ipc::{DayView, TrafficView};
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        n.set_data_warning_mb(1000);
        let t = Instant::now();
        let with = |bytes: u64, day: &str| {
            let mut s = st(UP, vec![], true);
            s.traffic = Some(TrafficView { today_mobile_bytes: bytes, days: vec![DayView { date: day.into(), ..Default::default() }], ..Default::default() });
            s
        };
        assert!(run(&mut n, t, 0, &with(900_000_000, "2026-12-08")).is_empty());
        assert_eq!(run(&mut n, t, 1, &with(1_000_000_001, "2026-12-08")), vec![NoticeKind::DataWarning]);
        assert!(run(&mut n, t, 2, &with(2_000_000_000, "2026-12-08")).is_empty(), "once a day");
        assert_eq!(run(&mut n, t, 3, &with(1_500_000_000, "2026-12-09")), vec![NoticeKind::DataWarning]);
        let mut off = with(1_500_000_000, "2026-12-10");
        off.state = Some(RouterState::Off);
        assert_eq!(run(&mut n, t, 4, &off), vec![NoticeKind::DataWarning], "Routing off, the Mac online through the phone");
        n.set_data_warning_mb(0);
        assert!(run(&mut n, t, 5, &with(9_000_000_000, "2026-12-11")).is_empty(), "off");
    }

    #[test]
    fn queue_is_bounded() {
        let mut n = Notifier::new(BTreeSet::from(["x".to_string()]));
        let t = Instant::now();
        for i in 0..60u64 {
            let mut s = st(UP, vec![], true);
            s.devices = vec![DeviceView { mac: format!("m{i}"), online: true, ..Default::default() }];
            run(&mut n, t, i, &s);
        }
        assert_eq!(n.notices().len(), KEEP);
    }
}
