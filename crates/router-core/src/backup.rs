//! Power-cut backup (a setting, off by default). A power cut takes the home router down with it: the Mac falls back to
//! its battery and loses its Wi-Fi within moments. Then routing starts by itself as soon as the phone is there, and
//! stops by itself once the power has been back for a while.
//!
//! Pure: the broker core feeds it facts on every pass and wakes up at `next_check`. Losing only the charger is not a
//! power cut (the Wi-Fi stays), and neither is losing only the Wi-Fi (the power stays).
//!
//! Times are awake time (`Instant` stands still while the Mac sleeps); the core reports each wake (`after_wake`), so
//! nothing seen before a sleep is taken for something that just happened.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

/// The Wi-Fi counts as "was there with the power" when it was seen this recently before the power went.
pub const WIFI_RECENT: Duration = Duration::from_secs(120);
/// After the power goes, the Wi-Fi has this long to go too. Later than that it is something else (walked away).
pub const CUT_WINDOW: Duration = Duration::from_secs(180);
/// The Wi-Fi must stay gone this long (a short drop is not a dead router).
pub const WIFI_GONE: Duration = Duration::from_secs(20);
/// The power must stay back this long before sharing stops: it flickers, and the router needs minutes to boot.
pub const POWER_BACK: Duration = Duration::from_secs(180);
/// A broker that restarts resumes a backup it was running this recently (see `resume`).
pub const RESUME_WITHIN: Duration = Duration::from_secs(300);
/// On power, the Mac is kept awake this long without its Wi-Fi (the router restarts, or boots after a cut): asleep it
/// would miss the next cut.
pub const REJOIN: Duration = Duration::from_secs(600);
/// On battery, the Mac is kept awake this long for the phone to be plugged in. Not longer: this may also be a Mac
/// that was unplugged, closed and put in a bag. The backup still starts when the phone comes later, once it is awake.
pub const WAIT_AWAKE: Duration = Duration::from_secs(600);
/// After sleeping this long, a cut from before says nothing about now.
pub const STALE: Duration = Duration::from_secs(2 * 3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// The setting is on and the backup may act (Routing is not already on by hand, the phone may be the source).
    pub armed: bool,
    pub on_ac: bool,
    /// The Mac is on a Wi-Fi network as a client. Meaningless (and ignored) while the backup shares: the radio is the
    /// hotspot then.
    pub wifi: bool,
    /// The phone link is up.
    pub phone_up: bool,
}

/// What the app shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackupView {
    /// The setting is off, or Routing is on by hand.
    #[default]
    Off,
    /// The setting is on, but a cut would not be recognised now: not on power, or not on a Wi-Fi network.
    NotReady,
    /// On power and on Wi-Fi: watching.
    Ready,
    /// A power cut, and no phone with USB tethering on yet.
    WaitingForPhone,
    /// A power cut: sharing the phone's internet.
    Sharing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    Idle,
    /// The power just went. Does the Wi-Fi go too?
    Suspect { since: Instant, wifi_gone: Option<Instant> },
    /// A power cut, waiting for the phone.
    Cut { since: Instant },
    /// A power cut, routing.
    Sharing { power_back: Option<Instant> },
    /// The user stopped it: nothing more until the power is back.
    Dismissed,
    /// The Mac slept through the rest of a cut. For one pass: does it wake at home, or somewhere else?
    Overslept,
}

#[derive(Debug, Default)]
pub struct Backup {
    phase: Phase,
    armed: bool,
    /// Power state of the previous pass (`None` = not seen yet: a broker that starts on battery saw no cut).
    was_on_ac: Option<bool>,
    /// On power: when the Wi-Fi was last seen.
    wifi_on_ac: Option<Instant>,
    /// On power: stay awake until then for the Wi-Fi to come back.
    rejoin_until: Option<Instant>,
    /// `rejoin_until` was set by the end of a cut, and the Wi-Fi was not back yet: when the power goes again in that
    /// time, it is a cut although there was no Wi-Fi to lose.
    after_cut: bool,
}

