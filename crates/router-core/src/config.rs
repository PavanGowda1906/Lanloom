//! `config.toml` schema (defaults = this Mac, PLAN.md §2.3/§3.6/§5.3, §8).

use std::net::Ipv4Addr;
use std::path::Path;

use platform::{EnginePlacement, MemberAddrMode};
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read {path}: {source}")]
    Read { path: String, source: std::io::Error },
    #[error("parse: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub phone: PhoneConfig,
    pub dns: DnsConfig,
    pub lan: LanConfig,
    pub carrier: CarrierConfig,
    pub loop_guard: LoopGuardConfig,
    pub power: PowerConfig,
    pub ipc: IpcConfig,
    pub dataplane: DataplaneConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DataplaneConfig {
    /// Path of `lanloom-dataplane`; empty = next to `lanloomd`.
    pub binary: String,
    /// Drop to `nobody` after receiving fds (§5.2).
    pub drop_privileges: bool,
    /// `sandbox_init` (best-effort, verified in M5). Off by default for the first live runs.
    pub sandbox: bool,
}

impl Default for DataplaneConfig {
    fn default() -> Self {
        Self { binary: String::new(), drop_privileges: true, sandbox: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PhoneConfig {
    /// USB serial of the phone to use; empty = automatic: the phone that has USB tethering on (never one on
    /// `never_use`). Only the chosen phone is ever opened (O-R1).
    pub usb_serial: String,
    pub engine_placement: EnginePlacement,
    pub hold_grace_secs: u64,
    pub gateway_verify_timeout_ms: u64,
    /// USB serials Lanloom must never use (hidden from the Settings phone picker and refused).
    pub never_use: Vec<String>,
    /// Where the internet comes from: the phone, the Mac's own Wi-Fi connection, or automatic (phone when it is
    /// tethering, else Wi-Fi).
    pub uplink_source: UplinkSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UplinkSource {
    #[default]
    Auto,
    Phone,
    Wifi,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DnsConfig {
    /// §7 Q1: fixed upstreams out the phone link …
    pub upstreams: Vec<Ipv4Addr>,
    /// … with the phone's DHCP DNS as fallback.
    pub phone_dns_fallback: bool,
    pub listen: Ipv4Addr,
    /// 53 in production; tests use 0 (ephemeral).
    pub port: u16,
    pub fallback_port: u16,
    pub local_domain: String,
    pub local_records: Vec<LocalRecord>,
    pub cache_entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalRecord {
    pub name: String,
    pub addr: Ipv4Addr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LanConfig {
    /// Internet Sharing's bridge; empty = automatic (the live `bridge1NN` and its address).
    pub bridge: String,
    /// The hotspot subnet's router address; with an automatic bridge, read from the bridge (this is the fallback).
    pub primary_cidr: (Ipv4Addr, u8),
    pub legacy_alias: Option<(Ipv4Addr, u8)>,
    pub wired: Vec<WiredConfig>,
    pub extra_nat_cidrs: Vec<(Ipv4Addr, u8)>,
    /// Pause the AirDrop / Continuity radio while the Wi-Fi hotspot is on: it shares the Wi-Fi radio and pulls it
    /// off the hotspot's channel. Off by default (it also stops Handoff, Universal Control and Sidecar).
    pub pause_airdrop: bool,
    /// Let hotspot devices open connections to this Mac itself (File Sharing, Screen Sharing, AirPlay, …). Off by
    /// default: they get DNS, DHCP and the internet only. Devices on wired ports always may (e.g. a server).
    pub allow_lan_to_mac: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WiredConfig {
    pub ifname: String,
    pub service_name: String,
    pub standalone_addr: (Ipv4Addr, u8),
    pub mode: MemberAddrMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CarrierConfig {
    pub service_name: String,
    pub ifname: String,
    pub addr: (Ipv4Addr, u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct LoopGuardConfig {
    /// Per-SSID randomised Wi-Fi MACs of the phone on our AP (§5.3, revised): only these are guarded.
    pub phone_wifi_macs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PowerConfig {
    pub lid_cutoff_percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct IpcConfig {
    pub ctl_socket: String,
    pub status_socket: String,
    pub state_dir: String,
    /// Designated requirement checked with SecCodeCheckValidity for mutating clients (T1.6 pins the leaf hash).
    pub client_requirement: String,
    /// Refuse mutating requests from unsigned/mismatching clients. Turn off only for local development.
    pub require_signature: bool,
    pub bootpd_leases: String,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            usb_serial: String::new(), // automatic
            engine_placement: EnginePlacement::Dataplane, // T-R0 PASS 2026-12-07; "broker" stays selectable
            hold_grace_secs: 30,
            gateway_verify_timeout_ms: 500,
            // USB serials Lanloom must never open (other phones, dev boards): set in config.toml
            never_use: Vec::new(),
            uplink_source: UplinkSource::Auto,
        }
    }
}
impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            upstreams: vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)],
            phone_dns_fallback: true,
            listen: Ipv4Addr::new(192, 168, 2, 1),
            port: 53,
            fallback_port: 5354,
            local_domain: "lan".into(),
            local_records: Vec::new(),
            cache_entries: 2048,
        }
    }
}
impl Default for LanConfig {
    fn default() -> Self {
        Self {
            bridge: String::new(), // automatic
            primary_cidr: (Ipv4Addr::new(192, 168, 2, 1), 24),
            // Generic defaults: no machine-specific ports. "Own network" wired ports come from Settings.
            legacy_alias: None,
            wired: Vec::new(),
            extra_nat_cidrs: Vec::new(),
            pause_airdrop: false,
            allow_lan_to_mac: false,
        }
    }
}
impl Default for CarrierConfig {
    fn default() -> Self {
        Self { service_name: "TetherSource".into(), ifname: "lo0".into(), addr: (Ipv4Addr::new(172, 20, 42, 42), 32) }
    }
}
impl Default for PowerConfig {
    fn default() -> Self {
        Self { lid_cutoff_percent: 20 }
    }
}
/// Linux: runtime files under `/run`, state under `/var/lib`; there is no code signature to check (the control
/// socket belongs to the user at the console), and the lease file is dnsmasq's.
#[cfg(target_os = "linux")]
impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            ctl_socket: "/run/lanloom/ctl.sock".into(),
            status_socket: "/run/lanloom/status.sock".into(),
            state_dir: "/var/lib/lanloom".into(),
            client_requirement: String::new(),
            require_signature: false,
            bootpd_leases: "/run/lanloom/dnsmasq.leases".into(),
        }
    }
}
#[cfg(not(target_os = "linux"))]
impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            ctl_socket: "/var/run/lanloom/ctl.sock".into(),
            status_socket: "/var/run/lanloom/status.sock".into(),
            state_dir: "/var/db/lanloom".into(),
            client_requirement: "identifier \"dev.lanloom.app\"".into(),
            require_signature: true,
            bootpd_leases: "/var/db/dhcpd_leases".into(),
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let c: Config = toml::from_str(text)?;
        c.validate()?;
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Read { path: path.display().to_string(), source })?;
        Self::parse(&text)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let s = &self.phone.usb_serial;
        if !s.is_empty() && !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(ConfigError::Invalid(format!("phone.usb_serial {s:?}")));
        }
        if self.power.lid_cutoff_percent < 20 {
            return Err(ConfigError::Invalid("power.lid_cutoff_percent must be >= 20".into()));
        }
        if self.dns.upstreams.is_empty() && !self.dns.phone_dns_fallback {
            return Err(ConfigError::Invalid("dns: no upstreams and phone fallback disabled".into()));
        }
        if self.phone.gateway_verify_timeout_ms == 0 || self.phone.hold_grace_secs == 0 {
            return Err(ConfigError::Invalid("phone timers must be > 0".into()));
        }
        for m in &self.loop_guard.phone_wifi_macs {
            if parse_mac(m).is_none() {
                return Err(ConfigError::Invalid(format!("loop_guard: bad MAC {m}")));
            }
        }
        Ok(())
    }

    pub fn phone_link_spec(&self) -> platform::PhoneLinkSpec {
        platform::PhoneLinkSpec {
            usb_serial: self.phone.usb_serial.clone(),
            hold_grace: std::time::Duration::from_secs(self.phone.hold_grace_secs),
            gateway_verify_timeout: std::time::Duration::from_millis(self.phone.gateway_verify_timeout_ms),
            engine_placement: self.phone.engine_placement,
        }
    }

    pub fn lan_spec(&self) -> platform::LanSpec {
        platform::LanSpec {
            bridge_ifname: self.lan.bridge.clone(),
            primary_cidr: self.lan.primary_cidr,
            legacy_alias: self.lan.legacy_alias,
            wired_members: self
                .lan
                .wired
                .iter()
                .map(|w| platform::WiredMember {
                    ifname: w.ifname.clone(),
                    service_name: w.service_name.clone(),
                    standalone_addr: w.standalone_addr,
                    mode: w.mode,
                })
                .collect(),
            wifi: None,
        }
    }

    pub fn carrier_spec(&self) -> platform::CarrierSpec {
        platform::CarrierSpec {
            service_name: self.carrier.service_name.clone(),
            ifname: self.carrier.ifname.clone(),
            addr: self.carrier.addr,
        }
    }

    /// LAN networks NATed out the phone link.
    pub fn nat_cidrs(&self) -> Vec<(Ipv4Addr, u8)> {
        let (a, p) = self.lan.primary_cidr;
        let mut v = vec![(network(a, p), p)];
        v.extend(self.lan.extra_nat_cidrs.iter().copied());
        v
    }
}

