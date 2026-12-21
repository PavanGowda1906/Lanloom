//! Lid-closed mode policy (PLAN.md §5.5): `disablesleep` is journaled before it is set, and reverted on low
//! battery (≤ cutoff and not on AC), critical thermal state, quit or crash.

use serde::{Deserialize, Serialize};

use crate::faults::Fault;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PowerFacts {
    pub battery_percent: Option<u8>,
    pub on_ac: bool,
    pub thermal_critical: bool,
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

/// Written before `disablesleep` is set; its presence at broker start means "revert" (crash safety, §5.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LidJournal {
    pub enabled_at_unix: u64,
    pub previous_sleep_disabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(b: u8, ac: bool) -> PowerFacts {
        PowerFacts { battery_percent: Some(b), on_ac: ac, thermal_critical: false }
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