impl Backup {
    /// Feed the current facts. Returns true when `active` changed.
    pub fn observe(&mut self, now: Instant, f: Facts) -> bool {
        let before = self.active();
        self.armed = f.armed;
        let lost_power = self.was_on_ac == Some(true) && !f.on_ac;
        self.was_on_ac = Some(f.on_ac);
        if !f.armed {
            // (Dismissed is kept: switching Routing on and off by hand during the cut must not re-arm it)
            if self.phase != Phase::Dismissed || f.on_ac {
                self.phase = Phase::Idle;
            }
            self.wifi_on_ac = None;
            self.rejoin_until = None;
            self.after_cut = false;
            return before != self.active();
        }
        self.phase = if f.on_ac { self.on_power(now, f) } else { self.on_battery(now, f, lost_power) };
        before != self.active()
    }

    fn on_power(&mut self, now: Instant, f: Facts) -> Phase {
        match self.phase {
            Phase::Sharing { power_back } => {
                let since = power_back.unwrap_or(now);
                if now.saturating_duration_since(since) >= POWER_BACK {
                    self.cut_over(now);
                    Phase::Idle
                } else {
                    Phase::Sharing { power_back: Some(since) }
                }
            }
            _ => {
                if matches!(self.phase, Phase::Suspect { .. } | Phase::Cut { .. } | Phase::Overslept) {
                    self.cut_over(now);
                } else if self.phase == Phase::Dismissed {
                    self.wifi_on_ac = None; // seen before that cut: a flicker must not undo the user's "off"
                }
                if f.wifi {
                    self.wifi_on_ac = Some(now);
                    self.rejoin_until = Some(now + REJOIN);
                    self.after_cut = false;
                }
                Phase::Idle
            }
        }
    }

    /// The power is back: time for the router to boot and the Mac to rejoin its Wi-Fi, ready for the next cut.
    fn cut_over(&mut self, now: Instant) {
        self.rejoin_until = Some(now + REJOIN);
        self.after_cut = true;
    }

    fn on_battery(&mut self, now: Instant, f: Facts, lost_power: bool) -> Phase {
        let again = std::mem::take(&mut self.after_cut) & self.rejoin_until.take().is_some_and(|t| now < t);
        match self.phase {
            Phase::Idle => {
                if lost_power && (self.wifi_recent(now) || again) {
                    Phase::Suspect { since: now, wifi_gone: (!f.wifi).then_some(now) }
                } else {
                    Phase::Idle
                }
            }
            Phase::Suspect { since, .. } if f.wifi => {
                if now.saturating_duration_since(since) >= CUT_WINDOW {
                    Phase::Idle // only the charger was unplugged
                } else {
                    Phase::Suspect { since, wifi_gone: None }
                }
            }
            Phase::Suspect { since, wifi_gone } => {
                let gone = wifi_gone.unwrap_or(now);
                if now.saturating_duration_since(gone) >= WIFI_GONE {
                    Self::cut(now, f)
                } else {
                    Phase::Suspect { since, wifi_gone: Some(gone) }
                }
            }
            // back on some Wi-Fi: the Mac has internet, and the user may want it to stay there
            Phase::Cut { .. } if f.wifi => Phase::Idle,
            Phase::Cut { since } => Self::cut(since, f),
            // the phone may blink, reboot or be swapped: sharing goes on until the power is back
            Phase::Sharing { .. } => Phase::Sharing { power_back: None },
            Phase::Dismissed => Phase::Dismissed,
            Phase::Overslept => Phase::Idle,
        }
    }

    fn cut(since: Instant, f: Facts) -> Phase {
        if f.phone_up { Phase::Sharing { power_back: None } } else { Phase::Cut { since } }
    }

