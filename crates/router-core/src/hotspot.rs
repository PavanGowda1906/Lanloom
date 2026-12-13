//! Hotspot settings validation (pure). The macOS backend writes them; the app shows the same rules inline.

use serde::{Deserialize, Serialize};

/// Security modes offered (Internet Sharing's own strings).
#[cfg(not(target_os = "linux"))]
pub const SECURITY: [&str; 2] = ["WPA2/WPA3 Personal", "WPA3 Personal"];
/// Linux (hostapd): plain WPA2 as well, the one every Wi-Fi driver can host.
#[cfg(target_os = "linux")]
pub const SECURITY: [&str; 3] = ["WPA2 Personal", "WPA2/WPA3 Personal", "WPA3 Personal"];
/// Channels offered: 2.4 GHz 1–11 and the common non-DFS 5 GHz ones.
pub const CHANNELS: [u32; 19] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 36, 40, 44, 48, 149, 153, 157, 161];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HotspotView {
    pub ssid: String,
    pub channel: u32,
    pub security: String,
    /// Internet Sharing is switched on.
    pub sharing_on: bool,
}

pub fn check_ssid(s: &str) -> Result<(), String> {
    let n = s.len();
    if s.trim() != s || n == 0 {
        return Err("The name can't be empty or start/end with spaces.".into());
    }
    if n > 32 {
        return Err(format!("The name is too long ({n} bytes; Wi-Fi allows 32)."));
    }
    if s.chars().any(char::is_control) {
        return Err("The name can't contain control characters.".into());
    }
    Ok(())
}

pub fn check_password(p: &str) -> Result<(), String> {
    if !(8..=63).contains(&p.len()) {
        return Err("The password must be 8 to 63 characters.".into());
    }
    if !p.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err("The password may use letters, digits, spaces and symbols on a standard keyboard only.".into());
    }
    Ok(())
}

pub fn check_channel(c: u32, current: u32) -> Result<(), String> {
    if CHANNELS.contains(&c) || c == current {
        Ok(())
    } else {
        Err(format!("Channel {c} is not offered."))
    }
}

pub fn check_security(s: &str, current: &str) -> Result<(), String> {
    if SECURITY.contains(&s) || s == current {
        Ok(())
    } else {
        Err(format!("Security “{s}” is not offered."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        assert!(check_ssid("lanloom-test").is_ok());
        assert!(check_ssid("My MacBook Air").is_ok());
        assert!(check_ssid("").is_err() && check_ssid(" x").is_err() && check_ssid(&"a".repeat(33)).is_err());
        assert!(check_ssid("a\nb").is_err());
        assert!(check_ssid(&"é".repeat(16)).is_ok() && check_ssid(&"é".repeat(17)).is_err(), "32 bytes, not chars");
        assert!(check_password("12345678").is_ok() && check_password("1234567").is_err());
        assert!(check_password(&"x".repeat(64)).is_err() && check_password("pässwörd1").is_err());
        assert!(check_channel(11, 0).is_ok() && check_channel(149, 0).is_ok());
        assert!(check_channel(165, 0).is_err() && check_channel(165, 165).is_ok(), "the current value stays allowed");
        assert!(check_security("WPA3 Personal", "").is_ok() && check_security("Open", "").is_err());
    }
}
