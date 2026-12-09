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