    fn wifi_recent(&self, now: Instant) -> bool {
        self.wifi_on_ac.is_some_and(|t| now.saturating_duration_since(t) <= WIFI_RECENT)
    }

    /// The Mac woke after sleeping `slept`. What was last seen before the sleep is no longer recent: a Mac unplugged,
    /// carried off and opened elsewhere must not look like one whose power and Wi-Fi went a moment ago.
    pub fn after_wake(&mut self, slept: Duration) {
        self.was_on_ac = None;
        self.wifi_on_ac = None;
        self.rejoin_until = None;
        self.after_cut = false;
        match self.phase {
            Phase::Suspect { .. } => self.phase = Phase::Idle,
            Phase::Cut { .. } | Phase::Sharing { .. } if slept >= STALE => self.phase = Phase::Overslept,
            _ => {}
        }
    }

    /// Routing should run because of the power cut.
    pub fn active(&self) -> bool {
        matches!(self.phase, Phase::Sharing { .. })
    }

    /// A power cut was recognised, or may just be starting (the phone link must be open to see the phone).
    pub fn pending(&self) -> bool {
        matches!(self.phase, Phase::Suspect { .. } | Phase::Cut { .. })
    }

    /// The Mac should stay awake for this although it shares nothing: on power to notice the cut, and after it for the
    /// phone to be plugged in. A sleeping Mac can do neither.
    pub fn standby(&self, now: Instant) -> bool {
        match self.phase {
            Phase::Suspect { .. } => true,
            Phase::Cut { since } => now.saturating_duration_since(since) < WAIT_AWAKE,
            Phase::Idle => self.armed && self.rejoin_until.is_some_and(|t| now < t),
            Phase::Sharing { .. } | Phase::Dismissed | Phase::Overslept => false,
        }
    }

    /// The user stopped sharing: stay off until the power is back.
    pub fn dismiss(&mut self) {
        if self.active() || self.pending() {
            self.phase = Phase::Dismissed;
        }
    }

