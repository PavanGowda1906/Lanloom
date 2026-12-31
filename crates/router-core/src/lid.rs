//! Lid-closed mode policy (PLAN.md §5.5): `disablesleep` is journaled before it is set, and reverted on low
//! battery (≤ cutoff and not on AC), critical thermal state, quit or crash.


use crate::faults::Fault;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PowerFacts {
    pub battery_percent: Option<u8>,
    pub on_ac: bool,
    /// Too hot to go on with the lid closed (macOS "heavy" and up). Raw from the platform; `HeatFilter` turns it into
    /// a decision.
    pub thermal_critical: bool,
    /// Above that ("trapping", "sleeping"): never waited out.
    pub thermal_emergency: bool,
}

/// "Heavy" counts only once it has lasted this long. Live 2026-12: 17 such readings, all over by themselves within
/// 13 s to 4 min; each one would have put a closed Mac to sleep, and with it the hotspot, until someone opened the lid.
pub const HEAT_SETTLE: std::time::Duration = std::time::Duration::from_secs(300);

/// Short heat readings are waited out; long ones and the levels above "heavy" are not.
#[derive(Debug, Default)]
pub struct HeatFilter {
    since: Option<tokio::time::Instant>,
}

impl HeatFilter {
    pub fn settle(&mut self, now: tokio::time::Instant, mut p: PowerFacts) -> PowerFacts {
        if !p.thermal_critical && !p.thermal_emergency {
            self.since = None;
            return p;
        }
        let since = *self.since.get_or_insert(now);
        p.thermal_critical = p.thermal_emergency || now.saturating_duration_since(since) >= HEAT_SETTLE;
        p
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LidDecision {
    Keep,
    Enable,
    Disable,
    /// Forced revert; the fault is shown until the user re-enables.
    Revert(Fault),
}

pub fn evaluate(requested: bool, active: bool, p: PowerFacts, cutoff_percent: u8) -> LidDecision {
    let low = !p.on_ac && p.battery_percent.is_some_and(|b| b <= cutoff_percent);
    if active && p.thermal_critical {
        return LidDecision::Revert(Fault::ThermalRevert);
    }
    if active && low {
        return LidDecision::Revert(Fault::BatteryCutoff);
    }
    match (requested, active) {
        (true, false) if low => LidDecision::Revert(Fault::BatteryCutoff),
        (true, false) if p.thermal_critical => LidDecision::Revert(Fault::ThermalRevert),
        (true, false) => LidDecision::Enable,
        (false, true) => LidDecision::Disable,
        _ => LidDecision::Keep,
    }
}

/// Should the Mac be kept awake (no idle sleep; with automatic lid mode, not even with the lid closed)?
///
/// Only while it shares something (`sharing`: routing on and Internet Sharing up or coming up), never on critical
/// thermal state, and:
/// * on power: always (the power adapter carries it);
/// * on battery: above the cutoff, and while a device used the hotspot within `idle` (`None` = no limit). `quiet`
///   is how long no device has been on it (counted from the last device, or from when sharing / the battery /
///   the lid-open started, whichever is latest), so a Mac nobody uses goes to sleep on its own.
pub fn keep_awake(sharing: bool, p: PowerFacts, cutoff_percent: u8, idle: Option<std::time::Duration>, quiet: std::time::Duration) -> bool {
    if !sharing || p.thermal_critical {
        return false;
    }
    if p.on_ac {
        return true;
    }
    let above_cutoff = p.battery_percent.is_none_or(|b| b > cutoff_percent);
    above_cutoff && idle.is_none_or(|t| quiet < t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(b: u8, ac: bool) -> PowerFacts {
        PowerFacts { battery_percent: Some(b), on_ac: ac, ..PowerFacts::default() }
    }

    #[test]
    fn short_heat_is_waited_out_long_heat_and_emergencies_are_not() {
        use std::time::Duration as D;
        let t0 = tokio::time::Instant::now();
        let at = |s: u64| t0 + D::from_secs(s);
        let hot = PowerFacts { thermal_critical: true, ..p(90, true) };
        let mut f = HeatFilter::default();
        assert!(!f.settle(at(0), hot).thermal_critical);
        assert!(!f.settle(at(237), hot).thermal_critical, "the longest one seen live");
        assert!(!f.settle(at(240), p(90, true)).thermal_critical);
        assert!(!f.settle(at(250), hot).thermal_critical, "a new reading starts its own wait");
        assert!(!f.settle(at(549), hot).thermal_critical);
        assert!(f.settle(at(550), hot).thermal_critical, "5 min: really too hot");
        assert!(!f.settle(at(560), p(90, true)).thermal_critical);
        let burning = PowerFacts { thermal_emergency: true, ..hot };
        assert!(f.settle(at(561), burning).thermal_critical, "at once");
    }

    #[test]
    fn keep_awake_policy() {
        use std::time::Duration as D;
        let m30 = Some(D::from_secs(30 * 60));
        assert!(!keep_awake(false, p(90, true), 20, m30, D::ZERO), "not sharing: never");
        assert!(keep_awake(true, p(90, true), 20, m30, D::from_secs(99 * 3600)), "on power: no timeout");
        assert!(keep_awake(true, p(90, false), 20, m30, D::from_secs(29 * 60)), "battery, used recently");
        assert!(!keep_awake(true, p(90, false), 20, m30, D::from_secs(30 * 60)), "battery, nobody for 30 min");
        assert!(keep_awake(true, p(90, false), 20, None, D::from_secs(99 * 3600)), "timeout 'never'");
        assert!(!keep_awake(true, p(20, false), 20, None, D::ZERO), "at the cutoff");
        let hot = PowerFacts { thermal_critical: true, ..p(90, true) };
        assert!(!keep_awake(true, hot, 20, None, D::ZERO), "too hot");
    }

    #[test]
    fn decisions() {
        assert_eq!(evaluate(true, false, p(80, false), 20), LidDecision::Enable);
        assert_eq!(evaluate(true, true, p(80, false), 20), LidDecision::Keep);
        assert_eq!(evaluate(true, true, p(20, false), 20), LidDecision::Revert(Fault::BatteryCutoff));
        assert_eq!(evaluate(true, true, p(10, true), 20), LidDecision::Keep, "on AC: no cutoff");
        assert_eq!(evaluate(true, false, p(15, false), 20), LidDecision::Revert(Fault::BatteryCutoff));
        assert_eq!(evaluate(false, true, p(80, false), 20), LidDecision::Disable);
        let hot = PowerFacts { thermal_critical: true, ..p(90, true) };
        assert_eq!(evaluate(true, true, hot, 20), LidDecision::Revert(Fault::ThermalRevert));
    }
}
