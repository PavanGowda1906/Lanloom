//! Platform boundary (PLAN.md §2.3), v1 (zero-adb: no TUN / relay types).
//!
//! Nothing here names a protocol, driver or OS mechanism: RNDIS, nusb, feth, BPF, pf, SCDynamicStore stay inside
//! the backends. Static dispatch: binaries pick one backend with `cfg`; methods return `Send` futures (RPITIT).

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

#[cfg(unix)]
pub type PlatformFd = std::os::fd::OwnedFd;
#[cfg(windows)]
pub type PlatformFd = std::os::windows::io::OwnedHandle;

pub type Result<T> = std::result::Result<T, BackendError>;

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("unsupported on this platform: {0}")]
    Unsupported(&'static str),
    #[error("permission denied: {0}")]
    Permission(&'static str),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("os error {code} in {op}")]
    Os { op: &'static str, code: i32 },
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("timed out: {0}")]
    Timeout(&'static str),
    /// pf has no `com.apple/*` hooks; only a user-confirmed stock restore fixes it (§5.3, §7 Q3).
    #[error("firewall hooks missing")]
    FirewallHooksMissing,
    /// A guard refused an operation that PLAN.md forbids (argv assert, O-R rules).
    #[error("forbidden operation refused: {0}")]
    Forbidden(String),
    #[error("{0}")]
    Other(String),
}

impl BackendError {
    pub fn os(op: &'static str, err: &std::io::Error) -> Self {
        Self::Os { op, code: err.raw_os_error().unwrap_or(-1) }
    }
}

// ---------------------------------------------------------------- capabilities & events

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessPointMode {
    Supervised,
    Owned,
    None,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrivilegeModel {
    LaunchdDaemon,
    SystemdService,
    WindowsService,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhoneLinkKind {
    /// The OS has no driver; the backend runs its own (macOS).
    UserspaceDriver,
    /// The OS driver provides the interface; the backend only discovers it (Linux, Windows).
    InboxDriver,
    None,
}

#[derive(Debug, Clone)]
pub struct Capabilities {
    pub creates_access_point: AccessPointMode,
    pub provides_dhcp: bool,
    pub has_carrier: bool,
    pub lid_closed_mode: bool,
    pub privilege_model: PrivilegeModel,
    pub phone_link: PhoneLinkKind,
}

/// Level-triggered hints: the reconciler re-reads actual state on every event, so events may be coalesced.
#[derive(Debug, Clone, PartialEq)]
pub enum PlatformEvent {
    InterfacesChanged,
    LanTopologyChanged,
    UpstreamConfigChanged,
    FirewallTampered,
    PhoneLinkChanged,
    Power(PowerEvent),
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PowerEvent {
    WillSleep { ack: SleepAckToken },
    DidWake,
    ClamshellChanged { closed: bool },
    BatteryChanged { percent: u8, on_ac: bool },
    Thermal { critical: bool },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepAckToken(pub isize);

// ---------------------------------------------------------------- phone link (primary WAN, §2.5)

/// What to bring up. Only `usb_serial` is ever opened (PLAN.md O-R1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhoneLinkSpec {
    pub usb_serial: String,
    /// Keep interface + address through a USB blink for this long.
    pub hold_grace: Duration,
    /// The cached gateway must answer ARP within this, else a full DHCP cycle.
    pub gateway_verify_timeout: Duration,
    /// Where the userspace engine runs (macOS; ignored by inbox-driver backends). Decided by T-R0 (§7 Q6).
    pub engine_placement: EnginePlacement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EnginePlacement {
    /// In the root broker (always works; §7 Q6 fallback).
    #[default]
    Broker,
    /// In the unprivileged data plane (requires T-R0 pass).
    Dataplane,
}

impl PhoneLinkSpec {
    pub fn new(usb_serial: impl Into<String>) -> Self {
        Self {
            usb_serial: usb_serial.into(),
            hold_grace: Duration::from_secs(30),
            gateway_verify_timeout: Duration::from_millis(500),
            engine_placement: EnginePlacement::Broker,
        }
    }
}

/// The phone's DHCP answer is untrusted input that root turns into an interface address and a route: refuse what
/// no tethering phone would hand out (loopback, multicast, reserved, link-local, broadcast, Lanloom's own carrier
/// address, a prefix outside /8–/30, a gateway outside the subnet or equal to the address). Returns the DNS
/// servers worth using (same rules, at most 4), or why the lease is refused.
pub fn check_phone_lease(addr: Ipv4Addr, prefix: u8, gateway: Ipv4Addr, dns: &[Ipv4Addr]) -> std::result::Result<Vec<Ipv4Addr>, String> {
    let host_ok = |a: Ipv4Addr| {
        !(a.is_unspecified()
            || a.is_loopback()
            || a.is_multicast()
            || a.is_broadcast()
            || a.is_link_local()
            || a.octets()[0] == 0
            || a.octets()[0] >= 240
            || a == Ipv4Addr::new(172, 20, 42, 42))
    };
    if !(8..=30).contains(&prefix) {
        return Err(format!("prefix /{prefix}"));
    }
    if !host_ok(addr) {
        return Err(format!("address {addr}"));
    }
    let mask = u32::MAX << (32 - u32::from(prefix));
    let net = u32::from(addr) & mask;
    let bcast = net | !mask;
    let a = u32::from(addr);
    if a == net || a == bcast {
        return Err(format!("address {addr} is the network or broadcast address of /{prefix}"));
    }
    let g = u32::from(gateway);
    if !host_ok(gateway) || gateway == addr || g & mask != net || g == net || g == bcast {
        return Err(format!("gateway {gateway} for {addr}/{prefix}"));
    }
    Ok(dns.iter().copied().filter(|d| host_ok(*d)).take(4).collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhoneLinkState {
    /// No device with the pinned serial.
    Absent,
    /// The pinned phone is attached but exposes no tethering interface (USB tethering off, e.g. `mtp,adb`).
    TetheringOff,
    Up { ifname: String, addr: Ipv4Addr, prefix: u8, gateway: Ipv4Addr, dns: Vec<Ipv4Addr>, readdressed: bool },
    /// USB gone, interface + address kept (≤ hold_grace).
    Holding { ifname: String, since_unix_ms: u64 },
    /// The phone is tethering, but another program holds its tethering interface, so the link cannot open
    /// (`by`: the holder as shown to the user, e.g. "AndroidTether (pid 526)").
    InUse { by: String },
}

pub trait PhoneLinkHandle: Send + 'static {
    fn ifname(&self) -> &str;
    fn state(&self) -> watch::Receiver<PhoneLinkState>;
    /// Unix: duplicated handles the data plane needs to run `LinkEngine` (empty when the OS driver does the work or
    /// the engine stays in the broker). Borrows, so the broker keeps the handle for `close_phone_link`.
    fn transferable_fds(&self) -> std::io::Result<Vec<PlatformFd>>;
}

/// Data-path engine for backends whose phone link needs userspace I/O. `NoEngine` elsewhere.
pub trait LinkEngine: Send + 'static {
    /// `control`: broker↔engine channel (socketpair end on Unix).
    fn run(spec: PhoneLinkSpec, fds: Vec<PlatformFd>, control: PlatformFd) -> impl Future<Output = Result<()>> + Send;
}

/// For inbox-driver backends (and tests): nothing to run.
pub struct NoEngine;
impl LinkEngine for NoEngine {
    async fn run(_spec: PhoneLinkSpec, _fds: Vec<PlatformFd>, _control: PlatformFd) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------- uplink, LAN, carrier, firewall, power

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UplinkSpec {
    pub ifname: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    /// What the host itself should resolve with (our forwarder).
    pub dns: Vec<Ipv4Addr>,
    pub make_primary: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UplinkToken(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiApSpec {
    pub ssid: String,
    pub channel_2g4: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberAddrMode {
    /// B: the member keeps its static address even while bridged.
    KeepAddrWhileBridged,
    /// A: service disabled while running, address moves to the bridge as an alias.
    MoveAddrToBridge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WiredMember {
    pub ifname: String,
    pub service_name: String,
    pub standalone_addr: (Ipv4Addr, u8),
    pub mode: MemberAddrMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanSpec {
    pub bridge_ifname: String,
    pub primary_cidr: (Ipv4Addr, u8),
    pub legacy_alias: Option<(Ipv4Addr, u8)>,
    pub wired_members: Vec<WiredMember>,
    pub wifi: Option<WifiApSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CarrierHealth {
    Ok,
    Missing,
    Disabled,
    WrongAddress,
    NotPrimaryForSharing,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LanFault {
    MemberMissing(String),
    AliasMissing,
    /// Internet Sharing is switched off (its own switch): a choice, nothing to repair.
    SharingOff,
    /// Internet Sharing is switched on but not running (no bridge): it stopped on its own (its upstream went away,
    /// a wake, a crash). Repaired by restarting it. `uses_wifi`: the Wi-Fi is one of its ports (restarting it
    /// turns the Wi-Fi into the hotspot, so not while the Mac's own internet comes over that Wi-Fi).
    SharingStalled { uses_wifi: bool },
    /// Internet Sharing is switched on, but none of the ports it shares to exists now (adapter unplugged): it can't
    /// run until one comes back. Nothing to repair.
    SharingNoPorts,
    DnsPortBusy(u32),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanStatus {
    pub bridge_present: bool,
    pub bridge_addrs: Vec<(Ipv4Addr, u8)>,
    pub members: Vec<String>,
    pub ap_active: bool,
    /// Configured wired members whose interface does not exist (adapter unplugged): not a fault, nothing to repair.
    pub absent_members: Vec<String>,
    /// Devices the LAN bridge currently knows (its address cache).
    pub clients: Vec<LanClient>,
    pub upstream_carrier: CarrierHealth,
    pub faults: Vec<LanFault>,
}
/// A port Internet Sharing can share to ("To devices using"): Wi-Fi or a wired port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharingPort {
    pub ifname: String,
    /// The hardware port as System Settings shows it (e.g. "Wi-Fi", "USB 10/100 LAN").
    pub name: String,
    pub wifi: bool,
    /// The interface exists now (adapter plugged in).
    pub present: bool,
    /// Selected in "To devices using" now.
    pub shared: bool,
}

/// The Mac's own Wi-Fi connection as a client (it joined a network): a possible internet source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiUplink {
    pub ifname: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
}

/// A wired port of this Mac with a router behind it (a cable to the home router): a possible internet source, and never
/// a port to join to the hotspot's network: two networks with a DHCP server each would become one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EthernetUplink {
    pub ifname: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
    /// Selected in Internet Sharing ("To devices using"): macOS shares *to* it, so it cannot be the source.
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EthernetPort {
    pub ifname: String,
    /// The network service name in System Settings (e.g. "Portncs 100Mbps").
    pub service: String,
    /// The hardware port (e.g. "USB 10/100 LAN").
    pub hardware: String,
    /// The interface exists now (adapter plugged in).
    pub present: bool,
    /// Its own IPv4 address now, if any.
    pub ipv4: Option<(Ipv4Addr, u8)>,
    /// Selected in Internet Sharing's "To devices using" (then its devices get DHCP from the hotspot).
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbPhone {
    pub serial: String,
    pub name: String,
    /// USB tethering is on (a tethering interface is exposed).
    pub tethering: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanClient {
    pub mac: [u8; 6],
    /// Bridge member it was seen on (`ap1` = Wi-Fi, `en11` = wired).
    pub via: String,
    /// Seconds since the bridge last saw traffic from it.
    pub idle_secs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairAction {
    ReAddMember(String),
    RestoreAlias,
    /// Internet Sharing is switched on but not running: point it at the carrier and restart it once. Returns
    /// without waiting for it to come up (the next passes see the bridge).
    StartSharing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarrierSpec {
    pub service_name: String,
    pub ifname: String,
    pub addr: (Ipv4Addr, u8),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CarrierOutcome {
    AlreadyEnabled,
    Enabled,
    AddressFixed,
    /// New UUID: Internet Sharing may need GUI re-select.
    Recreated,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarrierToken {
    pub service_id: String,
    pub outcome: CarrierOutcome,
}

/// Kernel NAT for LAN clients out of the phone link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NatSpec {
    /// Empty: no way out yet. Only the rules for the LAN's own devices are loaded.
    pub ext_ifname: String,
    pub lan_cidrs: Vec<(Ipv4Addr, u8)>,
    /// The phone's tether subnet: LAN clients may not reach it.
    pub phone_net: Option<(Ipv4Addr, u8)>,
    /// Known/configured phone Wi-Fi addresses on our AP (routing-loop guard, §5.3). Never default-deny.
    pub loop_guard: Vec<Ipv4Addr>,
    /// LAN clients the user blocked from the internet (they stay on the hotspot and the LAN).
    pub blocked: Vec<Ipv4Addr>,
    /// `Some(allowed)`: LAN devices may not open TCP connections to the Mac itself, except DNS and the devices in
    /// `allowed` (on wired ports). `None`: no such shield.
    pub mac_shield: Option<Vec<Ipv4Addr>>,
}

/// Typed, generated rules only; no free-form rule text crosses any boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallPlan {
    pub lan_ifname: String,
    pub dns_redirect: Option<(SocketAddrV4, u16)>,
    pub nat: Option<NatSpec>,
    /// Without `nat` (not sharing, the Mac online through the phone): guard this uplink interface only, so nothing
    /// on the phone's side can open a connection to the Mac.
    pub uplink_guard: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsSocketSpec {
    pub bind: SocketAddrV4,
    pub fallback_port: u16,
}
/// Pre-bound sockets (port 53 needs privilege).
#[derive(Debug)]
pub struct BoundDns {
    pub udp: std::net::UdpSocket,
    pub tcp: std::net::TcpListener,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotspotSettings {
    pub ssid: String,
    pub channel: u32,
    pub security: String,
    pub sharing_on: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotspotApplied {
    /// Internet Sharing was on and has been restarted with the new settings.
    pub restarted: bool,
    /// …and its bridge came back within the wait.
    pub back_up: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AwakeToken(pub u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LidModeSpec {
    /// Revert below this battery percentage (>= 20).
    pub cutoff_percent: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub reverted_lid_mode: bool,
    pub removed_stale_anchor: bool,
    pub removed_stale_uplink: bool,
    pub disabled_stale_carrier: bool,
    pub restored_wired_standalone: bool,
    pub removed_stale_phone_link: bool,
    /// The AirDrop / Continuity radio was left paused by a crash and is back on.
    pub resumed_airdrop: bool,
}

// ---------------------------------------------------------------- the trait

pub trait PlatformBackend: Send + Sync + 'static {
    type PhoneLink: PhoneLinkHandle;
    type LinkEngine: LinkEngine;

    fn capabilities(&self) -> Capabilities;

    /// Starts OS watchers. Call once; events stop when the receiver is dropped.
    fn subscribe(&self) -> mpsc::Receiver<PlatformEvent>;

    // --- data-plane plumbing ---
    fn bind_dns(&self, spec: &DnsSocketSpec) -> impl Future<Output = Result<BoundDns>> + Send;
    fn set_ip_forwarding(&self, on: bool) -> impl Future<Output = Result<()>> + Send;
    /// The live IPv4 forwarding switch (`None` = cannot tell). Others flip it (macOS Internet Sharing sets it to 0
    /// whenever it stops), so the reconciler re-reads it instead of trusting its own last write.
    fn ip_forwarding_enabled(&self) -> impl Future<Output = Result<Option<bool>>> + Send {
        async { Ok(None) }
    }

    // --- phone link (primary WAN) ---
    fn open_phone_link(&self, spec: &PhoneLinkSpec) -> impl Future<Output = Result<Self::PhoneLink>> + Send;
    fn close_phone_link(&self, link: Self::PhoneLink) -> impl Future<Output = Result<()>> + Send;

    // --- uplink (default route + host DNS) ---
    /// Idempotent: installing again for the same interface replaces the previous uplink (wake re-assert).
    fn install_uplink(&self, spec: &UplinkSpec) -> impl Future<Output = Result<UplinkToken>> + Send;
    fn remove_uplink(&self, token: UplinkToken) -> impl Future<Output = Result<()>> + Send;
    /// True while a full-tunnel VPN owns the primary route (T-R11): the uplink then yields.
    fn vpn_primary_active(&self) -> impl Future<Output = Result<bool>> + Send;

    // --- LAN / AP ---
    fn lan_status(&self, spec: &LanSpec) -> impl Future<Output = Result<LanStatus>> + Send;
    fn repair_lan(&self, spec: &LanSpec, action: RepairAction) -> impl Future<Output = Result<()>> + Send;
    fn ensure_carrier(&self, spec: &CarrierSpec) -> impl Future<Output = Result<CarrierToken>> + Send;
    fn disable_carrier(&self, spec: &CarrierSpec) -> impl Future<Output = Result<()>> + Send;
    fn delete_carrier(&self, spec: &CarrierSpec) -> impl Future<Output = Result<()>> + Send;
    fn attach_wired(&self, spec: &LanSpec) -> impl Future<Output = Result<()>> + Send;
    fn restore_wired_standalone(&self, spec: &LanSpec) -> impl Future<Output = Result<()>> + Send;

    // --- firewall ---
    fn apply_firewall(&self, plan: &FirewallPlan) -> impl Future<Output = Result<()>> + Send;
    fn firewall_intact(&self) -> impl Future<Output = Result<bool>> + Send;
    fn clear_firewall(&self) -> impl Future<Output = Result<()>> + Send;
    /// User-confirmed only (UI button); saves the as-found ruleset first (§5.3).
    fn restore_stock_firewall(&self) -> impl Future<Output = Result<()>> + Send;

    /// (bytes in, bytes out) of an interface since it was created; `None` if it does not exist. Cheap: called every
    /// couple of seconds for the live speed.
    fn interface_bytes(&self, _ifname: &str) -> Option<(u64, u64)> {
        None
    }

    /// Wired Ethernet ports on this Mac (for the Settings "Wired ports" section).
    fn ethernet_ports(&self) -> Vec<EthernetPort> {
        Vec::new()
    }

    /// The bridge's address cache now (cheap, synchronous; for presence between passes). `None` = unavailable.
    fn bridge_clients(&self, _bridge: &str) -> Option<Vec<LanClient>> {
        None
    }

    /// The ARP table (interface, IPv4, MAC): IPs of devices with fixed addresses (no DHCP lease).
    fn arp_table(&self) -> Vec<(String, Ipv4Addr, [u8; 6])> {
        Vec::new()
    }

    /// IPv4 addresses currently on an interface.
    fn interface_ipv4(&self, _ifname: &str) -> Vec<(Ipv4Addr, u8)> {
        Vec::new()
    }

    /// Internet Sharing's LAN bridges with their IPv4 address (lowest first); empty if Sharing is off.
    fn lan_bridges(&self) -> Vec<(String, Ipv4Addr, u8)> {
        Vec::new()
    }

    /// Phones on USB that could be used (read-only scan, nothing is opened).
    fn usb_phones(&self) -> Vec<UsbPhone> {
        Vec::new()
    }

    /// ARP-probe LAN clients (unicast) on `bridge` from `src`; the MACs that answered. `None` = probing is not
    /// available. Blocking (~1 s): call from a blocking thread.
    fn probe_lan(&self, _bridge: &str, _src: Ipv4Addr, _targets: &[(Ipv4Addr, [u8; 6])]) -> Option<Vec<[u8; 6]>> {
        None
    }

    /// Does any of these servers on the internet answer over this interface? `None` = cannot be tried. Blocking (up to
    /// 5 s): call from a blocking thread.
    fn internet_reachable(&self, _ifname: &str, _servers: &[Ipv4Addr]) -> Option<bool> {
        None
    }

    // --- hotspot (Wi-Fi access point) settings ---
    fn hotspot_settings(&self) -> impl Future<Output = Result<Option<HotspotSettings>>> + Send {
        async { Ok(None) }
    }
    /// Change name / channel / security and optionally the password, then restart the access point once so they
    /// take effect. Callers validate first.
    fn set_hotspot_settings(
        &self,
        _s: &HotspotSettings,
        _password: Option<&str>,
    ) -> impl Future<Output = Result<HotspotApplied>> + Send {
        async { Err(BackendError::Unsupported("hotspot settings")) }
    }

    // --- Internet Sharing: on/off and "To devices using" ---
    /// Ports Internet Sharing can share to, with what is selected now.
    fn sharing_ports(&self) -> Vec<SharingPort> {
        Vec::new()
    }
    /// Switch Internet Sharing on with exactly these ports selected (restarting it once so they take effect), or
    /// off. Callers validate the port list against `sharing_ports` first.
    fn set_internet_sharing(&self, _on: bool, _ports: &[String]) -> impl Future<Output = Result<HotspotApplied>> + Send {
        async { Err(BackendError::Unsupported("Internet Sharing control")) }
    }
    /// Internet Sharing's own on/off switch (`None` = not readable here).
    fn internet_sharing_on(&self) -> Option<bool> {
        None
    }
    /// Wired ports with a router behind them, in the order of the Mac's network services.
    fn ethernet_uplinks(&self) -> Vec<EthernetUplink> {
        Vec::new()
    }
    /// A router is behind this wired port, whatever kind of port it is (a phone that tethers is one). Never the Wi-Fi.
    fn leads_to_router(&self, ifname: &str) -> bool {
        self.ethernet_uplinks().iter().any(|e| e.ifname == ifname)
    }
    /// A bridge that exists and is not Internet Sharing's (virtual machines make `bridge1NN` interfaces too).
    fn foreign_bridge(&self, _name: &str) -> bool {
        false
    }
    /// The system's number for an interface (`None`: there is no such interface now). An adapter that was pulled out can come
    /// back under the same name with another number.
    fn interface_index(&self, _ifname: &str) -> Option<u32> {
        None
    }
    /// The Mac's Wi-Fi as a client with an IPv4 address (not while it is the hotspot's access point).
    fn wifi_uplink(&self) -> Option<WifiUplink> {
        None
    }

    // --- AirDrop / Continuity radio (AWDL) ---
    // It shares the Wi-Fi radio with the hotspot and pulls it off the hotspot's channel; Lanloom can pause it while
    // the hotspot is on (a setting). Pause journals first, so a crash leaves nothing paused after the next start.
    /// Whether the AirDrop / Continuity radio is up now. `None` = no such radio here (or not readable).
    fn airdrop_radio_up(&self) -> Option<bool> {
        None
    }
    fn pause_airdrop(&self) -> impl Future<Output = Result<()>> + Send {
        async { Err(BackendError::Unsupported("pausing AirDrop")) }
    }
    fn resume_airdrop(&self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    // --- power ---
    fn hold_awake(&self, reason: &str) -> Result<AwakeToken>;
    fn release_awake(&self, token: AwakeToken) -> Result<()>;
    fn ack_sleep(&self, ack: SleepAckToken) -> Result<()>;
    fn enable_lid_mode(&self, spec: &LidModeSpec) -> impl Future<Output = Result<()>> + Send;
    /// Right after lid mode was turned off: if the lid is closed, closing it would sleep the Mac (no external
    /// display in use) and nobody is typing, put it to sleep now (macOS does not re-check a lid that is already
    /// closed). Ok(true) if it was sent to sleep.
    fn sleep_if_lid_closed(&self) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }
    fn disable_lid_mode(&self) -> impl Future<Output = Result<()>> + Send;
    /// `resume`: routing will start again right away (the user never stopped it). Then whatever keeps the LAN side
    /// up is left in place instead of being torn down and re-created: on macOS, disabling TetherSource makes
    /// Internet Sharing stop, so a broker restart must not do it.
    fn recover_from_crash(&self, resume: bool) -> impl Future<Output = Result<RecoveryReport>> + Send;
}

#[cfg(test)]
mod lease_tests {
    use super::*;

    #[test]
    fn hostile_phone_leases_are_refused() {
        let ip = Ipv4Addr::new;
        assert_eq!(check_phone_lease(ip(10, 136, 188, 1), 24, ip(10, 136, 188, 61), &[ip(10, 136, 188, 61)]), Ok(vec![ip(10, 136, 188, 61)]));
        assert!(check_phone_lease(ip(192, 168, 42, 129), 24, ip(192, 168, 42, 129), &[]).is_err(), "gateway = address");
        assert!(check_phone_lease(ip(127, 0, 0, 2), 8, ip(127, 0, 0, 1), &[]).is_err(), "loopback");
        assert!(check_phone_lease(ip(10, 0, 0, 5), 1, ip(10, 0, 0, 1), &[]).is_err(), "a /1 would swallow half the internet");
        assert!(check_phone_lease(ip(10, 0, 0, 5), 24, ip(10, 0, 1, 1), &[]).is_err(), "gateway off the subnet");
        assert!(check_phone_lease(ip(224, 0, 0, 5), 24, ip(224, 0, 0, 1), &[]).is_err(), "multicast");
        assert!(check_phone_lease(ip(10, 0, 0, 0), 24, ip(10, 0, 0, 1), &[]).is_err(), "network address");
        assert!(check_phone_lease(ip(172, 20, 42, 42), 24, ip(172, 20, 42, 1), &[]).is_err(), "Lanloom's carrier address");
        let dns = [ip(127, 0, 0, 1), ip(0, 0, 0, 0), ip(8, 8, 8, 8), ip(224, 0, 0, 251), ip(1, 1, 1, 1), ip(9, 9, 9, 9), ip(8, 8, 4, 4), ip(4, 2, 2, 2)];
        let kept = check_phone_lease(ip(10, 0, 0, 5), 24, ip(10, 0, 0, 1), &dns).unwrap();
        assert_eq!(kept, vec![ip(8, 8, 8, 8), ip(1, 1, 1, 1), ip(9, 9, 9, 9), ip(8, 8, 4, 4)], "junk dropped, at most four");
    }
}
