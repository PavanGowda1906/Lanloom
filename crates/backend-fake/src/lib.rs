//! In-memory backend: records every call, lets tests script phone-link state and faults.

use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::{Arc, Mutex, MutexGuard};

use platform::*;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Default, Clone)]
pub struct FakeKnobs {
    pub firewall_hooks_missing: bool,
    pub firewall_intact: bool,
    /// Loading the rules fails (the old ones stay in place and look intact).
    pub fail_apply_firewall: bool,
    /// TetherSource was deleted (ensure_carrier creates it again).
    pub carrier_deleted: bool,
    pub vpn_active: bool,
    pub lan_faults: Vec<LanFault>,
    pub carrier_recreated: bool,
    pub fail_open_phone_link: bool,
    /// Internet Sharing off: no bridge100 → attach_wired fails.
    pub no_bridge: bool,
    /// With `no_bridge`: Internet Sharing is switched on but not running (stalled), not switched off.
    pub sharing_stalled: bool,
    /// A StartSharing repair brings the bridge back (clears `no_bridge` / `sharing_stalled`).
    pub sharing_starts_on_kick: bool,
    /// Internet Sharing shares from some other service than TetherSource (ensure_carrier re-points it).
    pub sharing_not_primary: bool,
    /// ensure_carrier "succeeds" but TetherSource stays disabled (a fix that does not stick).
    pub carrier_stuck_disabled: bool,
    /// Devices on the LAN bridge.
    pub clients: Vec<platform::LanClient>,
    /// ARP table entries (interface, ip, mac).
    pub arp: Vec<(String, Ipv4Addr, [u8; 6])>,
    /// IPv4 addresses per interface.
    pub iface_ipv4: std::collections::HashMap<String, Vec<(Ipv4Addr, u8)>>,
    /// Sharing bridges (None = "bridge100" 192.168.2.1/24 unless no_bridge).
    pub lan_bridges: Option<Vec<(String, Ipv4Addr, u8)>>,
    /// The Mac's Wi-Fi as a client (it joined a network).
    pub wifi: Option<platform::WifiUplink>,
    /// Wired ports with a router behind them.
    pub ethernet: Vec<platform::EthernetUplink>,
    /// The Mac's wired ports, for the settings.
    pub ethernet_ports: Vec<platform::EthernetPort>,
    /// Bridges of virtual machines.
    pub foreign_bridges: Vec<String>,
    /// Ports Internet Sharing can share to (None = Wi-Fi en0 + wired en11, Wi-Fi selected).
    pub sharing_ports: Option<Vec<platform::SharingPort>>,
    /// Internet Sharing does not come up after a change of its ports.
    pub sharing_never_back: bool,
    /// The AirDrop radio: None = no such radio; Some(up).
    pub airdrop: Option<bool>,
    /// pause_airdrop fails (the radio stays as it is).
    pub fail_pause_airdrop: bool,
    /// Phones on USB (None = one tethering phone "FAKEPHONE1").
    pub usb_phones: Option<Vec<platform::UsbPhone>>,
    /// ARP probe answers (None = probing unavailable).
    pub probe_answers: Option<Vec<[u8; 6]>>,
    /// The internet answers through the phone (None = cannot be tried).
    pub internet: Option<bool>,
    /// Interface numbers (name → number; not in it: no such interface).
    pub if_index: std::collections::HashMap<String, u32>,
    /// Interface byte counters (name → (in, out)).
    pub counters: std::collections::HashMap<String, (u64, u64)>,
    /// Internet Sharing hotspot settings (None = not available).
    pub hotspot: Option<platform::HotspotSettings>,
}