pub fn network(a: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) };
    Ipv4Addr::from(u32::from(a) & mask)
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut n = 0;
    for part in s.split(':') {
        if n == 6 || part.len() != 2 {
            return None;
        }
        out[n] = u8::from_str_radix(part, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_roundtrip() {
        let c = Config::default();
        c.validate().unwrap();
        let text = toml::to_string(&c).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), c);
    }

    #[test]
    fn partial_file_uses_defaults() {
        let c = Config::parse("[dns]\nupstreams = [\"8.8.8.8\"]\n").unwrap();
        assert_eq!(c.dns.upstreams, vec![Ipv4Addr::new(8, 8, 8, 8)]);
        assert_eq!(c.phone.usb_serial, "", "automatic by default");
        assert!(c.dns.phone_dns_fallback);
    }

    #[test]
    fn rejects_bad_values() {
        assert!(Config::parse("[power]\nlid_cutoff_percent = 5\n").is_err());
        assert!(Config::parse("[loop_guard]\nphone_wifi_macs = [\"zz:00\"]\n").is_err());
        assert!(Config::parse("[nope]\nx = 1\n").is_err());
    }

    #[test]
    fn nat_cidrs_are_networks() {
        let c = Config::default();
        assert_eq!(c.nat_cidrs(), vec![(Ipv4Addr::new(192, 168, 2, 0), 24)], "generic: the hotspot subnet only");
        assert_eq!(parse_mac("02:4f:52:24:37:01"), Some([2, 0x4f, 0x52, 0x24, 0x37, 1]));
    }
}

#[cfg(test)]
mod example_file {
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn deploy_example_parses_and_matches_defaults() {
        let text = include_str!("../../../deploy/config.example.toml");
        let c = super::Config::parse(text).unwrap();
        assert_eq!(c, super::Config::default());
    }

    /// The macOS example still parses everywhere (same schema).
    #[cfg(target_os = "linux")]
    #[test]
    fn deploy_examples_parse_and_the_linux_one_matches_defaults() {
        super::Config::parse(include_str!("../../../deploy/config.example.toml")).unwrap();
        let c = super::Config::parse(include_str!("../../../deploy/config.linux.example.toml")).unwrap();
        assert_eq!(c, super::Config::default());
    }
}
