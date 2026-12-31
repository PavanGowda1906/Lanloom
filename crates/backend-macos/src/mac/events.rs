//! Pure translation of macOS notifications into `PlatformEvent`s (M6). The FFI shell (`watch.rs`) only forwards raw
//! keys / message codes here, so the mapping is unit-tested on every platform.

use platform::PlatformEvent;

/// Dynamic-store keys the watcher subscribes to (exact keys).
pub const STORE_KEYS: [&str; 3] = ["State:/Network/Interface", "State:/Network/Global/IPv4", "State:/Network/Global/DNS"];

/// Regex patterns (SCDynamicStore patterns are POSIX regexes) for per-interface keys we care about: the Internet
/// Sharing bridge, the phone-link `feth` pair, and the configured wired members (`en11` for `deb`); of the Mac's Wi-Fi
/// only its address and link (its other keys change with every scan).
pub fn store_patterns(wired: &[String], wifi: &str) -> Vec<String> {
    let mut ifs = vec!["bridge[0-9]+".to_string(), "feth[0-9]+".to_string()];
    ifs.extend(wired.iter().filter(|w| valid_ifname(w)).cloned());
    let mut out = vec![format!("State:/Network/Interface/({})/.*", ifs.join("|"))];
    if valid_ifname(wifi) {
        out.push(format!("State:/Network/Interface/{wifi}/(IPv4|Link)"));
    }
    out
}

fn valid_ifname(s: &str) -> bool {
    !s.is_empty() && s.len() <= 15 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// One changed dynamic-store key → the event it means (level-triggered: the reconciler re-reads everything).
pub fn classify_store_key(key: &str, wired: &[String], wifi: &str) -> Option<PlatformEvent> {
    match key {
        "State:/Network/Global/IPv4" | "State:/Network/Global/DNS" => return Some(PlatformEvent::UpstreamConfigChanged),
        "State:/Network/Interface" => return Some(PlatformEvent::InterfacesChanged),
        _ => {}
    }
    let rest = key.strip_prefix("State:/Network/Interface/")?;
    let ifname = rest.split('/').next()?;
    if ifname.starts_with("feth") {
        Some(PlatformEvent::PhoneLinkChanged)
    } else if ifname.starts_with("bridge") || wired.iter().any(|w| w == ifname) {
        Some(PlatformEvent::LanTopologyChanged)
    } else if ifname == wifi && (rest.ends_with("/IPv4") || rest.ends_with("/Link")) {
        // the Mac joined or lost its Wi-Fi (with the phone as primary, the global keys do not change then)
        Some(PlatformEvent::UpstreamConfigChanged)
    } else {
        None
    }
}

/// SCPreferences commits/applies (System Settings › Sharing, `networksetup`): TetherSource or com.apple.nat.
pub fn classify_prefs_change() -> PlatformEvent {
    PlatformEvent::LanTopologyChanged
}

// IOKit message codes (IOMessage.h / IOPM.h: iokit_common_msg(m) = 0xE0000000 | m; sub_iokit_powermanagement =
// err_sub(13) = 0x34000).
pub const MSG_CAN_SYSTEM_SLEEP: u32 = 0xE000_0270;
pub const MSG_SYSTEM_WILL_SLEEP: u32 = 0xE000_0280;
pub const MSG_SYSTEM_WILL_NOT_SLEEP: u32 = 0xE000_0290;
pub const MSG_SYSTEM_HAS_POWERED_ON: u32 = 0xE000_0300;
pub const MSG_SYSTEM_WILL_POWER_ON: u32 = 0xE000_0320;
pub const MSG_CLAMSHELL_STATE_CHANGE: u32 = 0xE003_4100;
const CLAMSHELL_STATE_BIT: usize = 1 << 0;

/// What the power callback must do with a root-domain message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMsg {
    /// Idle-sleep query: allow at once (lid-closed mode uses `disablesleep`, never a veto here).
    AllowNow,
    /// Forced/idle sleep is coming: forward, then IOAllowPowerChange within 100 ms.
    WillSleep,
    DidWake,
    Clamshell { closed: bool },
    Ignore,
}

pub fn classify_power_message(msg: u32, arg: usize) -> PowerMsg {
    match msg {
        MSG_CAN_SYSTEM_SLEEP => PowerMsg::AllowNow,
        MSG_SYSTEM_WILL_SLEEP => PowerMsg::WillSleep,
        MSG_SYSTEM_HAS_POWERED_ON => PowerMsg::DidWake,
        MSG_CLAMSHELL_STATE_CHANGE => PowerMsg::Clamshell { closed: arg & CLAMSHELL_STATE_BIT != 0 },
        MSG_SYSTEM_WILL_NOT_SLEEP | MSG_SYSTEM_WILL_POWER_ON => PowerMsg::Ignore,
        _ => PowerMsg::Ignore,
    }
}