/// Random trouble, for simulations: calls that take long, fail, or do their work and report a failure all the same (a
/// command that timed out after it had taken effect).
#[derive(Debug, Default, Clone)]
pub struct Trouble {
    pub seed: u64,
    /// Of 1000 calls, so many fail.
    pub fail_per_mille: u64,
    /// A call takes up to this long.
    pub slow_ms: u64,
    /// Every call whose name starts like this fails: before its work (false) or after it (true).
    pub always: Option<(&'static str, bool)>,
}

impl Trouble {
    fn next(&mut self, below: u64) -> u64 {
        // splitmix64
        self.seed = self.seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % below.max(1)
    }
}

/// A call that did its work and may still have to report a failure.
struct Entered(Option<BackendError>);
impl Entered {
    fn done(self) -> Result<()> {
        self.0.map_or(Ok(()), Err)
    }
}

#[derive(Debug, Default)]
pub struct FakeState {
    pub trouble: Trouble,
    pub calls: Vec<String>,
    pub knobs: FakeKnobs,
    pub uplinks: Vec<UplinkSpec>,
    pub firewall: Option<FirewallPlan>,
    /// The number of the interface the hotspot's traffic goes out of, when the rules were loaded.
    pub firewall_index: Option<u32>,
    pub carrier_enabled: bool,
    pub forwarding: bool,
    /// The wired port taken into the hotspot's network.
    pub wired: bool,
    /// The ports joined to the hotspot's network, and the bridge they were joined to.
    pub bridged: Vec<(String, String)>,
    pub lid_mode: bool,
    pub awake: Vec<AwakeToken>,
    pub phone_open: bool,
    pub next_token: u64,
}

#[derive(Clone)]
pub struct FakeBackend {
    pub state: Arc<Mutex<FakeState>>,
    phone_tx: Arc<watch::Sender<PhoneLinkState>>,
}

pub struct FakeLink {
    rx: watch::Receiver<PhoneLinkState>,
}

impl PhoneLinkHandle for FakeLink {
    fn ifname(&self) -> &str {
        "feth0"
    }
    fn state(&self) -> watch::Receiver<PhoneLinkState> {
        self.rx.clone()
    }
    fn transferable_fds(&self) -> std::io::Result<Vec<PlatformFd>> {
        Ok(Vec::new())
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBackend {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(PhoneLinkState::Absent);
        let st = FakeState { knobs: FakeKnobs { firewall_intact: true, ..Default::default() }, ..Default::default() };
        Self { state: Arc::new(Mutex::new(st)), phone_tx: Arc::new(tx) }
    }

    pub fn lock(&self) -> MutexGuard<'_, FakeState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    pub fn set_phone(&self, s: PhoneLinkState) {
        self.phone_tx.send_replace(s);
    }

    pub fn phone_state(&self) -> watch::Receiver<PhoneLinkState> {
        self.phone_tx.subscribe()
    }

    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    fn rec(&self, c: impl Into<String>) {
        self.lock().calls.push(c.into());
    }

    fn roll(&self, call: &str) -> Result<Entered> {
        let t = &mut self.lock().trouble;
        if let Some((name, late)) = t.always
            && call.starts_with(name)
        {
            let e = BackendError::Other(format!("simulated failure of {call}"));
            return if late { Ok(Entered(Some(e))) } else { Err(e) };
        }
        if t.fail_per_mille == 0 || t.next(1000) >= t.fail_per_mille {
            return Ok(Entered(None));
        }
        let e = BackendError::Other(format!("simulated failure of {call}"));
        if t.next(3) == 0 { Ok(Entered(Some(e))) } else { Err(e) }
    }

    /// Record a call; with `Trouble`, take a while and maybe fail (before or after the work).
    async fn enter(&self, call: impl Into<String>) -> Result<Entered> {
        let call = call.into();
        self.rec(call.clone());
        let ms = {
            let t = &mut self.lock().trouble;
            if t.slow_ms == 0 { 0 } else { t.next(t.slow_ms) }
        };
        if ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
        self.roll(&call)
    }

    fn token(&self) -> u64 {
        let mut s = self.lock();
        s.next_token += 1;
        s.next_token
    }

