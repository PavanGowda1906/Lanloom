//! User settings from the app's Settings window (pure). Persisted by the broker as `settings.json` in its state dir
//! and laid over `config.toml` at start, so nobody edits files. Every field is validated before anything changes.

use std::net::Ipv4Addr;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{Config, LocalRecord, WiredConfig};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// USB serial of the phone to use; empty = automatic (the phone with USB tethering on).
    pub usb_serial: String,
    /// Keep the phone link through a USB blink this long (seconds).
    pub hold_grace_secs: u64,
    /// DNS servers for the hotspot and the Mac (out the phone link), in order.
    pub dns_upstreams: Vec<Ipv4Addr>,
    /// Also use the phone's own DNS when those fail.
    pub phone_dns_fallback: bool,
    /// Lid-Closed Mode turns itself off at this battery level (on battery power).
    pub lid_cutoff_percent: u8,
    /// Notify once a day when the phone's data used today passes this (MB); 0 = off.
    pub daily_data_warning_mb: u64,
    /// Wired ports with their own network (devices with fixed addresses, e.g. a server): Lanloom bridges them
    /// and NATs the port's own subnet. Ports shared by Internet Sharing need nothing here.
    pub wired_ports: Vec<WiredPort>,
    /// Extra local names (`name.lan`) on top of the automatic ones from the devices' own names.
    pub local_names: Vec<LocalName>,
    /// Pause AirDrop (and Handoff, Universal Control, Sidecar) while the Wi-Fi hotspot is on, for a faster hotspot.
    pub pause_airdrop: bool,
    /// Where the internet comes from (menu: Internet Sharing › Share from).
    pub uplink_source: crate::config::UplinkSource,
    /// Hotspot devices may open connections to this Mac (File Sharing, Screen Sharing, AirPlay). Off by default.
    pub allow_lan_to_mac: bool,
    /// Keep this Mac online through the phone while Routing is off. On by default.
    pub keep_mac_online: bool,
    /// Keep running with the lid closed, automatically. On by default.
    pub auto_lid: bool,
    /// On battery: let the Mac sleep after this many minutes without a device on the hotspot (0 = never).
    pub idle_sleep_minutes: u32,
}

/// Missing keys (a file saved by an older version) take the built-in defaults, not zero / off.
impl Default for Settings {
    fn default() -> Self {
        Self::from_config(&Config::default(), 0)
    }
}

/// 0 = never, else 5 minutes – 24 hours.
pub fn valid_idle_minutes(m: u32) -> bool {
    m == 0 || (5..=1440).contains(&m)
}