/// notify(3) name of the thermal pressure level (`kOSThermalNotificationPressureLevelName`).
pub const THERMAL_NOTIFY_NAME: &str = "com.apple.system.thermalpressurelevel";

/// macOS levels (OSThermalNotification.h): 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping. "Serious"
/// (ProcessInfo `.serious`) corresponds to heavy: lid-closed mode reverts from there up.
pub fn thermal_serious(level: u64) -> bool {
    level >= 2
}

/// Trapping and sleeping: macOS itself is about to act.
pub fn thermal_emergency(level: u64) -> bool {
    level >= 3
}

/// Battery percent and AC from IOPS description values (`Current Capacity`, `Max Capacity`, `Power Source State`).
pub fn battery(current: Option<i64>, max: Option<i64>, state: Option<&str>) -> (Option<u8>, bool) {
    let on_ac = state.is_none_or(|s| s == "AC Power");
    let pct = match (current, max) {
        (Some(c), Some(m)) if m > 0 && c >= 0 => Some(((c * 100 + m / 2) / m).clamp(0, 100) as u8),
        _ => None,
    };
    (pct, on_ac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_keys_map_to_events() {
        let wired = vec!["en11".to_string()];
        assert_eq!(classify_store_key("State:/Network/Global/IPv4", &wired, "en0"), Some(PlatformEvent::UpstreamConfigChanged));
        assert_eq!(classify_store_key("State:/Network/Interface", &wired, "en0"), Some(PlatformEvent::InterfacesChanged));
        assert_eq!(classify_store_key("State:/Network/Interface/feth0/Link", &wired, "en0"), Some(PlatformEvent::PhoneLinkChanged));
        assert_eq!(classify_store_key("State:/Network/Interface/bridge100/IPv4", &wired, "en0"), Some(PlatformEvent::LanTopologyChanged));
        assert_eq!(classify_store_key("State:/Network/Interface/en11/Link", &wired, "en0"), Some(PlatformEvent::LanTopologyChanged));
        assert_eq!(classify_store_key("State:/Network/Interface/en0/Link", &wired, "en0"), Some(PlatformEvent::UpstreamConfigChanged));
        assert_eq!(classify_store_key("State:/Network/Interface/en0/IPv4", &wired, "en0"), Some(PlatformEvent::UpstreamConfigChanged));
        assert_eq!(classify_store_key("State:/Network/Interface/en0/AirPort", &wired, "en0"), None, "changes with every scan");
        assert_eq!(classify_store_key("State:/Network/Interface/en5/Link", &wired, "en0"), None);
        assert_eq!(classify_store_key("Setup:/Network/Global/IPv4", &wired, "en0"), None);
    }

    #[test]
    fn patterns_cover_bridge_feth_wired_and_the_wifi_address() {
        let p = store_patterns(&["en11".into(), "bad name;".into()], "en0");
        assert_eq!(p[0], "State:/Network/Interface/(bridge[0-9]+|feth[0-9]+|en11)/.*");
        assert_eq!(p[1..], ["State:/Network/Interface/en0/(IPv4|Link)".to_string()]);
        assert_eq!(store_patterns(&[], "").len(), 1);
    }

    #[test]
    fn power_messages() {
        assert_eq!(classify_power_message(MSG_CAN_SYSTEM_SLEEP, 0), PowerMsg::AllowNow);
        assert_eq!(classify_power_message(MSG_SYSTEM_WILL_SLEEP, 0x1234), PowerMsg::WillSleep);
        assert_eq!(classify_power_message(MSG_SYSTEM_HAS_POWERED_ON, 0), PowerMsg::DidWake);
        assert_eq!(classify_power_message(MSG_CLAMSHELL_STATE_CHANGE, 0b01), PowerMsg::Clamshell { closed: true });
        assert_eq!(classify_power_message(MSG_CLAMSHELL_STATE_CHANGE, 0b10), PowerMsg::Clamshell { closed: false });
        assert_eq!(classify_power_message(MSG_SYSTEM_WILL_POWER_ON, 0), PowerMsg::Ignore);
        // the codes are the SDK macros' values
        assert_eq!(MSG_SYSTEM_WILL_SLEEP, 0xE000_0000 | 0x280);
        assert_eq!(MSG_CLAMSHELL_STATE_CHANGE, 0xE000_0000 | (13 << 14) | 0x100);
    }

    #[test]
    fn thermal_and_battery() {
        assert!(!thermal_serious(0) && !thermal_serious(1));
        assert!(thermal_serious(2) && thermal_serious(4));
        assert!(!thermal_emergency(2) && thermal_emergency(3) && thermal_emergency(4));
        assert_eq!(battery(Some(57), Some(100), Some("Battery Power")), (Some(57), false));
        assert_eq!(battery(Some(4100), Some(5000), Some("AC Power")), (Some(82), true));
        assert_eq!(battery(None, None, None), (None, true), "desktop: no battery, on AC");
    }
}
