//! App ↔ broker IPC (PLAN.md §5.1): length-prefixed JSON, closed enums only.
//! Frame = u32 little-endian length + UTF-8 JSON body, body ≤ 64 KiB.

use serde::{Deserialize, Serialize};

use crate::faults::{Fault, RouterState};

pub const MAX_FRAME: usize = 64 * 1024;
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Hello { version: u32 },
    AcquireLease,
    Heartbeat,
    ReleaseLease,
    SetEnabled { enabled: bool },
    SetLidMode { enabled: bool },
    Repair { action: RepairKind },
    /// User-confirmed "Restore stock pf ruleset" (§5.3, §7 Q3). `confirmed` must be true.
    RestoreStockFirewall { confirmed: bool },
    /// Block / allow a hotspot device's internet (by MAC; it stays on the hotspot and the LAN).
    SetDeviceBlocked { mac: String, blocked: bool },
    /// Custom device name; `None` or blank = back to the name the device announces.
    SetDeviceName { mac: String, name: Option<String> },
    /// Settings window (validated; persisted; applied live).
    SetSettings { settings: crate::settings::Settings },
    /// Where the phone-link engine runs (persisted; reopens the phone link).
    SetEnginePlacement { placement: platform::EnginePlacement },
    /// Hotspot name / channel / security and optionally a new password; restarts Internet Sharing once.
    SetHotspot { ssid: String, channel: u32, security: String, password: Option<Secret> },
    /// Internet Sharing on/off and the ports in "To devices using" (validated against `sharing_ports`); restarts
    /// Internet Sharing once.
    SetSharing { enabled: bool, ports: Vec<String> },
    GetStatus,
    Subscribe,
}

/// A password on the wire: never printed by `{:?}` (requests may be logged).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairKind {
    Lan,
    Firewall,
    Carrier,
    PhoneLink,
    /// One-click repair: everything above.
    All,
}

