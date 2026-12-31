//! "Stop the hotspot without internet" (a setting, off by default). With Routing on, the hotspot runs only while a phone
//! or a cable brings internet: a while after both are gone it stops, which gives the Wi-Fi radio back to the Mac, and it
//! starts again as soon as one of them is there.
//!
//! Pure, like `backup`: the broker core feeds it facts on every pass and wakes up at `next_check`. Gone means unplugged
//! (or USB tethering off), not "no answer from the internet". The Mac's own Wi-Fi is no reason to start a Wi-Fi hotspot:
//! that would take the radio away from it, lose its source, stop, and start again for ever.

use std::time::Duration;

use tokio::time::Instant;

use crate::config::UplinkSource;

/// Phone and cable must be gone this long before the hotspot stops: USB drops for a few seconds now and then, and in a
/// power cut the phone may be on its way.
pub const GONE: Duration = Duration::from_secs(60);
/// On battery, the Mac is kept awake this long for something to be plugged in. Not longer: it may be in a bag.
pub const WAIT_AWAKE: Duration = Duration::from_secs(600);

/// What would carry the hotspot's traffic now, the Mac's own Wi-Fi left out (unless only wired ports are shared).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Up,
    /// The phone link is being held through a USB blink: neither there nor gone.
    Blinking,
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// The setting is on and applies: Routing is on (not stopped by "Stop Sharing & Quit"), and see `applies`.
    pub armed: bool,
    pub source: Source,
    /// The hotspot is up, or routing runs. Only read when `armed` turns true.
    pub sharing: bool,
    pub on_ac: bool,
}

/// Sharing the Mac's own Wi-Fi leaves the Wi-Fi hotspot down anyway: there is nothing to stop.
pub fn applies(source: UplinkSource) -> bool {
    source != UplinkSource::Wifi
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    Off,
    /// The hotspot runs. `gone`: without a phone or cable since.
    Running { gone: Option<Instant>, blinking: bool },
    /// Stopped until there is something to share. `since`: when the stay-awake on battery started.
    Waiting { since: Instant },
}

#[derive(Debug, Default)]
pub struct Follow(Phase);

impl Follow {
    pub fn armed(&self) -> bool {
        self.0 != Phase::Off
    }

    pub fn observe(&mut self, now: Instant, f: Facts) {
        let running = Phase::Running { gone: None, blinking: false };
        self.0 = match (self.0, f.source) {
            _ if !f.armed => Phase::Off,
            (_, Source::Up) => running,
            // Switched on just now, or the broker restarted. A hotspot that is up gets the usual time (the phone link has
            // to come up again first); otherwise nothing is started without a source.
            (Phase::Off, s) if f.sharing => Phase::Running { gone: Some(now), blinking: s == Source::Blinking },
            (Phase::Off, _) => Phase::Waiting { since: now },
            (Phase::Running { gone, .. }, s) => {
                let gone = gone.unwrap_or(now);
                let blinking = s == Source::Blinking;
                if !blinking && now.saturating_duration_since(gone) >= GONE {
                    Phase::Waiting { since: now }
                } else {
                    Phase::Running { gone: Some(gone), blinking }
                }
            }
            // on power without limit; the time on battery counts from when the power went
            (Phase::Waiting { .. }, _) if f.on_ac => Phase::Waiting { since: now },
            (w, _) => w,
        };
    }

    /// Routing must not run: there is nothing to share.
    pub fn waiting(&self) -> bool {
        matches!(self.0, Phase::Waiting { .. })
    }

    /// The Mac should stay awake although it shares nothing: a sleeping Mac does not notice a phone.
    pub fn standby(&self, now: Instant) -> bool {
        matches!(self.0, Phase::Waiting { since } if now.saturating_duration_since(since) < WAIT_AWAKE)
    }

    /// After a sleep the phone comes up on USB again: it gets the full time.
    pub fn after_wake(&mut self, now: Instant) {
        if let Phase::Running { gone: Some(t), .. } = &mut self.0 {
            *t = now;
        }
    }

    /// Someone opened the lid, perhaps to plug the phone in.
    pub fn lid_opened(&mut self, now: Instant) {
        if let Phase::Waiting { since } = &mut self.0 {
            *since = now;
        }
    }