/// Wired ports a request adds or changes must be real Ethernet ports under their real service name (`real`: the
/// Mac's Ethernet ports as (interface, service)). This keeps a request from bridging some other interface into the
/// LAN or switching an unrelated service (Wi-Fi, a VPN) off. Ports already in the settings may stay while their
/// adapter is unplugged. Checked on requests only, never on load.
pub fn check_new_wired_ports(old: &[WiredPort], new: &[WiredPort], real: &[(String, String)]) -> Result<(), String> {
    for w in new.iter().filter(|w| !old.contains(w)) {
        if !real.iter().any(|(i, svc)| *i == w.ifname && *svc == w.service_name) {
            return Err(format!("{} ({}) is not one of this Mac's Ethernet ports.", w.ifname, w.service_name));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WiredPort {
    pub ifname: String,
    /// The port's network service in System Settings (re-enabled after a crash in the address-moving mode).
    pub service_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalName {
    pub name: String,
    pub ip: Ipv4Addr,
}

pub const MAX_PORTS: usize = 8;
pub const MAX_NAMES: usize = 64;

/// A DNS label: lowercase letters, digits, hyphens; 1–63; not starting/ending with a hyphen.
pub fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

pub const HOLD_RANGE: std::ops::RangeInclusive<u64> = 5..=300;
pub const CUTOFF_RANGE: std::ops::RangeInclusive<u8> = 20..=80;
pub const MAX_DNS: usize = 4;

impl Settings {
    /// The effective settings of a config (+ the data warning, which only lives here).
    pub fn from_config(cfg: &Config, daily_data_warning_mb: u64) -> Self {
        Self {
            usb_serial: cfg.phone.usb_serial.clone(),
            hold_grace_secs: cfg.phone.hold_grace_secs,
            dns_upstreams: cfg.dns.upstreams.clone(),
            phone_dns_fallback: cfg.dns.phone_dns_fallback,
            lid_cutoff_percent: cfg.power.lid_cutoff_percent,
            daily_data_warning_mb,
            wired_ports: cfg.lan.wired.iter().map(|w| WiredPort { ifname: w.ifname.clone(), service_name: w.service_name.clone() }).collect(),
            local_names: cfg.dns.local_records.iter().map(|r| LocalName { name: r.name.clone(), ip: r.addr }).collect(),
            pause_airdrop: cfg.lan.pause_airdrop,
            allow_lan_to_mac: cfg.lan.allow_lan_to_mac,
            uplink_source: cfg.phone.uplink_source,
            keep_mac_online: cfg.phone.keep_mac_online,
            auto_lid: cfg.power.auto_lid,
            idle_sleep_minutes: cfg.power.idle_sleep_minutes,
        }
    }

    /// Lanloom installs from before 2026-12-08 ran with this Mac's setup built into the defaults (wired port en11
    /// "Portncs 100Mbps" for `deb`, and the name `deb`). When such an install has no settings yet, these become its
    /// settings once, so nothing changes for it; new installs start without them.
    pub fn migrated_from_builtin_defaults(cfg: &Config) -> Self {
        let mut s = Self::from_config(cfg, 0);
        s.wired_ports = vec![WiredPort { ifname: "en11".into(), service_name: "Portncs 100Mbps".into() }];
        s.local_names = vec![LocalName { name: "deb".into(), ip: Ipv4Addr::new(192, 168, 2, 250) }];
        s
    }

    pub fn apply_to(&self, cfg: &mut Config) {
        cfg.phone.usb_serial = self.usb_serial.clone();
        cfg.phone.hold_grace_secs = self.hold_grace_secs;
        cfg.dns.upstreams = self.dns_upstreams.clone();
        cfg.dns.phone_dns_fallback = self.phone_dns_fallback;
        cfg.power.lid_cutoff_percent = self.lid_cutoff_percent;
        cfg.lan.wired = self
            .wired_ports
            .iter()
            .map(|p| WiredConfig {
                ifname: p.ifname.clone(),
                service_name: p.service_name.clone(),
                // read live from the port when needed; the port keeps its own address while bridged
                standalone_addr: (Ipv4Addr::UNSPECIFIED, 0),
                mode: platform::MemberAddrMode::KeepAddrWhileBridged,
            })
            .collect();
        cfg.lan.pause_airdrop = self.pause_airdrop;
        cfg.lan.allow_lan_to_mac = self.allow_lan_to_mac;
        cfg.phone.uplink_source = self.uplink_source;
        cfg.phone.keep_mac_online = self.keep_mac_online;
        cfg.power.auto_lid = self.auto_lid;
        cfg.power.idle_sleep_minutes = self.idle_sleep_minutes;
        cfg.dns.local_records = self.local_names.iter().map(|n| LocalRecord { name: n.name.clone(), addr: n.ip }).collect();
    }

    pub fn validate(&self) -> Result<(), String> {
        let s = &self.usb_serial;
        if s.len() > 64 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err("That is not a valid phone serial.".into());
        }
        if !HOLD_RANGE.contains(&self.hold_grace_secs) {
            return Err(format!("Reconnect grace must be {}–{} seconds.", HOLD_RANGE.start(), HOLD_RANGE.end()));
        }
        if self.dns_upstreams.is_empty() && !self.phone_dns_fallback {
            return Err("Keep at least one DNS server, or use the phone's DNS.".into());
        }
        if self.dns_upstreams.len() > MAX_DNS {
            return Err(format!("At most {MAX_DNS} DNS servers."));
        }
        for d in &self.dns_upstreams {
            if d.is_unspecified() || d.is_loopback() || d.is_multicast() || d.is_broadcast() {
                return Err(format!("{d} cannot be a DNS server."));
            }
        }
        if !CUTOFF_RANGE.contains(&self.lid_cutoff_percent) {
            return Err(format!("The battery cutoff must be {}–{} %.", CUTOFF_RANGE.start(), CUTOFF_RANGE.end()));
        }
        if !valid_idle_minutes(self.idle_sleep_minutes) {
            return Err("The sleep timeout must be never, or 5 minutes to 24 hours.".into());
        }
        if self.daily_data_warning_mb > 1_000_000 {
            return Err("The daily data warning is too large.".into());
        }
        if self.wired_ports.len() > MAX_PORTS {
            return Err(format!("At most {MAX_PORTS} wired ports."));
        }
        for p in &self.wired_ports {
            if p.ifname.is_empty() || p.ifname.len() > 15 || !p.ifname.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(format!("“{}” is not an interface name.", p.ifname));
            }
            if p.service_name.len() > 64 || p.service_name.chars().any(char::is_control) {
                return Err(format!("Bad service name for {}.", p.ifname));
            }
        }
        if self.local_names.len() > MAX_NAMES {
            return Err(format!("At most {MAX_NAMES} local names."));
        }
        for n in &self.local_names {
            if !valid_label(&n.name) {
                return Err(format!("“{}”: names use lowercase letters, digits and hyphens only.", n.name));
            }
            if n.ip.is_unspecified() || n.ip.is_multicast() || n.ip.is_broadcast() {
                return Err(format!("{} is not a usable address for {}.", n.ip, n.name));
            }
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let raw: serde_json::Value = serde_json::from_str(&text).ok()?;
        let mut s: Self = serde_json::from_value(raw.clone()).ok()?;
        // A file saved before wired ports / local names were settings has no such keys: its Mac ran with the
        // built-in en11 + deb setup, so keep that (an explicitly empty list in a newer file stays empty).
        if raw.get("wired_ports").is_none() && raw.get("local_names").is_none() {
            let legacy = Self::migrated_from_builtin_defaults(&Config::default());
            s.wired_ports = legacy.wired_ports;
            s.local_names = legacy.local_names;
        }
        s.validate().is_ok().then_some(s) // an invalid file is ignored, never applied
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }
}

/// What changed between two settings, so the broker applies only what it must.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Changes {
    /// Different phone: the link is reopened.
    pub phone: bool,
    pub dns: bool,
    /// Wired "own network" ports changed: old ones are taken out of the bridge, new ones added.
    pub wired: bool,
    /// Local names changed (the forwarder's zone is updated live).
    pub names: bool,
    pub other: bool,
}

pub fn diff(old: &Settings, new: &Settings) -> Changes {
    Changes {
        phone: old.usb_serial != new.usb_serial,
        dns: old.dns_upstreams != new.dns_upstreams || old.phone_dns_fallback != new.phone_dns_fallback,
        wired: old.wired_ports != new.wired_ports,
        names: old.local_names != new.local_names,
        other: old.hold_grace_secs != new.hold_grace_secs
            || old.lid_cutoff_percent != new.lid_cutoff_percent
            || old.daily_data_warning_mb != new.daily_data_warning_mb
            || old.pause_airdrop != new.pause_airdrop
            || old.uplink_source != new.uplink_source
            || old.allow_lan_to_mac != new.allow_lan_to_mac,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_ethernet_ports_may_be_added() {
        let port = |i: &str, svc: &str| WiredPort { ifname: i.into(), service_name: svc.into() };
        let real = vec![("en11".to_owned(), "Portncs 100Mbps".to_owned())];
        let kept = vec![port("en7", "Old Adapter")];
        assert!(check_new_wired_ports(&[], &[port("en11", "Portncs 100Mbps")], &real).is_ok());
        assert!(check_new_wired_ports(&[], &[port("en0", "Wi-Fi")], &real).is_err(), "not an Ethernet port");
        assert!(check_new_wired_ports(&[], &[port("en11", "Wi-Fi")], &real).is_err(), "real port, wrong service");
        assert!(check_new_wired_ports(&kept, &kept, &real).is_ok(), "an unplugged port already set up may stay");
        assert!(check_new_wired_ports(&kept, &[], &real).is_ok(), "removing is always fine");
    }

    fn base() -> Settings {
        Settings::from_config(&Config::default(), 0)
    }

    #[test]
    fn defaults_are_valid_and_roundtrip_through_config() {
        let s = base();
        assert!(s.validate().is_ok(), "{:?}", s.validate());
        let mut cfg = Config::default();
        let mut t = s.clone();
        t.dns_upstreams = vec![Ipv4Addr::new(8, 8, 8, 8)];
        t.lid_cutoff_percent = 30;
        t.pause_airdrop = true;
        t.apply_to(&mut cfg);
        assert!(cfg.lan.pause_airdrop);
        assert_eq!(Settings::from_config(&cfg, 0), t);
    }

    #[test]
    fn validation() {
        let bad = |f: &dyn Fn(&mut Settings)| {
            let mut s = base();
            f(&mut s);
            s.validate().is_err()
        };
        assert!(!bad(&|s| s.usb_serial = String::new()), "empty = automatic");
        assert!(bad(&|s| s.usb_serial = "ab c".into()));
        assert!(bad(&|s| s.hold_grace_secs = 1));
        assert!(bad(&|s| s.lid_cutoff_percent = 10), "below the 20 % floor");
        assert!(bad(&|s| s.dns_upstreams = vec![Ipv4Addr::LOCALHOST]));
        assert!(bad(&|s| s.dns_upstreams = vec![Ipv4Addr::new(1, 1, 1, 1); 5]));
        assert!(bad(&|s| {
            s.dns_upstreams.clear();
            s.phone_dns_fallback = false;
        }));
        assert!(!bad(&|s| s.dns_upstreams.clear()), "phone DNS alone is fine");
    }

    #[test]
    fn ports_names_and_migration() {
        let mut s = base();
        assert!(s.wired_ports.is_empty() && s.local_names.is_empty(), "generic defaults");
        s.wired_ports = vec![WiredPort { ifname: "en11".into(), service_name: "Portncs 100Mbps".into() }];
        s.local_names = vec![LocalName { name: "deb".into(), ip: Ipv4Addr::new(192, 168, 5, 10) }];
        assert!(s.validate().is_ok());
        let mut cfg = Config::default();
        s.apply_to(&mut cfg);
        assert_eq!(cfg.lan.wired[0].ifname, "en11");
        assert_eq!(Settings::from_config(&cfg, 0), s);
        let mut bad = s.clone();
        bad.local_names[0].name = "Deb Server".into();
        assert!(bad.validate().is_err());
        let mut bad = s.clone();
        bad.wired_ports[0].ifname = "en11; rm".into();
        assert!(bad.validate().is_err());
        let m = Settings::migrated_from_builtin_defaults(&Config::default());
        assert_eq!(m.wired_ports[0].ifname, "en11");
        assert_eq!(m.local_names[0].name, "deb");
        assert!(m.validate().is_ok());
        assert!(diff(&base(), &m).wired && diff(&base(), &m).names);
    }

    #[test]
    fn a_settings_file_from_before_ports_and_names_keeps_the_builtin_setup() {
        let dir = std::env::temp_dir().join(format!("lanloom-settings-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        // written by the feature-5 build: no wired_ports / local_names keys
        std::fs::write(&p, r#"{"usb_serial":"","hold_grace_secs":30,"dns_upstreams":["8.8.8.8"],"phone_dns_fallback":true,"lid_cutoff_percent":20,"daily_data_warning_mb":0}"#).unwrap();
        let s = Settings::load(&p).unwrap();
        assert_eq!(s.dns_upstreams, vec![Ipv4Addr::new(8, 8, 8, 8)], "its own values kept");
        assert_eq!(s.wired_ports[0].ifname, "en11");
        assert_eq!(s.local_names[0].name, "deb");
        // a newer file with deliberately empty lists stays empty
        let mut e = s.clone();
        e.wired_ports.clear();
        e.local_names.clear();
        e.save(&p).unwrap();
        let back = Settings::load(&p).unwrap();
        assert!(back.wired_ports.is_empty() && back.local_names.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn diff_and_persistence() {
        let a = base();
        let mut b = a.clone();
        b.dns_upstreams = vec![Ipv4Addr::new(9, 9, 9, 9)];
        assert_eq!(diff(&a, &b), Changes { dns: true, ..Default::default() });
        b.usb_serial = "OTHERPHONE1".into();
        assert!(diff(&a, &b).phone);
        let dir = std::env::temp_dir().join(format!("lanloom-settings-{}", std::process::id()));
        let p = dir.join("settings.json");
        b.save(&p).unwrap();
        assert_eq!(Settings::load(&p), Some(b.clone()));
        let mut invalid = b;
        invalid.lid_cutoff_percent = 5;
        std::fs::write(&p, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert_eq!(Settings::load(&p), None, "an invalid file is never applied");
        let _ = std::fs::remove_dir_all(dir);
    }
}