impl Request {
    /// Mutating requests need a code-signature-verified peer (status.sock refuses them outright).
    pub fn is_mutating(&self) -> bool {
        !matches!(self, Request::Hello { .. } | Request::GetStatus | Request::Subscribe)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello { version: u32 },
    Ok,
    Status(Status),
    /// Pushed to subscribers on every change.
    Event(Status),
    Error { code: ErrorCode, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    Unauthorized,
    ReadOnly,
    RateLimited,
    LeaseHeld,
    NotLeaseHolder,
    NotConfirmed,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Status {
    pub state: Option<RouterState>,
    pub faults: Vec<Fault>,
    pub enabled: bool,
    pub lease_held: bool,
    pub lid_mode: bool,
    /// The AirDrop / Continuity radio is paused while the hotspot is on (Settings).
    #[serde(default)]
    pub airdrop_paused: bool,
    /// Where the internet comes from right now: "phone", "wifi", or `None`.
    #[serde(default)]
    pub active_source: Option<String>,
    /// Ports Internet Sharing can share to, with what is selected (menu: Internet Sharing).
    #[serde(default)]
    pub sharing_ports: Vec<platform::SharingPort>,
    /// Internet Sharing's own switch (`None` = not readable).
    #[serde(default)]
    pub sharing_on: Option<bool>,
    /// A sharing change is being applied (Internet Sharing restarts, 10–30 s).
    #[serde(default)]
    pub sharing_applying: bool,
    /// Why the last sharing change failed (cleared by the next one).
    #[serde(default)]
    pub sharing_error: Option<String>,
    pub phone: Option<PhoneStatus>,
    pub uplink_installed: bool,
    pub firewall_applied: bool,
    pub dns_running: bool,
    pub seq: u64,
    /// Battery / AC / thermal as the lid policy sees them (menu: battery % and cutoff).
    #[serde(default)]
    pub power: Option<PowerView>,
    /// Internet Sharing bridge and wired members (`None` while routing is off).
    #[serde(default)]
    pub lan: Option<LanView>,
    #[serde(default)]
    pub vpn_active: bool,
    /// Data-plane crashes recovered since the broker started.
    #[serde(default)]
    pub dataplane_restarts: u32,
    /// Devices on the hotspot / LAN bridge (plus blocked ones that are away).
    #[serde(default)]
    pub devices: Vec<DeviceView>,
    /// Internet Sharing's Wi-Fi settings (no password).
    #[serde(default)]
    pub hotspot: Option<crate::hotspot::HotspotView>,
    /// Live speed and data used.
    #[serde(default)]
    pub traffic: Option<TrafficView>,
    /// Effective settings (for the Settings window).
    #[serde(default)]
    pub settings: Option<crate::settings::Settings>,
    /// Phones on USB (Settings phone picker).
    #[serde(default)]
    pub phones: Vec<platform::UsbPhone>,
    /// The phone in use (product name, else serial).
    #[serde(default)]
    pub phone_name: Option<String>,
    /// Wired Ethernet ports (Settings › Wired ports).
    #[serde(default)]
    pub ethernet_ports: Vec<platform::EthernetPort>,
    /// Where the phone-link engine runs now.
    #[serde(default)]
    pub engine_placement: Option<platform::EnginePlacement>,
    /// Recent notifications (the app shows the ones it has not shown yet).
    #[serde(default)]
    pub notices: Vec<crate::notify::Notice>,
    /// Power-cut backup (Settings): watching, waiting for the phone, sharing. While it shares, `enabled` reads true.
    #[serde(default)]
    pub backup: crate::backup::BackupView,
    /// Routing is on, and the hotspot waits for a phone or a cable (setting `stop_without_source`).
    #[serde(default)]
    pub waiting_for_source: bool,
}

impl Status {
    /// What any local account may see: whether the router runs and is healthy, nothing about devices, the hotspot,
    /// the phone, settings or traffic. Every field stays present (the app decodes them all).
    pub fn redacted(&self) -> Status {
        Status {
            state: self.state.clone(),
            faults: self.faults.clone(),
            enabled: self.enabled,
            lease_held: self.lease_held,
            lid_mode: self.lid_mode,
            uplink_installed: self.uplink_installed,
            firewall_applied: self.firewall_applied,
            dns_running: self.dns_running,
            seq: self.seq,
            ..Status::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrafficView {
    /// bits/s through the phone link (all mobile data: the Mac + the hotspot)
    pub mobile_down_bps: u64,
    pub mobile_up_bps: u64,
    /// bits/s to / from hotspot devices
    pub hotspot_down_bps: u64,
    pub hotspot_up_bps: u64,
    pub today_mobile_bytes: u64,
    pub today_hotspot_bytes: u64,
    pub month_mobile_bytes: u64,
    /// newest first, up to 7
    pub days: Vec<DayView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DayView {
    pub date: String,
    pub mobile_bytes: u64,
    pub hotspot_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeviceView {
    pub mac: String,
    pub name: String,
    /// What the device calls itself (DHCP), shown under a custom name.
    pub announced_name: Option<String>,
    pub custom_name: bool,
    pub ip: Option<String>,
    pub online: bool,
    pub idle_secs: u32,
    pub wired: bool,
    pub blocked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PowerView {
    pub battery_percent: Option<u8>,
    pub on_ac: bool,
    pub thermal_critical: bool,
    pub cutoff_percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LanView {
    pub bridge_present: bool,
    pub ap_active: bool,
    pub members: Vec<String>,
    /// Each configured wired member (`deb` on en11) and whether it is in the bridge.
    pub wired: Vec<WiredView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WiredView {
    pub ifname: String,
    pub bridged: bool,
    /// The interface exists (adapter plugged in).
    #[serde(default = "yes")]
    pub present: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneStatus {
    pub ifname: String,
    pub addr: String,
    pub gateway: String,
    pub holding: bool,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("frame too large: {0}")]
    TooLarge(usize),
    #[error("bad json: {0}")]
    Json(String),
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(msg).map_err(|e| FrameError::Json(e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(FrameError::TooLarge(body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Incremental decoder: feed bytes, pull complete messages.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_msg<T: for<'de> Deserialize<'de>>(&mut self) -> Result<Option<T>, FrameError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if len > MAX_FRAME {
            return Err(FrameError::TooLarge(len));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let msg = serde_json::from_slice(&self.buf[4..4 + len]).map_err(|e| FrameError::Json(e.to_string()));
        self.buf.drain(..4 + len);
        msg.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hotspot client cycling MACs with the longest names must never push the status past one frame (the app
    /// would silently stop getting updates): every list in it is capped.
    #[test]
    fn worst_case_status_fits_one_frame() {
        let long = "🛰".repeat(crate::devices::MAX_NAME); // 4 bytes per char in JSON
        let devices = (0..crate::devices::MAX_DEVICES)
            .map(|i| DeviceView {
                mac: format!("02:00:00:00:{:02x}:{:02x}", i / 256, i % 256),
                name: long.clone(),
                announced_name: Some(long.clone()),
                custom_name: true,
                ip: Some(format!("192.168.2.{}", i + 2)),
                online: true,
                idle_secs: u32::MAX,
                wired: false,
                blocked: true,
            })
            .collect();
        let notices = (0..crate::notify::KEEP)
            .map(|i| crate::notify::Notice {
                id: u64::MAX - i as u64,
                kind: crate::notify::NoticeKind::NewDevice,
                title: format!("New device on the hotspot {long}"),
                body: format!("{long} (192.168.2.254) joined for the first time."),
            })
            .collect();
        let mut settings = crate::settings::Settings::default();
        settings.local_names = (0..crate::settings::MAX_NAMES)
            .map(|i| crate::settings::LocalName { name: "a".repeat(63), ip: std::net::Ipv4Addr::new(192, 168, 2, i as u8) })
            .collect();
        let s = Status { devices, notices, settings: Some(settings), ..Status::default() };
        let n = encode(&Response::Status(s)).expect("encodes").len();
        assert!(n < MAX_FRAME, "worst-case status is {n} bytes, frame limit {MAX_FRAME}");
    }

    #[test]
    fn other_accounts_see_only_whether_the_router_runs() {
        let full = Status {
            enabled: true,
            lease_held: true,
            dns_running: true,
            seq: 9,
            devices: vec![DeviceView {
                mac: "02:00:00:00:00:01".into(),
                name: "Alex's iPhone".into(),
                announced_name: None,
                custom_name: false,
                ip: Some("192.168.2.17".into()),
                online: true,
                idle_secs: 0,
                wired: false,
                blocked: false,
            }],
            hotspot: Some(crate::hotspot::HotspotView { ssid: "home".into(), channel: 1, security: "WPA3 Personal".into(), sharing_on: true }),
            phone_name: Some("vivo V2437".into()),
            ..Status::default()
        };
        let r = full.redacted();
        assert!(r.enabled && r.lease_held && r.dns_running && r.seq == 9);
        assert!(r.devices.is_empty() && r.hotspot.is_none() && r.phone_name.is_none());
        let json = serde_json::to_value(&r).unwrap();
        let all = serde_json::to_value(&full).unwrap();
        let keys = |v: &serde_json::Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&json), keys(&all), "every key the app decodes is still there");
    }

    #[test]
    fn roundtrip_split_frames() {
        let a = encode(&Request::SetEnabled { enabled: true }).unwrap();
        let b = encode(&Request::Heartbeat).unwrap();
        let mut all = a.clone();
        all.extend_from_slice(&b);
        let mut d = Decoder::default();
        for chunk in all.chunks(3) {
            d.feed(chunk);
        }
        assert_eq!(d.next_msg::<Request>().unwrap(), Some(Request::SetEnabled { enabled: true }));
        assert_eq!(d.next_msg::<Request>().unwrap(), Some(Request::Heartbeat));
        assert_eq!(d.next_msg::<Request>().unwrap(), None);
    }

    #[test]
    fn closed_enum_rejects_unknown() {
        let mut d = Decoder::default();
        let body = br#"{"op":"run_shell","cmd":"x"}"#;
        d.feed(&(body.len() as u32).to_le_bytes());
        d.feed(body);
        assert!(matches!(d.next_msg::<Request>(), Err(FrameError::Json(_))));
        let mut d = Decoder::default();
        d.feed(&(u32::MAX).to_le_bytes());
        assert!(matches!(d.next_msg::<Request>(), Err(FrameError::TooLarge(_))));
    }

    #[test]
    fn hotspot_password_never_shows_in_debug_output() {
        let r = Request::SetHotspot { ssid: "lanloom-test".into(), channel: 11, security: "WPA3 Personal".into(), password: Some(Secret("hunter2hunter2".into())) };
        assert!(!format!("{r:?}").contains("hunter2"));
        let mut d = Decoder::default();
        d.feed(&encode(&r).unwrap());
        assert_eq!(d.next_msg::<Request>().unwrap(), Some(r), "still sent as a plain string");
    }

    #[test]
    fn mutating_classification() {
        assert!(!Request::GetStatus.is_mutating());
        assert!(!Request::Subscribe.is_mutating());
        assert!(Request::SetEnabled { enabled: false }.is_mutating());
        assert!(Request::RestoreStockFirewall { confirmed: true }.is_mutating());
    }
}

#[cfg(test)]
mod swift_wire {
    /// The app's set_settings JSON (written by a Swift encoder when LANLOOM_REQ_JSON is set) parses here.
    #[test]
    fn swift_settings_request_parses() {
        let Ok(p) = std::env::var("LANLOOM_REQ_JSON") else { return };
        let body = std::fs::read(p).unwrap();
        let r: super::Request = serde_json::from_slice(&body).unwrap();
        let super::Request::SetSettings { settings } = r else { panic!("{r:?}") };
        assert_eq!(settings.wired_ports[0].ifname, "en11");
        assert_eq!(settings.local_names[0].ip, std::net::Ipv4Addr::new(192, 168, 5, 10));
        assert!(settings.validate().is_ok());
    }
}