    /// What a restarted broker needs to go on (see `resume`); `None`: nothing.
    pub fn mark(&self) -> Option<&'static str> {
        match self.phase {
            Phase::Sharing { .. } => Some("sharing"),
            Phase::Cut { .. } => Some("waiting"),
            _ => None,
        }
    }

    /// The broker restarted during a power cut (a crash, an update): go on where `mark` was. If the power is back
    /// meanwhile, the normal wait applies.
    pub fn resume(&mut self, now: Instant, mark: &str) {
        self.phase = match mark {
            "sharing" => Phase::Sharing { power_back: None },
            "waiting" => Phase::Cut { since: now },
            _ => return,
        };
    }

    /// When the decision may change without any event (the end of a stay-awake is left to the regular passes).
    pub fn next_check(&self) -> Option<Instant> {
        match self.phase {
            Phase::Suspect { wifi_gone: Some(t), .. } => Some(t + WIFI_GONE),
            Phase::Suspect { since, wifi_gone: None } => Some(since + CUT_WINDOW),
            Phase::Sharing { power_back: Some(t) } => Some(t + POWER_BACK),
            _ => None,
        }
    }

    pub fn view(&self, now: Instant) -> BackupView {
        match self.phase {
            Phase::Sharing { .. } => BackupView::Sharing,
            Phase::Cut { .. } => BackupView::WaitingForPhone,
            _ if !self.armed => BackupView::Off,
            Phase::Idle if self.was_on_ac == Some(true) && self.wifi_recent(now) => BackupView::Ready,
            _ => BackupView::NotReady,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        b: Backup,
        now: Instant,
        f: Facts,
    }
    impl T {
        /// At home: on power, on the router's Wi-Fi, armed, no phone.
        fn home() -> Self {
            let mut t = Self {
                b: Backup::default(),
                now: Instant::now(),
                f: Facts { armed: true, on_ac: true, wifi: true, phone_up: false },
            };
            t.after(0);
            t
        }
        fn after(&mut self, secs: u64) -> bool {
            self.now += Duration::from_secs(secs);
            self.b.observe(self.now, self.f);
            self.b.active()
        }
        fn view(&self) -> BackupView {
            self.b.view(self.now)
        }
        fn standby(&self) -> bool {
            self.b.standby(self.now)
        }
        /// Pass time in 5 s passes.
        fn pass(&mut self, secs: u64) -> bool {
            for _ in 0..secs / 5 {
                self.after(5);
            }
            self.b.active()
        }
    }

    #[test]
    fn power_cut_with_the_phone_there_starts_and_ends_by_itself() {
        let mut t = T::home();
        t.f.phone_up = true;
        assert!(!t.pass(600), "at home nothing starts");
        assert_eq!(t.view(), BackupView::Ready);
        t.f.on_ac = false;
        assert!(!t.after(1), "the power is gone, the Wi-Fi still there");
        t.f.wifi = false;
        t.after(4);
        assert!(!t.after(19), "not yet: the Wi-Fi may come back");
        assert!(t.after(1), "20 s without Wi-Fi: a power cut");
        assert_eq!(t.view(), BackupView::Sharing);
        // hours, with the phone blinking and rebooting
        t.f.phone_up = false;
        assert!(t.pass(3 * 3600), "a phone that drops out does not end it");
        // the power comes back, flickers, comes back
        t.f.on_ac = true;
        t.f.phone_up = true;
        assert!(t.pass(60));
        t.f.on_ac = false;
        assert!(t.after(5), "a flicker: still sharing");
        t.f.on_ac = true;
        assert!(t.after(1));
        assert!(t.after(179), "the wait starts over");
        assert!(!t.after(1), "3 min of power: the router is up again");
        assert_eq!(t.b.next_check(), None);
        // a closed Mac must stay awake until it is back on the Wi-Fi, or it sleeps through the next cut
        assert!(t.standby() && t.view() == BackupView::NotReady);
        assert!(!t.pass(300) && t.standby());
        t.f.wifi = true;
        t.after(5);
        assert_eq!(t.view(), BackupView::Ready);
    }

    #[test]
    fn waits_for_the_phone_however_long_it_takes() {
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, ..t.f };
        assert!(!t.pass(30));
        assert_eq!(t.view(), BackupView::WaitingForPhone);
        assert!(t.b.pending() && t.standby());
        assert!(!t.pass(570) && t.standby());
        assert!(!t.pass(1800));
        assert!(!t.standby(), "in a bag, or nobody comes: it may sleep");
        assert!(t.b.pending());
        t.f.phone_up = true;
        assert!(t.after(1), "plugged in half an hour later");
    }

    /// The router needs minutes to boot: the power is back before the Wi-Fi is.
    #[test]
    fn after_a_cut_it_stays_awake_for_the_wifi_and_knows_the_next_cut_without_it() {
        for (cut_secs, phone) in [(10, false), (10, true), (300, false), (300, true)] {
            let mut t = T::home();
            t.f = Facts { on_ac: false, wifi: false, phone_up: phone, ..t.f };
            t.pass(cut_secs);
            t.f.on_ac = true;
            t.after(1);
            for _ in 0..60 {
                assert!(t.standby() || t.b.active(), "asleep it would miss the next cut (cut of {cut_secs} s, phone {phone})");
                t.after(5);
            }
            // the power goes again before the Wi-Fi was ever back
            assert!(!t.b.active());
            t.f.on_ac = false;
            t.after(1);
            assert!(t.standby());
            t.f.phone_up = true;
            assert!(!t.after(15), "the Wi-Fi may come back");
            assert!(t.after(5), "the same as the first cut (cut of {cut_secs} s, phone {phone})");
        }
        // a flicker while waiting for the phone
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, ..t.f };
        t.pass(600);
        t.f.on_ac = true;
        t.after(3);
        t.f.on_ac = false;
        t.pass(30);
        assert_eq!(t.view(), BackupView::WaitingForPhone);
        t.f.phone_up = true;
        assert!(t.after(1));
        // not for ever: the Wi-Fi never came back, and much later the charger is unplugged
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
        t.pass(60);
        t.f.on_ac = true;
        t.pass(180 + 600 + 10);
        assert!(!t.standby());
        t.f.on_ac = false;
        assert!(!t.pass(600));
        // the user said no: a flicker does not undo that
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
        t.pass(60);
        t.b.dismiss();
        t.f.on_ac = true;
        t.after(3);
        t.f.on_ac = false;
        assert!(!t.pass(600));
    }

    #[test]
    fn neither_the_charger_nor_the_wifi_alone_is_a_power_cut() {
        // unplugged, the Wi-Fi stays; much later it goes (left the house)
        let mut t = T::home();
        t.f.phone_up = true;
        t.f.on_ac = false;
        assert!(!t.pass(240));
        assert!(!t.standby(), "nothing to wait for: the Mac may sleep");
        t.f.wifi = false;
        assert!(!t.pass(3600));
        // the router restarts while the power is fine
        let mut t = T::home();
        t.f.phone_up = true;
        t.f.wifi = false;
        assert!(!t.pass(3600));
        assert!(!t.standby(), "no Wi-Fi to watch: the Mac may sleep");
        assert_eq!(t.view(), BackupView::NotReady);
        t.f.on_ac = false;
        assert!(!t.pass(3600), "the Wi-Fi was long gone before the power: not the same event");
        // a short Wi-Fi drop right after unplugging (macOS changes its Wi-Fi power saving)
        let mut t = T::home();
        t.f.phone_up = true;
        t.f = Facts { on_ac: false, wifi: false, ..t.f };
        assert!(!t.after(10));
        t.f.wifi = true;
        assert!(!t.pass(3600));
    }

    #[test]
    fn the_wifi_may_go_a_moment_before_the_power_is_reported() {
        let mut t = T::home();
        t.f.phone_up = true;
        t.f.wifi = false;
        assert!(!t.after(3));
        t.f.on_ac = false;
        t.after(3);
        assert!(t.after(20));
    }

    #[test]
    fn the_user_wins() {
        let cut = || {
            let mut t = T::home();
            t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
            t.after(0);
            assert!(t.after(20));
            t
        };
        // switched off in the menu: stays off for this cut, armed again after it
        let mut t = cut();
        t.b.dismiss();
        assert!(!t.b.active() && !t.standby());
        assert!(!t.pass(3600));
        t.f = Facts { on_ac: true, wifi: true, ..t.f };
        t.after(5);
        assert_eq!(t.view(), BackupView::Ready);
        t.f = Facts { on_ac: false, wifi: false, ..t.f };
        t.after(5);
        assert!(t.after(20), "the next cut counts again");
        // dismissed, then Routing on and off by hand: still dismissed
        let mut t = cut();
        t.b.dismiss();
        t.f.armed = false;
        t.after(5);
        t.f.armed = true;
        assert!(!t.pass(600));
        // the setting switched off while sharing
        let mut t = cut();
        t.f.armed = false;
        assert!(!t.after(1));
        // dismissing nothing is nothing
        let mut t = T::home();
        t.b.dismiss();
        assert_eq!(t.view(), BackupView::Ready);
    }

    #[test]
    fn another_wifi_while_waiting_ends_the_wait() {
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, ..t.f };
        t.pass(60);
        t.f.wifi = true;
        t.after(5);
        assert!(!t.b.pending());
        t.f.phone_up = true;
        assert!(!t.pass(600), "it has internet: the radio is left alone");
    }

    #[test]
    fn a_broker_restart_resumes_or_ends_after_the_wait() {
        let mut t = T::home();
        t.b = Backup::default();
        t.b.resume(t.now, "sharing");
        t.f = Facts { on_ac: false, wifi: false, phone_up: false, ..t.f };
        assert!(t.after(1), "goes on without having seen the cut");
        assert_eq!(t.b.mark(), Some("sharing"));
        t.b = Backup::default();
        t.b.resume(t.now, "waiting");
        assert!(!t.after(1));
        assert_eq!((t.view(), t.b.mark()), (BackupView::WaitingForPhone, Some("waiting")));
        t.b = Backup::default();
        t.b.resume(t.now, "");
        assert_eq!(t.b.mark(), None);
        t.b.resume(t.now, "sharing");
        t.f.on_ac = true;
        assert!(t.after(1));
        assert!(!t.after(180));
        // a broker that merely starts on battery starts nothing
        t.b = Backup::default();
        t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
        assert!(!t.pass(3600));
    }

    #[test]
    fn a_wake_elsewhere_is_not_a_power_cut() {
        // at home on power, closed (no stay-awake), unplugged, opened in a café: no Wi-Fi, on battery, phone plugged in
        let mut t = T::home();
        t.pass(600);
        t.b.after_wake(Duration::from_secs(1800));
        t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
        assert!(!t.pass(3600), "the hotspot must not start by itself");
        assert!(!t.standby());
        // the lid closed while it was not yet clear whether it was a cut
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
        t.after(5);
        assert!(t.b.pending());
        t.b.after_wake(Duration::from_secs(60));
        assert!(!t.pass(3600));
        // a recognised cut, asleep after the wait: opened 20 min later with the phone it goes on, a day later not
        for (slept, on) in [(1200, true), (24 * 3600, false)] {
            let mut t = T::home();
            t.f = Facts { on_ac: false, wifi: false, ..t.f };
            t.pass(700);
            assert_eq!(t.view(), BackupView::WaitingForPhone);
            t.b.after_wake(Duration::from_secs(slept));
            t.after(5);
            t.f.phone_up = true;
            assert_eq!(t.after(5), on, "slept {slept} s");
        }
        // sharing goes on over a short sleep; opened a day later somewhere else, no hotspot comes up
        for (slept, on) in [(1200, true), (24 * 3600, false)] {
            let mut t = T::home();
            t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
            assert!(t.pass(30));
            t.b.after_wake(Duration::from_secs(slept));
            assert_eq!(t.after(5), on, "slept {slept} s");
            assert_eq!(t.pass(600), on);
            assert!(!t.standby());
        }
        // but when it slept at home (battery empty) until the power came back, it waits for the router's Wi-Fi
        let mut t = T::home();
        t.f = Facts { on_ac: false, wifi: false, phone_up: true, ..t.f };
        assert!(t.pass(30));
        t.b.after_wake(Duration::from_secs(6 * 3600));
        t.f.on_ac = true;
        assert!(!t.after(5) && t.standby());
        // a normal wake at home: ready again as soon as the Wi-Fi is
        let mut t = T::home();
        t.b.after_wake(Duration::from_secs(3600));
        assert_eq!(t.view(), BackupView::NotReady);
        t.after(5);
        assert_eq!(t.view(), BackupView::Ready);
    }

    #[test]
    fn routing_by_hand_shows_off() {
        let mut t = T::home();
        t.f.armed = false;
        t.after(5);
        assert_eq!(t.view(), BackupView::Off);
        assert!(!t.standby());
    }

    /// Every deadline must lie ahead once its pass has run, or the broker's loop would spin on it.
    #[test]
    fn no_deadline_stays_due() {
        let mut t = T::home();
        for (ac, wifi, phone) in
            [(true, true, false), (false, true, false), (false, false, false), (false, false, true), (true, false, true), (true, true, true)]
        {
            t.f = Facts { on_ac: ac, wifi, phone_up: phone, ..t.f };
            for _ in 0..80 {
                t.after(5);
                assert!(t.b.next_check().is_none_or(|d| d > t.now), "{:?}", t.b);
            }
        }
    }
}