    /// Standard "phone up" fixture matching T0.16.
    pub fn phone_up(addr: Ipv4Addr) -> PhoneLinkState {
        PhoneLinkState::Up {
            ifname: "feth0".into(),
            addr,
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            dns: vec![Ipv4Addr::new(10, 136, 188, 61)],
            readdressed: false,
        }
    }
}

impl PlatformBackend for FakeBackend {
    type PhoneLink = FakeLink;
    type LinkEngine = NoEngine;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            creates_access_point: AccessPointMode::Supervised,
            provides_dhcp: false,
            has_carrier: true,
            lid_closed_mode: true,
            privilege_model: PrivilegeModel::LaunchdDaemon,
            phone_link: PhoneLinkKind::UserspaceDriver,
        }
    }

    fn subscribe(&self) -> mpsc::Receiver<PlatformEvent> {
        let (_tx, rx) = mpsc::channel(1);
        rx
    }

    async fn bind_dns(&self, spec: &DnsSocketSpec) -> Result<BoundDns> {
        self.rec("bind_dns");
        let udp = UdpSocket::bind(spec.bind).map_err(|e| BackendError::os("bind udp", &e))?;
        let tcp = TcpListener::bind(spec.bind).map_err(|e| BackendError::os("bind tcp", &e))?;
        let port = udp.local_addr().map_err(|e| BackendError::os("local_addr", &e))?.port();
        Ok(BoundDns { udp, tcp, port })
    }

    fn bridge_clients(&self, _bridge: &str) -> Option<Vec<platform::LanClient>> {
        Some(self.lock().knobs.clients.clone())
    }

    fn arp_table(&self) -> Vec<(String, Ipv4Addr, [u8; 6])> {
        self.lock().knobs.arp.clone()
    }

    fn interface_ipv4(&self, ifname: &str) -> Vec<(Ipv4Addr, u8)> {
        self.lock().knobs.iface_ipv4.get(ifname).cloned().unwrap_or_default()
    }

    fn lan_bridges(&self) -> Vec<(String, Ipv4Addr, u8)> {
        let k = &self.lock().knobs;
        match &k.lan_bridges {
            Some(v) => v.clone(),
            None if k.no_bridge => Vec::new(),
            None => vec![("bridge100".into(), Ipv4Addr::new(192, 168, 2, 1), 24)],
        }
    }

    fn usb_phones(&self) -> Vec<platform::UsbPhone> {
        self.lock().knobs.usb_phones.clone().unwrap_or_else(|| {
            vec![platform::UsbPhone { serial: "FAKEPHONE1".into(), name: "Fake phone".into(), tethering: true }]
        })
    }

    fn internet_reachable(&self, _ifname: &str, servers: &[Ipv4Addr]) -> Option<bool> {
        assert!(!servers.is_empty());
        self.lock().knobs.internet
    }

    fn probe_lan(&self, _bridge: &str, _src: Ipv4Addr, _targets: &[(Ipv4Addr, [u8; 6])]) -> Option<Vec<[u8; 6]>> {
        self.lock().knobs.probe_answers.clone()
    }

    fn interface_bytes(&self, ifname: &str) -> Option<(u64, u64)> {
        self.lock().knobs.counters.get(ifname).copied()
    }

    async fn hotspot_settings(&self) -> Result<Option<platform::HotspotSettings>> {
        Ok(self.lock().knobs.hotspot.clone())
    }

    async fn set_hotspot_settings(&self, s: &platform::HotspotSettings, password: Option<&str>) -> Result<platform::HotspotApplied> {
        self.rec(format!("set_hotspot({}, ch {}, {}, password: {})", s.ssid, s.channel, s.security, password.is_some()));
        let mut st = self.lock();
        let on = st.knobs.hotspot.as_ref().is_some_and(|h| h.sharing_on);
        st.knobs.hotspot = Some(platform::HotspotSettings { sharing_on: on, ..s.clone() });
        Ok(platform::HotspotApplied { restarted: on, back_up: on })
    }

    async fn ip_forwarding_enabled(&self) -> Result<Option<bool>> {
        Ok(Some(self.lock().forwarding))
    }

    async fn set_ip_forwarding(&self, on: bool) -> Result<()> {
        let entered = self.enter(format!("set_ip_forwarding({on})")).await?;
        self.lock().forwarding = on;
        entered.done()
    }

    async fn open_phone_link(&self, spec: &PhoneLinkSpec) -> Result<FakeLink> {
        self.enter(format!("open_phone_link({})", spec.usb_serial)).await?.done()?;
        if self.lock().knobs.fail_open_phone_link {
            return Err(BackendError::NotFound("phone".into()));
        }
        self.lock().phone_open = true;
        Ok(FakeLink { rx: self.phone_tx.subscribe() })
    }

    async fn close_phone_link(&self, _link: FakeLink) -> Result<()> {
        let entered = self.enter("close_phone_link").await?;
        self.lock().phone_open = false;
        entered.done()
    }

    async fn install_uplink(&self, spec: &UplinkSpec) -> Result<UplinkToken> {
        let entered = self.enter(format!("install_uplink({} via {})", spec.ifname, spec.gateway)).await?;
        let t = self.token();
        // Contract: installing again replaces (macOS re-sets the same dynamic-store keys).
        let mut st = self.lock();
        st.uplinks.retain(|u| u.ifname != spec.ifname);
        st.uplinks.push(spec.clone());
        entered.done().map(|()| UplinkToken(t))
    }

    async fn remove_uplink(&self, _token: UplinkToken) -> Result<()> {
        let entered = self.enter("remove_uplink").await?;
        self.lock().uplinks.clear();
        entered.done()
    }

    async fn vpn_primary_active(&self) -> Result<bool> {
        Ok(self.lock().knobs.vpn_active)
    }

    async fn lan_status(&self, spec: &LanSpec) -> Result<LanStatus> {
        let s = self.lock();
        let up = !s.knobs.no_bridge;
        let mut faults = s.knobs.lan_faults.clone();
        let down = if s.knobs.sharing_stalled { LanFault::SharingStalled { uses_wifi: true } } else { LanFault::SharingOff };
        if !up && !faults.contains(&down) {
            faults.push(down);
        }
        Ok(LanStatus {
            bridge_present: up,
            bridge_addrs: if up { vec![spec.primary_cidr] } else { Vec::new() },
            members: if up {
                let joined = s.bridged.iter().map(|(p, _)| p).filter(|p| !spec.wired_members.iter().any(|m| m.ifname == **p));
                spec.wired_members.iter().map(|m| &m.ifname).chain(joined).cloned().collect()
            } else {
                Vec::new()
            },
            ap_active: up,
            absent_members: Vec::new(),
            clients: s.knobs.clients.clone(),
            upstream_carrier: if s.knobs.carrier_deleted {
                CarrierHealth::Missing
            } else if !s.carrier_enabled {
                CarrierHealth::Disabled
            } else if s.knobs.sharing_not_primary {
                CarrierHealth::NotPrimaryForSharing
            } else {
                CarrierHealth::Ok
            },
            faults,
        })
    }

    async fn repair_lan(&self, _spec: &LanSpec, action: RepairAction) -> Result<()> {
        let entered = self.enter(format!("repair_lan({action:?})")).await?;
        let mut s = self.lock();
        if let RepairAction::ReAddMember(m) = &action {
            s.knobs.lan_faults.retain(|f| f != &LanFault::MemberMissing(m.clone()));
        }
        if action == RepairAction::StartSharing && s.knobs.sharing_starts_on_kick {
            s.knobs.no_bridge = false;
            s.knobs.sharing_stalled = false;
        }
        entered.done()
    }

    async fn ensure_carrier(&self, spec: &CarrierSpec) -> Result<CarrierToken> {
        let entered = self.enter(format!("ensure_carrier({})", spec.service_name)).await?;
        let mut s = self.lock();
        s.carrier_enabled = !s.knobs.carrier_stuck_disabled;
        s.knobs.sharing_not_primary = false;
        s.knobs.carrier_deleted = false;
        let outcome = if s.knobs.carrier_recreated { CarrierOutcome::Recreated } else { CarrierOutcome::Enabled };
        entered.done().map(|()| CarrierToken { service_id: "FAKE-UUID".into(), outcome })
    }

    async fn disable_carrier(&self, spec: &CarrierSpec) -> Result<()> {
        let entered = self.enter(format!("disable_carrier({})", spec.service_name)).await?;
        self.lock().carrier_enabled = false;
        entered.done()
    }

    async fn delete_carrier(&self, _spec: &CarrierSpec) -> Result<()> {
        self.rec("delete_carrier");
        Ok(())
    }

    async fn attach_wired(&self, spec: &LanSpec) -> Result<()> {
        let entered = self.enter("attach_wired").await?;
        if self.lock().knobs.no_bridge {
            return Err(BackendError::NotFound("bridge100 (Internet Sharing not running)".into()));
        }
        let mut s = self.lock();
        s.wired = true;
        for m in &spec.wired_members {
            let joined = (m.ifname.clone(), spec.bridge_ifname.clone());
            if !s.bridged.contains(&joined) {
                s.bridged.push(joined);
            }
        }
        drop(s);
        entered.done()
    }

    async fn restore_wired_standalone(&self, spec: &LanSpec) -> Result<()> {
        let entered = self.enter("restore_wired_standalone").await?;
        let mut s = self.lock();
        s.bridged.retain(|(p, _)| !spec.wired_members.iter().any(|m| m.ifname == *p));
        s.wired = !s.bridged.is_empty();
        drop(s);
        entered.done()
    }

    async fn apply_firewall(&self, plan: &FirewallPlan) -> Result<()> {
        let entered = self.enter("apply_firewall").await?;
        let mut s = self.lock();
        if s.knobs.firewall_hooks_missing {
            return Err(BackendError::FirewallHooksMissing);
        }
        if s.knobs.fail_apply_firewall {
            return Err(BackendError::Other("loading the firewall rules: pfctl → 1: busy".into()));
        }
        s.firewall = Some(plan.clone());
        s.firewall_index = plan.nat.as_ref().and_then(|n| s.knobs.if_index.get(&n.ext_ifname).copied());
        s.knobs.firewall_intact = true;
        entered.done()
    }

    async fn firewall_intact(&self) -> Result<bool> {
        let s = self.lock();
        Ok(s.firewall.is_some() && s.knobs.firewall_intact)
    }

    async fn clear_firewall(&self) -> Result<()> {
        let entered = self.enter("clear_firewall").await?;
        self.lock().firewall = None;
        entered.done()
    }

    async fn restore_stock_firewall(&self) -> Result<()> {
        let entered = self.enter("restore_stock_firewall").await?;
        self.lock().knobs.firewall_hooks_missing = false;
        entered.done()
    }

    fn hold_awake(&self, _reason: &str) -> Result<AwakeToken> {
        self.rec("hold_awake");
        self.roll("hold_awake")?.done()?;
        let t = AwakeToken(self.token());
        self.lock().awake.push(t);
        Ok(t)
    }

    fn release_awake(&self, token: AwakeToken) -> Result<()> {
        self.rec("release_awake");
        self.roll("release_awake")?.done()?;
        self.lock().awake.retain(|t| *t != token);
        Ok(())
    }

    fn ack_sleep(&self, ack: SleepAckToken) -> Result<()> {
        self.rec(format!("ack_sleep({})", ack.0));
        Ok(())
    }

    fn internet_sharing_on(&self) -> Option<bool> {
        let k = &self.lock().knobs;
        Some(!k.no_bridge || k.sharing_stalled)
    }

    fn wifi_uplink(&self) -> Option<platform::WifiUplink> {
        self.lock().knobs.wifi.clone()
    }

    fn ethernet_ports(&self) -> Vec<platform::EthernetPort> {
        self.lock().knobs.ethernet_ports.clone()
    }

    fn ethernet_uplinks(&self) -> Vec<platform::EthernetUplink> {
        self.lock().knobs.ethernet.clone()
    }

    fn interface_index(&self, ifname: &str) -> Option<u32> {
        self.lock().knobs.if_index.get(ifname).copied()
    }
    fn foreign_bridge(&self, name: &str) -> bool {
        self.lock().knobs.foreign_bridges.iter().any(|b| b == name)
    }

    fn sharing_ports(&self) -> Vec<platform::SharingPort> {
        let k = &self.lock().knobs;
        k.sharing_ports.clone().unwrap_or_else(|| {
            let port = |ifname: &str, name: &str, wifi: bool, shared: bool| platform::SharingPort {
                ifname: ifname.into(),
                name: name.into(),
                wifi,
                present: true,
                shared,
            };
            vec![port("en0", "Wi-Fi", true, true), port("en11", "USB 10/100 LAN", false, false)]
        })
    }

    async fn set_internet_sharing(&self, on: bool, ports: &[String]) -> Result<HotspotApplied> {
        let entered = self.enter(format!("set_internet_sharing({on}, {})", ports.join(","))).await?;
        let mut cur = self.sharing_ports();
        let mut s = self.lock();
        for p in &mut cur {
            p.shared = on && ports.contains(&p.ifname);
        }
        s.knobs.sharing_ports = Some(cur);
        let back_up = on && !s.knobs.sharing_never_back;
        s.knobs.no_bridge = !back_up;
        entered.done().map(|()| HotspotApplied { restarted: on, back_up })
    }

    fn airdrop_radio_up(&self) -> Option<bool> {
        self.lock().knobs.airdrop
    }

    async fn pause_airdrop(&self) -> Result<()> {
        self.rec("pause_airdrop");
        let mut s = self.lock();
        if s.knobs.fail_pause_airdrop {
            return Err(BackendError::Other("ifconfig awdl0 down → 1: Operation not permitted".into()));
        }
        if s.knobs.airdrop.is_some() {
            s.knobs.airdrop = Some(false);
        }
        Ok(())
    }

    async fn resume_airdrop(&self) -> Result<()> {
        self.rec("resume_airdrop");
        let mut s = self.lock();
        if s.knobs.airdrop.is_some() {
            s.knobs.airdrop = Some(true);
        }
        Ok(())
    }

    async fn enable_lid_mode(&self, _spec: &LidModeSpec) -> Result<()> {
        let entered = self.enter("enable_lid_mode").await?;
        self.lock().lid_mode = true;
        entered.done()
    }

    async fn disable_lid_mode(&self) -> Result<()> {
        let entered = self.enter("disable_lid_mode").await?;
        self.lock().lid_mode = false;
        entered.done()
    }

    async fn sleep_if_lid_closed(&self) -> Result<bool> {
        self.rec("sleep_if_lid_closed");
        Ok(false)
    }

    async fn recover_from_crash(&self, resume: bool) -> Result<RecoveryReport> {
        let entered = self.enter(if resume { "recover_from_crash(resume)" } else { "recover_from_crash" }).await?;
        let mut s = self.lock();
        (s.lid_mode, s.firewall, s.phone_open, s.forwarding) = (false, None, false, false);
        s.uplinks.clear();
        if !resume {
            s.carrier_enabled = false;
        }
        drop(s);
        entered.done().map(|()| RecoveryReport::default())
    }
}