    /// When the decision may change without any event. (A blink ends with one.)
    pub fn next_check(&self) -> Option<Instant> {
        match self.0 {
            Phase::Running { gone: Some(t), blinking: false } => Some(t + GONE),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: Source = Source::Up;
    const GONE_: Source = Source::Gone;
    const BLINK: Source = Source::Blinking;

    /// (seconds, source) in order; what `waiting` says after each.
    fn play(f: &mut Follow, t0: Instant, sharing: bool, on_ac: bool, steps: &[(u64, Source)]) -> Vec<bool> {
        steps
            .iter()
            .map(|(s, source)| {
                f.observe(t0 + Duration::from_secs(*s), Facts { armed: true, source: *source, sharing, on_ac });
                f.waiting()
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn stops_a_minute_after_the_source_is_gone_and_starts_at_once() {
        let (t, mut f) = (Instant::now(), Follow::default());
        // the last pass that saw it may be long ago: the minute counts from the first one without it
        let w = play(&mut f, t, false, true, &[(0, UP), (500, GONE_), (559, GONE_), (560, GONE_), (900, GONE_), (901, UP)]);
        assert_eq!(w, [false, false, false, true, true, false]);
        // back in time: the next minute is a full one
        let w = play(&mut f, t, false, true, &[(1000, GONE_), (1050, UP), (1055, GONE_), (1100, GONE_), (1115, GONE_)]);
        assert_eq!(w, [false, false, false, false, true]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_blink_is_not_gone_and_wakes_nobody_up() {
        let (t, mut f) = (Instant::now(), Follow::default());
        assert_eq!(play(&mut f, t, false, true, &[(0, UP), (10, BLINK), (200, BLINK)]), [false; 3], "a long hold time set by the user");
        assert_eq!(f.next_check(), None, "a time in the past would wake the loop again and again");
        assert_eq!(play(&mut f, t, false, true, &[(201, GONE_)]), [true], "the minute ran since the blink began");
        assert_eq!(f.next_check(), None);
        // a blink while stopped starts nothing
        assert_eq!(play(&mut f, t, false, true, &[(210, BLINK), (211, UP), (220, GONE_)]), [true, false, false]);
        assert_eq!(f.next_check(), Some(t + Duration::from_secs(280)));
    }

    #[tokio::test(start_paused = true)]
    async fn switched_on_without_a_source() {
        let t = Instant::now();
        let mut f = Follow::default();
        assert_eq!(play(&mut f, t, false, true, &[(0, GONE_)]), [true], "nothing is started");
        let mut f = Follow::default();
        assert_eq!(play(&mut f, t, true, true, &[(0, GONE_), (59, GONE_), (60, GONE_)]), [false, false, true], "a running hotspot gets its minute");
        f.observe(t, Facts { armed: false, source: GONE_, sharing: true, on_ac: true });
        assert!(!f.waiting() && !f.armed() && !f.standby(t), "the setting off: the hotspot stays up without internet");
    }

    #[tokio::test(start_paused = true)]
    async fn awake_while_waiting_but_not_for_ever_on_battery() {
        let (t, mut f) = (Instant::now(), Follow::default());
        let at = |s: u64| t + Duration::from_secs(s);
        play(&mut f, t, false, true, &[(0, GONE_), (5000, GONE_)]);
        assert!(f.standby(at(5000)), "on power without limit");
        play(&mut f, t, false, false, &[(5010, GONE_), (5599, GONE_)]);
        assert!(f.standby(at(5599)) && !f.standby(at(5600)), "10 minutes from the power cut");
        f.lid_opened(at(6000));
        assert!(f.standby(at(6599)) && !f.standby(at(6600)));
        assert!(f.waiting());
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_sleep_the_phone_gets_the_full_time() {
        let (t, mut f) = (Instant::now(), Follow::default());
        play(&mut f, t, false, false, &[(0, UP), (10, GONE_)]);
        f.after_wake(t + Duration::from_secs(65));
        assert_eq!(play(&mut f, t, false, false, &[(70, GONE_), (124, GONE_), (125, GONE_)]), [false, false, true]);
    }
}
