//! Hotspot settings validation (pure). The macOS backend writes them; the app shows the same rules inline.

use serde::{Deserialize, Serialize};

/// Security modes offered (Internet Sharing's own strings).
pub const SECURITY: [&str; 2] = ["WPA2/WPA3 Personal", "WPA3 Personal"];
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
    if trivially_guessable(p) {
        return Err(
            "That password is among the first ones anyone would try (anyone in range can test guesses offline). \
             Pick something less predictable."
                .into(),
        );
    }
    Ok(())
}

/// A handful of passwords every cracking list starts with: one repeated character, a run like 12345678 / abcdefgh
/// (up or down), or a well-known one. Deliberately narrow: no "strength meter", nothing reasonable is refused.
fn trivially_guessable(p: &str) -> bool {
    let b = p.to_ascii_lowercase().into_bytes();
    let same = b.windows(2).all(|w| w[0] == w[1]);
    let up = b.windows(2).all(|w| w[1] == w[0].wrapping_add(1));
    let down = b.windows(2).all(|w| w[1] == w[0].wrapping_sub(1));
    const COMMON: [&str; 16] = [
        "password", "password1", "password123", "passw0rd", "qwertyui", "qwertyuiop", "asdfghjk", "iloveyou",
        "12345678", "123456789", "1234567890", "87654321", "11111111", "00000000", "abcd1234", "1q2w3e4r",
    ];
    same || up || down || COMMON.contains(&std::str::from_utf8(&b).unwrap_or_default())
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
    fn trivially_guessable_passwords_are_refused_and_nothing_reasonable_is() {
        for p in ["12345678", "aaaaaaaa", "Password", "QWERTYUI", "87654321", "abcdefgh", "hgfedcba", "1q2w3e4r"] {
            assert!(check_password(p).is_err(), "{p} should be refused");
        }
        for p in ["void-hotspot-2026", "correct horse battery", "Mumbai@2026", "12345679", "aaaaaaab"] {
            assert!(check_password(p).is_ok(), "{p} should be fine");
        }
    }

    #[test]
    fn rules() {
        assert!(check_ssid("lanloom-test").is_ok());
        assert!(check_ssid("My MacBook Air").is_ok());
        assert!(check_ssid("").is_err() && check_ssid(" x").is_err() && check_ssid(&"a".repeat(33)).is_err());
        assert!(check_ssid("a\nb").is_err());
        assert!(check_ssid(&"é".repeat(16)).is_ok() && check_ssid(&"é".repeat(17)).is_err(), "32 bytes, not chars");
        assert!(check_password("lanloom8").is_ok() && check_password("lanloo7").is_err());
        assert!(check_password(&"x".repeat(64)).is_err() && check_password("pässwörd1").is_err());
        assert!(check_channel(11, 0).is_ok() && check_channel(149, 0).is_ok());
        assert!(check_channel(165, 0).is_err() && check_channel(165, 165).is_ok(), "the current value stays allowed");
        assert!(check_security("WPA3 Personal", "").is_ok() && check_security("Open", "").is_err());
    }
}
