//! User-visible state and typed `Degraded` reasons (PLAN.md §4.3).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Fault {
    PhoneAbsent,
    /// Phone present but USB tethering off (`mtp,adb`): v1 has no relay fallback (§7 Q2).
    PhoneTetheringOff,
    /// USB blink in progress (≤ hold grace). Informational.
    PhoneLinkHolding,
    /// The phone is tethering, but another program on this Mac (detail: who) holds its USB tethering interface, so
    /// Lanloom cannot open it. Only the user can end it (quit or retire that program).
    PhoneInUse(String),
    PhoneLinkError(String),
    /// The phone is connected, but nothing comes back from the internet through it (see `internet`). Informational:
    /// only the phone can change it.
    PhoneNoInternet,
    CarrierMissing,
    SharingOff,
    /// Internet Sharing's upstream ("Share your connection from") is not TetherSource: Lanloom re-points it.
    SharingNeedsReselect,
    /// Internet Sharing is switched on but not running: Lanloom restarts it (with backoff). Informational.
    SharingStarting,
    /// Internet Sharing is switched on but none of its ports exists (adapter unplugged). Informational.
    SharingNoPorts,
    /// Internet Sharing is switched on but left stopped: its Wi-Fi hotspot would take the Wi-Fi the Mac's own
    /// internet comes over (source: Wi-Fi). Informational.
    SharingPausedForWifi,
    MemberMissing(String),
    AliasMissing,
    DnsPortBusy(u32),
    FirewallTampered,
    /// pf `com.apple/*` hooks missing: LAN blocked until the user confirms a stock restore (§7 Q3).
    FirewallHooksMissing,
    BatteryCutoff,
    ThermalRevert,
    /// A full-tunnel VPN owns the primary route; our uplink yields (T-R11). Informational.
    VpnActive,
    /// "Share from: Wi-Fi" is chosen but the Mac is not connected to a Wi-Fi network (or the Wi-Fi is the hotspot).
    NoWifiUplink,
    /// "Share from: Ethernet" is chosen but no wired port has a router behind it.
    NoEthernetUplink,
    BackendError(String),
}

impl Fault {
    /// Informational faults don't make the router `Degraded` on their own.
    pub fn is_informational(&self) -> bool {
        // Internet Sharing off is a choice (the menu switch): the Mac itself is still online.
        matches!(
            self,
            Fault::PhoneLinkHolding | Fault::PhoneNoInternet | Fault::VpnActive | Fault::SharingOff | Fault::SharingStarting | Fault::SharingNoPorts | Fault::SharingPausedForWifi
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "faults", rename_all = "snake_case")]
pub enum RouterState {
    Off,
    Starting,
    Running,
    Degraded(Vec<Fault>),
    Stopping,
}
