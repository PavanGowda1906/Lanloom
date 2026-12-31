//! Level-triggered reconciler (PLAN.md §4): `plan(desired, observed, applied)` → ordered actions + faults + state.
//! Pure; every call re-derives everything, so events may be coalesced or lost without harm.

use std::net::Ipv4Addr;

use platform::{CarrierHealth, LanFault, PhoneLinkState, RepairAction};

use crate::faults::{Fault, RouterState};
use crate::lid::{self, LidDecision, PowerFacts};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Desired {
    /// `enabled && lease_held`.
    pub run: bool,
    pub lid_mode: bool,
    /// Setting: pause the AirDrop / Continuity radio while the Wi-Fi hotspot is on.
    pub pause_airdrop: bool,
    /// Where the internet comes from (phone, the Mac's cable or Wi-Fi, or automatic).
    pub source: crate::config::UplinkSource,
    /// Keep this Mac online through the phone while routing (sharing) is off: phone link and uplink stay, only the
    /// LAN side is undone. False only for a full teardown (broker shutdown, uninstall, setting off).
    pub mac_online: bool,
    /// The phone-link engine runs in the data-plane process (it must run even without DNS).
    pub engine_in_dataplane: bool,
    /// Hold the Mac awake (no idle sleep) while routing: see `lid::keep_awake`.
    pub keep_awake: bool,
    /// Not routing, but `keep_awake` and `lid_mode` count all the same: the power-cut backup is watching.
    pub standby: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub phone: PhoneLinkState,
    pub lan_faults: Vec<LanFault>,
    pub carrier: Option<CarrierHealth>,
    pub sharing_needs_reselect: bool,
    pub firewall_intact: bool,
    /// The loaded rules are not what `applied.firewall` stands for (a load failed, or the DNS port they redirect to
    /// changed): load them again.
    pub firewall_stale: bool,
    pub firewall_hooks_missing: bool,
    pub vpn_active: bool,
    pub power: PowerFacts,
    pub loop_guard_ips: Vec<Ipv4Addr>,
    /// Hotspot clients the user blocked from the internet.
    pub blocked_ips: Vec<Ipv4Addr>,
    /// `Some(wired device IPs)`: LAN devices may not open connections to the Mac, except those. `None`: allowed.
    pub mac_shield: Option<Vec<Ipv4Addr>>,
    /// The LAN side as it is now: bridge interface and the subnets NATed out the phone link.
    pub lan_ifname: String,
    pub lan_cidrs: Vec<(Ipv4Addr, u8)>,
    pub dns_error: Option<String>,
    /// We turned forwarding on, but the live switch reads off (Internet Sharing resets it when it stops/starts).
    pub forwarding_reset: bool,
    /// Actions that failed in the last pass (each retried on the next pass).
    pub action_errors: Vec<String>,
    /// Internet Sharing's Wi-Fi access point is on (the hotspot uses the radio).
    pub ap_active: bool,
    /// The AirDrop / Continuity radio is up (`None` = no such radio).
    pub airdrop_up: Option<bool>,
    /// The Mac's own Wi-Fi connection (it joined a network), a possible internet source.
    pub wifi: Option<platform::WifiUplink>,
    /// Wired ports with a router behind them, possible internet sources.
    pub ethernet: Vec<platform::EthernetUplink>,
}

impl Default for Observed {
    fn default() -> Self {
        Self {
            phone: PhoneLinkState::Absent,
            lan_faults: Vec::new(),
            carrier: None,
            sharing_needs_reselect: false,
            firewall_intact: true,
            firewall_stale: false,
            firewall_hooks_missing: false,
            vpn_active: false,
            power: PowerFacts::default(),
            loop_guard_ips: Vec::new(),
            blocked_ips: Vec::new(),
            mac_shield: Some(Vec::new()),
            lan_ifname: String::new(),
            lan_cidrs: Vec::new(),
            dns_error: None,
            forwarding_reset: false,
            action_errors: Vec::new(),
            ap_active: false,
            airdrop_up: None,
            wifi: None,
            ethernet: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UplinkKey {
    pub ifname: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub phone_dns: Vec<Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallKey {
    /// Where the hotspot's traffic goes out; empty before the first phone or cable (then nothing goes out).
    pub ext_ifname: String,
    /// The upstream's own subnet, blocked for LAN clients (the phone's tether subnet). `None` for Wi-Fi: the
    /// Mac's Wi-Fi network stays reachable from the LAN, as with Internet Sharing.
    pub phone_net: Option<(Ipv4Addr, u8)>,
    pub loop_guard: Vec<Ipv4Addr>,
    pub blocked: Vec<Ipv4Addr>,
    pub mac_shield: Option<Vec<Ipv4Addr>>,
    /// A different bridge or subnet (Sharing restarted elsewhere) rebuilds the rules.
    pub lan_ifname: String,
    pub lan_cidrs: Vec<(Ipv4Addr, u8)>,
    /// Routing off, the Mac online through the phone: only the phone-side guard (nothing on the phone's side may
    /// open a connection to the Mac), no NAT and no LAN rules.
    pub guard_only: bool,
}

/// What was attempted and not successfully undone since. A step that reports a failure may have taken effect all the same
/// (a command that timed out, the third of four that failed): everything here is undone when it is no longer wanted, and
/// again until that works. Left behind it would be a Mac that never sleeps, or a hotspot nobody asked for.
/// The same goes for undoing: from the first attempt on it no longer counts as there (`Applied`), so it is put back when
/// it is wanted again, whether that attempt worked or not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tried {
    pub carrier: bool,
    pub wired: bool,
    pub forwarding: bool,
    pub uplink: bool,
    pub firewall: bool,
    pub awake: bool,
    pub lid_mode: bool,
}

/// What we have actually done (the supervisor updates it after each successful action).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub recovered: bool,
    pub carrier: bool,
    pub wired: bool,
    pub forwarding: bool,
    pub phone_link: bool,
    pub uplink: Option<UplinkKey>,
    pub firewall: Option<FirewallKey>,
    pub dns: bool,
    /// The data-plane process runs (possibly without DNS yet, carrying only the link engine).
    pub dataplane: bool,
    pub awake: bool,
    pub lid_mode: bool,
    /// We hold the AirDrop / Continuity radio down (Stop gives it back).
    pub airdrop_paused: bool,
    pub tried: Tried,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    RecoverFromCrash,
    EnsureCarrier,
    AttachWired,
    SetForwarding(bool),
    OpenPhoneLink,
    StartDns,
    InstallUplink(UplinkKey),
    RemoveUplink,
    ApplyFirewall(FirewallKey),
    ClearFirewall,
    RepairLan(RepairAction),
    HoldAwake,
    ReleaseAwake,
    EnableLid,
    DisableLid,
    PauseAirDrop,
    ResumeAirDrop,
    StopDns,
    ClosePhoneLink,
    RestoreWired,
    DisableCarrier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    pub faults: Vec<Fault>,
    pub state: RouterState,
}

fn network(a: Ipv4Addr, p: u8) -> Ipv4Addr {
    crate::config::network(a, p)
}

/// The phone link → the Mac's uplink (shared by routing and "Mac online only"): which source carries the internet,
/// the phone faults, and the uplink install/remove actions. Returns (phone uplink, holding, use Wi-Fi, Wi-Fi).
/// Where the internet comes from.
struct Source<'a> {
    /// The phone's link, when it is up.
    up: Option<UplinkKey>,
    /// A USB blink: the phone's link comes back in a moment.
    holding: bool,
    /// The Mac's own connection carries it instead: this interface.
    own: Option<&'a str>,
    /// … and that is the Wi-Fi, whose radio the hotspot would need.
    own_is_wifi: bool,
}

/// An address in the hotspot's own networks.
fn in_lan(o: &Observed, a: Ipv4Addr, p: u8) -> bool {
    o.lan_cidrs.iter().any(|(n, lp)| {
        let p = p.min(*lp);
        network(*n, p) == network(a, p)
    })
}

/// The cable that can carry the hotspot's traffic.
fn cable(o: &Observed) -> Option<&str> {
    o.ethernet.iter().find(|e| !e.shared && !in_lan(o, e.addr, e.prefix)).map(|e| e.ifname.as_str())
}

/// Is there anything but the Mac's own Wi-Fi to share? By the same rules as `plan_uplink`, which falls back to the phone
/// when the connection chosen in "Share from" is not there.
pub fn source_there(source: crate::config::UplinkSource, o: &Observed) -> crate::follow::Source {
    use crate::{config::UplinkSource, follow::Source};
    if matches!(source, UplinkSource::Auto | UplinkSource::Ethernet) && cable(o).is_some() {
        return Source::Up;
    }
    match &o.phone {
        PhoneLinkState::Up { addr, prefix, .. } if !in_lan(o, *addr, *prefix) => Source::Up,
        PhoneLinkState::Holding { .. } => Source::Blinking,
        _ => Source::Gone,
    }
}

fn plan_uplink<'a>(
    d: &Desired,
    o: &'a Observed,
    a: &Applied,
    actions: &mut Vec<Action>,
    faults: &mut Vec<Fault>,
) -> Source<'a> {
    use crate::config::UplinkSource;
    let in_lan = |a: Ipv4Addr, p: u8| in_lan(o, a, p);
    let up = match &o.phone {
        // The phone's network must not overlap the hotspot's (its routes would capture hotspot traffic), and its
        // DNS servers must not point into the hotspot (the Mac's own lookups would go to a hotspot device).
        PhoneLinkState::Up { addr, prefix, .. } if in_lan(*addr, *prefix) => {
            faults.push(Fault::BackendError(format!(
                "The phone's network {}/{prefix} overlaps the hotspot's: not used",
                network(*addr, *prefix)
            )));
            None
        }
        PhoneLinkState::Up { ifname, addr, prefix, gateway, dns, .. } => Some(UplinkKey {
            ifname: ifname.clone(),
            addr: *addr,
            prefix: *prefix,
            gateway: *gateway,
            phone_dns: dns.iter().copied().filter(|d| !in_lan(*d, 32)).collect(),
        }),
        _ => None,
    };
    let holding = matches!(o.phone, PhoneLinkState::Holding { .. });
    // ---- internet source: the phone, or the Mac's own connection (never one that overlaps the LAN). The cable before
    // the Wi-Fi: the hotspot needs the Wi-Fi radio.
    let wifi = o.wifi.as_ref().filter(|w| !in_lan(w.addr, w.prefix)).map(|w| w.ifname.as_str());
    let ethernet = cable(o);
    let (own, own_is_wifi) = match d.source {
        UplinkSource::Phone => (None, false),
        UplinkSource::Wifi => (wifi, true),
        UplinkSource::Ethernet => (ethernet, false),
        UplinkSource::Auto if up.is_some() || holding => (None, false),
        UplinkSource::Auto => (ethernet.or(wifi), ethernet.is_none() && wifi.is_some()),
    };
    if own.is_none() {
        match d.source {
            UplinkSource::Wifi => faults.push(Fault::NoWifiUplink),
            UplinkSource::Ethernet => faults.push(Fault::NoEthernetUplink),
            UplinkSource::Phone | UplinkSource::Auto => {}
        }
    }
    match &o.phone {
        // the phone is not needed while the Mac's own connection carries the internet
        PhoneLinkState::Absent | PhoneLinkState::TetheringOff | PhoneLinkState::InUse { .. } if own.is_some() => {}
        PhoneLinkState::Absent => faults.push(Fault::PhoneAbsent),
        PhoneLinkState::TetheringOff => faults.push(Fault::PhoneTetheringOff),
        PhoneLinkState::InUse { by } => faults.push(Fault::PhoneInUse(by.clone())),
        PhoneLinkState::Holding { .. } => faults.push(Fault::PhoneLinkHolding),
        PhoneLinkState::Up { .. } => {}
    }

    let want_uplink = if own.is_some() {
        None // the Mac's own routes stay as they are (hotspot traffic is sent out this interface by the rules' `rtable`)
    } else if o.vpn_active {
        // While another program holds the phone, the "VPN" owning the Mac's route is almost always that program's
        // own tunnel (live 2026-12-12: AndroidTether's utun4): `PhoneInUse` already says what is going on.
        if !matches!(o.phone, PhoneLinkState::InUse { .. }) {
            faults.push(Fault::VpnActive);
        }
        None
    } else if holding {
        a.uplink.clone() // keep whatever we had through a blink
    } else {
        up.clone()
    };
    if a.uplink != want_uplink || (a.uplink.is_none() && a.tried.uplink) {
        if a.uplink.is_some() || a.tried.uplink {
            actions.push(Action::RemoveUplink);
        }
        if let Some(k) = want_uplink {
            actions.push(Action::InstallUplink(k));
        }
    }
    Source { up, holding, own, own_is_wifi }
}

pub fn plan(d: &Desired, o: &Observed, a: &Applied, lid_cutoff: u8) -> Plan {
    let mut actions = Vec::new();
    let mut faults = Vec::new();

    if !a.recovered {
        return Plan { actions: vec![Action::RecoverFromCrash], faults, state: RouterState::Starting };
    }

    // ---- lid mode is independent of routing (it reverts on quit through `run == false` below)
    let lid_requested = (d.run || d.standby) && d.lid_mode;
    let lid_active = a.lid_mode || (a.tried.lid_mode && !lid_requested);
    match lid::evaluate(lid_requested, lid_active, o.power, lid_cutoff) {
        LidDecision::Enable => actions.push(Action::EnableLid),
        LidDecision::Disable => actions.push(Action::DisableLid),
        LidDecision::Revert(f) => {
            if a.lid_mode || a.tried.lid_mode {
                actions.push(Action::DisableLid);
            }
            faults.push(f);
        }
        LidDecision::Keep => {}
    }

    // ---- AirDrop radio: paused only while routing runs and the hotspot's access point is on; given back otherwise
    // (stop included). Found up again while paused (airportd brought it back): pause again.
    let want_pause = d.run && d.pause_airdrop && o.ap_active && o.airdrop_up.is_some();
    if want_pause {
        if !a.airdrop_paused || o.airdrop_up == Some(true) {
            actions.push(Action::PauseAirDrop);
        }
    } else if a.airdrop_paused {
        actions.push(Action::ResumeAirDrop);
    }

    if !d.run {
        // Stop: reverse order, every step idempotent (§4.4). With `mac_online` only the LAN side goes: the phone
        // link, the engine and the Mac's own uplink stay (the Mac keeps its internet with Routing off).
        let keep = d.mac_online;
        if a.dns || (a.dataplane && !keep) {
            actions.push(Action::StopDns); // with `keep`: DNS only, the engine-only data plane stays
        }
        if (a.uplink.is_some() || a.tried.uplink) && !keep {
            actions.push(Action::RemoveUplink);
        }
        if (a.firewall.is_some() || a.tried.firewall) && !keep {
            actions.push(Action::ClearFirewall);
        }
        if a.phone_link && !keep {
            actions.push(Action::ClosePhoneLink);
        }
        if a.forwarding || a.tried.forwarding {
            actions.push(Action::SetForwarding(false));
        }
        let awake = d.standby && d.keep_awake;
        if awake && !a.awake {
            actions.push(Action::HoldAwake);
        } else if !awake && (a.awake || a.tried.awake) {
            actions.push(Action::ReleaseAwake);
        }
        if a.wired || a.tried.wired {
            actions.push(Action::RestoreWired);
        }
        if a.carrier || a.tried.carrier {
            actions.push(Action::DisableCarrier);
        }
        // Sleep, lid mode and the AirDrop radio are not routing: they alone do not make the state "stopping".
        let busy = actions.iter().any(|x| {
            !matches!(
                x,
                Action::EnableLid | Action::DisableLid | Action::HoldAwake | Action::ReleaseAwake | Action::ResumeAirDrop
            )
        });
        if keep {
            // ---- this Mac online through the phone (no sharing)
            if !a.phone_link {
                actions.push(Action::OpenPhoneLink);
            }
            if d.engine_in_dataplane && !a.dataplane && !a.dns && a.phone_link {
                actions.push(Action::StartDns); // engine only: no DNS while not sharing
            }
            let Source { up, own, .. } = plan_uplink(d, o, a, &mut actions, &mut faults);
            // The phone link stays the Mac's uplink: keep its guard (no connections in from the phone's side),
            // without NAT or LAN rules. Kept through a blink like the uplink.
            let want_fw = if own.is_some() {
                None
            } else {
                // (stopped during a blink: the rules loaded now are routing's, the guard replaces them)
                // Not named after our uplink: under a VPN there is none, and the guard is needed all the same.
                let ifname = match &o.phone {
                    PhoneLinkState::Holding { ifname, .. } if a.uplink.is_some() || a.firewall.is_some() => Some(ifname),
                    _ => up.as_ref().map(|u| &u.ifname),
                };
                ifname.map(|ifname| FirewallKey {
                    ext_ifname: ifname.clone(),
                    phone_net: None,
                    loop_guard: vec![],
                    blocked: vec![],
                    mac_shield: None,
                    lan_ifname: String::new(),
                    lan_cidrs: vec![],
                    guard_only: true,
                })
            };
            match (&want_fw, &a.firewall) {
                (Some(w), cur) if cur.as_ref() != Some(w) || !o.firewall_intact || o.firewall_stale => actions.push(Action::ApplyFirewall(w.clone())),
                (None, cur) if cur.is_some() || a.tried.firewall => actions.push(Action::ClearFirewall),
                _ => {}
            }
            // Only what the user can act on: the phone not being there is normal with Routing off.
            faults.retain(|f| matches!(f, Fault::PhoneInUse(_) | Fault::PhoneTetheringOff | Fault::BackendError(_)));
            for e in &o.action_errors {
                if !faults.iter().any(|f| matches!(f, Fault::BackendError(x) if x == e)) {
                    faults.push(Fault::BackendError(e.clone()));
                }
            }
        }
        let state = if busy { RouterState::Stopping } else { RouterState::Off };
        return Plan { actions, faults, state };
    }

    // ---- Start / converge (§4.4 Start order)
    if !a.carrier {
        actions.push(Action::EnsureCarrier);
    }
    if !a.wired {
        actions.push(Action::AttachWired);
    }
    if !a.forwarding || o.forwarding_reset {
        actions.push(Action::SetForwarding(true));
    }
    if !a.phone_link {
        actions.push(Action::OpenPhoneLink);
    }
    if !a.dns {
        actions.push(Action::StartDns);
    }
    if d.keep_awake && !a.awake {
        actions.push(Action::HoldAwake);
    } else if !d.keep_awake && (a.awake || a.tried.awake) {
        actions.push(Action::ReleaseAwake); // nobody uses the hotspot on battery: the Mac may sleep
    }

    // ---- phone link → uplink + NAT
    let Source { up, holding, own, own_is_wifi } = plan_uplink(d, o, a, &mut actions, &mut faults);

    // ---- firewall (NAT follows the link; kept through blinks and absence). What concerns the hotspot's own devices is
    // there and up to date with or without a source: they are kept off the Mac also while there is no internet, and the
    // bridge may get another name meanwhile and a virtual machine the old one.
    let (ext_ifname, phone_net) = match (own, &up, &a.firewall) {
        (Some(ifname), ..) => (ifname.to_owned(), None),
        (None, Some(u), _) => (u.ifname.clone(), Some((network(u.addr, u.prefix), u.prefix))),
        (None, None, Some(f)) if !f.guard_only => (f.ext_ifname.clone(), f.phone_net),
        // switched on during a blink of the phone link: it goes out there again when the phone is back
        _ => match a.uplink.as_ref().filter(|_| holding) {
            Some(u) => (u.ifname.clone(), Some((network(u.addr, u.prefix), u.prefix))),
            None => (String::new(), None),
        },
    };
    let fw = match &a.firewall {
        // … under a VPN there is no uplink to tell the phone's network: the guard on its side stays until the blink ends
        Some(guard) if guard.guard_only && holding && ext_ifname.is_empty() => guard.clone(),
        _ => FirewallKey {
            ext_ifname,
            phone_net,
            loop_guard: o.loop_guard_ips.clone(),
            blocked: o.blocked_ips.clone(),
            mac_shield: o.mac_shield.clone(),
            lan_ifname: o.lan_ifname.clone(),
            lan_cidrs: o.lan_cidrs.clone(),
            guard_only: false,
        },
    };
    if o.firewall_hooks_missing {
        faults.push(Fault::FirewallHooksMissing);
    } else if a.firewall.as_ref() != Some(&fw) || o.firewall_stale {
        actions.push(Action::ApplyFirewall(fw));
    } else if !o.firewall_intact {
        faults.push(Fault::FirewallTampered);
        actions.push(Action::ApplyFirewall(fw));
    }

    // ---- LAN health (only meaningful once the carrier is up)
    if a.carrier {
        match o.carrier {
            Some(CarrierHealth::Missing | CarrierHealth::Disabled | CarrierHealth::WrongAddress) => {
                // Something (wake, System Settings, an old script) turned TetherSource off, readdressed or deleted it
                // while running: re-assert it (create/enable/setmanual only; we never delete it).
                faults.push(Fault::CarrierMissing);
                actions.push(Action::EnsureCarrier);
            }
            Some(CarrierHealth::NotPrimaryForSharing) => {
                // Internet Sharing shares from some other service (picked in System Settings, a phone's own
                // interface macOS created, or a TetherSource recreated under a new id): point it back at ours.
                faults.push(Fault::SharingNeedsReselect);
                actions.push(Action::EnsureCarrier);
            }
            _ => {}
        }
        if o.sharing_needs_reselect && !faults.contains(&Fault::SharingNeedsReselect) {
            faults.push(Fault::SharingNeedsReselect);
        }
        for f in &o.lan_faults {
            match f {
                LanFault::MemberMissing(m) => {
                    faults.push(Fault::MemberMissing(m.clone()));
                    actions.push(Action::RepairLan(RepairAction::ReAddMember(m.clone())));
                }
                LanFault::AliasMissing => {
                    faults.push(Fault::AliasMissing);
                    actions.push(Action::RepairLan(RepairAction::RestoreAlias));
                }
                LanFault::SharingOff => faults.push(Fault::SharingOff),
                LanFault::SharingStalled { uses_wifi } => {
                    if *uses_wifi && (own_is_wifi || d.source == crate::config::UplinkSource::Wifi) {
                        // The hotspot would take the Wi-Fi the Mac's own internet comes over: leave it down.
                        faults.push(Fault::SharingPausedForWifi);
                    } else {
                        // Switched on but not running: restart it (the supervisor spaces the attempts).
                        faults.push(Fault::SharingStarting);
                        actions.push(Action::RepairLan(RepairAction::StartSharing));
                    }
                }
                LanFault::SharingNoPorts => faults.push(Fault::SharingNoPorts),
                LanFault::DnsPortBusy(pid) => faults.push(Fault::DnsPortBusy(*pid)),
            }
        }
    }
    if let Some(e) = &o.dns_error {
        faults.push(Fault::BackendError(format!("dns: {e}")));
    }
    for e in &o.action_errors {
        if !faults.iter().any(|f| matches!(f, Fault::BackendError(x) if x == e)) {
            faults.push(Fault::BackendError(e.clone()));
        }
    }

    // With Internet Sharing off there is no bridge100 and no 192.168.2.1: the wired-attach and DNS-bind failures are
    // consequences, not separate problems. Show the one actionable fault.
    let lan_down = |f: &Fault| {
        matches!(f, Fault::SharingOff | Fault::SharingStarting | Fault::SharingNoPorts | Fault::SharingPausedForWifi)
    };
    if faults.iter().any(lan_down) {
        faults.retain(|f| {
            !matches!(f, Fault::BackendError(e)
                if e.starts_with("attach wired:") || e.starts_with("start dns:") || e.starts_with("dns: bind"))
        });
    }
    let blocking = faults.iter().any(|f| !f.is_informational());
    // Steps that cannot succeed by choice are not "starting": the LAN ones while Internet Sharing is off, the
    // phone link while the Mac's own connection carries the internet.
    let sharing_off = faults.iter().any(lan_down);
    let starting = actions.iter().any(|x| match x {
        Action::EnsureCarrier => true,
        Action::AttachWired | Action::StartDns => !sharing_off,
        Action::OpenPhoneLink => own.is_none(),
        _ => false,
    });
    let state = if blocking {
        RouterState::Degraded(faults.clone())
    } else if starting || (a.uplink.is_none() && !o.vpn_active && !holding && own.is_none()) {
        RouterState::Starting
    } else {
        RouterState::Running
    };
    Plan { actions, faults, state }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(addr: [u8; 4]) -> PhoneLinkState {
        PhoneLinkState::Up {
            ifname: "feth0".into(),
            addr: Ipv4Addr::from(addr),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            dns: vec![Ipv4Addr::new(10, 136, 188, 61)],
            readdressed: false,
        }
    }

    fn started() -> Applied {
        Applied {
            recovered: true,
            carrier: true,
            wired: true,
            forwarding: true,
            phone_link: true,
            dns: true,
            awake: true,
            ..Default::default()
        }
    }

    #[test]
    fn recovery_comes_first() {
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &Observed::default(), &Applied::default(), 20);
        assert_eq!(p.actions, vec![Action::RecoverFromCrash]);
    }

    #[test]
    fn start_order_then_uplink_and_nat() {
        let a = Applied { recovered: true, ..Default::default() };
        let o = Observed { phone: up([10, 136, 188, 1]), ..Default::default() };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &a, 20);
        let kinds: Vec<_> = p.actions.iter().map(std::mem::discriminant).collect();
        let order = [
            Action::EnsureCarrier,
            Action::AttachWired,
            Action::SetForwarding(true),
            Action::OpenPhoneLink,
            Action::StartDns,
            Action::HoldAwake,
        ];
        for (i, want) in order.iter().enumerate() {
            assert_eq!(kinds[i], std::mem::discriminant(want));
        }
        assert!(p.actions.iter().any(|x| matches!(x, Action::InstallUplink(k) if k.ifname == "feth0")));
        assert!(p.actions.iter().any(
            |x| matches!(x, Action::ApplyFirewall(f) if f.phone_net == Some((Ipv4Addr::new(10, 136, 188, 0), 24)))
        ));
    }

    #[test]
    fn running_when_converged() {
        let o = Observed { phone: up([10, 136, 188, 1]), ..Default::default() };
        let first = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &started(), 20);
        let mut a = started();
        for x in first.actions {
            match x {
                Action::InstallUplink(k) => a.uplink = Some(k),
                Action::ApplyFirewall(f) => a.firewall = Some(f),
                _ => {}
            }
        }
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &a, 20);
        assert!(p.actions.is_empty(), "{:?}", p.actions);
        assert_eq!(p.state, RouterState::Running);
    }

    #[test]
    fn blink_keeps_uplink_absence_removes_it() {
        let o_up = Observed { phone: up([10, 136, 188, 1]), ..Default::default() };
        let mut a = started();
        if let PhoneLinkState::Up { .. } = o_up.phone {
            for x in plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o_up, &a.clone(), 20).actions {
                if let Action::InstallUplink(k) = x {
                    a.uplink = Some(k);
                }
            }
        }
        let holding =
            Observed { phone: PhoneLinkState::Holding { ifname: "feth0".into(), since_unix_ms: 1 }, ..Default::default() };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &holding, &a, 20);
        assert!(!p.actions.contains(&Action::RemoveUplink));
        assert_eq!(p.faults, vec![Fault::PhoneLinkHolding]);
        assert_eq!(p.state, RouterState::Running, "holding is informational");
        let gone = Observed { phone: PhoneLinkState::TetheringOff, ..Default::default() };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &gone, &a, 20);
        assert!(p.actions.contains(&Action::RemoveUplink));
        assert_eq!(p.state, RouterState::Degraded(vec![Fault::PhoneTetheringOff]));
    }

    #[test]
    fn readdressed_link_repoints_uplink_and_nat() {
        let mut a = started();
        a.uplink = Some(UplinkKey {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(10, 136, 188, 1),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            phone_dns: vec![Ipv4Addr::new(10, 136, 188, 61)],
        });
        let o = Observed {
            phone: PhoneLinkState::Up {
                ifname: "feth0".into(),
                addr: Ipv4Addr::new(10, 47, 3, 9),
                prefix: 24,
                gateway: Ipv4Addr::new(10, 47, 3, 1),
                dns: vec![],
                readdressed: true,
            },
            ..Default::default()
        };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &a, 20);
        assert_eq!(p.actions[0], Action::RemoveUplink);
        assert!(matches!(&p.actions[1], Action::InstallUplink(k) if k.gateway == Ipv4Addr::new(10, 47, 3, 1)));
        assert!(matches!(&p.actions[2], Action::ApplyFirewall(f) if f.phone_net.is_some_and(|n| n.0 == Ipv4Addr::new(10, 47, 3, 0))));
    }

    #[test]
    fn vpn_makes_uplink_yield() {
        let mut a = started();
        a.uplink = Some(UplinkKey {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(10, 136, 188, 1),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            phone_dns: vec![],
        });
        let o = Observed { phone: up([10, 136, 188, 1]), vpn_active: true, ..Default::default() };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &a, 20);
        assert!(p.actions.contains(&Action::RemoveUplink));
        assert!(!p.actions.iter().any(|x| matches!(x, Action::InstallUplink(_))));
        assert_eq!(p.faults, vec![Fault::VpnActive]);
    }

    #[test]
    fn phone_held_by_another_app_is_named_and_its_tunnel_is_not_called_a_vpn() {
        use crate::config::UplinkSource;
        // live 2026-12-12: AndroidTether held the phone and made its own utun the Mac's primary route
        let by = "AndroidTether (pid 526)".to_string();
        let o = Observed { phone: PhoneLinkState::InUse { by: by.clone() }, vpn_active: true, ..Default::default() };
        let d = Desired { run: true, source: UplinkSource::Phone, ..Default::default() };
        let p = plan(&d, &o, &started(), 20);
        assert_eq!(p.faults, vec![Fault::PhoneInUse(by)]);
        assert!(matches!(p.state, RouterState::Degraded(_)));
        assert!(!p.actions.iter().any(|x| matches!(x, Action::InstallUplink(_))) && fw_ext(&p).is_none());
        // a real VPN while our link is up is still reported
        let vpn = Observed { phone: up([10, 136, 188, 1]), vpn_active: true, ..Default::default() };
        assert!(plan(&d, &vpn, &started(), 20).faults.contains(&Fault::VpnActive));
        // automatic source: like an absent phone, the Mac's own Wi-Fi may carry the LAN meanwhile
        let auto = Desired { source: UplinkSource::Auto, ..d };
        let o = Observed { wifi: wifi([172, 19, 47, 198]), vpn_active: false, ..o };
        let p = plan(&auto, &o, &started(), 20);
        assert_eq!(fw_ext(&p).as_deref(), Some("en0"));
        assert!(p.faults.is_empty(), "{:?}", p.faults);
    }

    #[test]
    fn hooks_missing_blocks_firewall_but_not_uplink() {
        let o = Observed { phone: up([10, 136, 188, 1]), firewall_hooks_missing: true, ..Default::default() };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &started(), 20);
        assert!(p.actions.iter().any(|x| matches!(x, Action::InstallUplink(_))), "Mac still gets online");
        assert!(!p.actions.iter().any(|x| matches!(x, Action::ApplyFirewall(_))));
        assert!(p.faults.contains(&Fault::FirewallHooksMissing));
    }

    #[test]
    fn tampered_firewall_is_reapplied() {
        let mut a = started();
        let fw = FirewallKey {
            ext_ifname: "feth0".into(),
            phone_net: Some((Ipv4Addr::new(10, 136, 188, 0), 24)),
            loop_guard: vec![],
            blocked: vec![],
            mac_shield: Some(vec![]),
            lan_ifname: String::new(),
            lan_cidrs: vec![],
            guard_only: false,
        };
        a.firewall = Some(fw.clone());
        a.uplink = Some(UplinkKey {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(10, 136, 188, 1),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            phone_dns: vec![Ipv4Addr::new(10, 136, 188, 61)],
        });
        let o = Observed { phone: up([10, 136, 188, 1]), firewall_intact: false, ..Default::default() };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &a, 20);
        assert_eq!(p.actions, vec![Action::ApplyFirewall(fw)]);
        assert!(p.faults.contains(&Fault::FirewallTampered));
    }

    #[test]
    fn lan_faults_trigger_repairs() {
        let o = Observed {
            phone: up([10, 136, 188, 1]),
            lan_faults: vec![LanFault::MemberMissing("en11".into()), LanFault::SharingOff],
            ..Default::default()
        };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &started(), 20);
        assert!(p.actions.contains(&Action::RepairLan(RepairAction::ReAddMember("en11".into()))));
        assert!(p.faults.contains(&Fault::SharingOff));
    }

    #[test]
    fn stalled_sharing_is_restarted_and_off_is_left_alone() {
        let d = Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() };
        let stalled = Observed {
            phone: up([10, 136, 188, 1]),
            lan_faults: vec![LanFault::SharingStalled { uses_wifi: true }],
            wifi: Some(platform::WifiUplink { ifname: "en0".into(), addr: Ipv4Addr::new(192, 168, 1, 5), prefix: 24 }),
            ..Default::default()
        };
        let p = plan(&d, &stalled, &started(), 20);
        assert!(p.actions.contains(&Action::RepairLan(RepairAction::StartSharing)), "{:?}", p.actions);
        assert!(p.faults.contains(&Fault::SharingStarting));
        assert!(!matches!(p.state, RouterState::Degraded(_)), "{:?}", p.state);

        // the phone is gone and the Mac's internet now comes over its Wi-Fi: a Wi-Fi hotspot would cut it
        let wifi_src = Observed { phone: PhoneLinkState::Absent, ..stalled.clone() };
        let auto = Desired { source: crate::config::UplinkSource::Auto, ..d.clone() };
        let p = plan(&auto, &wifi_src, &started(), 20);
        assert!(!p.actions.iter().any(|a| matches!(a, Action::RepairLan(RepairAction::StartSharing))), "{:?}", p.actions);
        assert!(p.faults.contains(&Fault::SharingPausedForWifi), "said so, not 'starting' forever: {:?}", p.faults);
        // ... but a wired-only share is restarted all the same
        let wired = Observed { lan_faults: vec![LanFault::SharingStalled { uses_wifi: false }], ..wifi_src.clone() };
        let p = plan(&auto, &wired, &started(), 20);
        assert!(p.actions.contains(&Action::RepairLan(RepairAction::StartSharing)), "{:?}", p.actions);

        // switched off by the user: a choice, never restarted
        let off = Observed { phone: up([10, 136, 188, 1]), lan_faults: vec![LanFault::SharingOff], ..Default::default() };
        let p = plan(&d, &off, &started(), 20);
        assert!(!p.actions.iter().any(|a| matches!(a, Action::RepairLan(RepairAction::StartSharing))));

        // on, but its only port is unplugged: nothing to restart
        let none = Observed { phone: up([10, 136, 188, 1]), lan_faults: vec![LanFault::SharingNoPorts], ..Default::default() };
        let p = plan(&d, &none, &started(), 20);
        assert!(!p.actions.iter().any(|a| matches!(a, Action::RepairLan(RepairAction::StartSharing))));
        assert!(p.faults.contains(&Fault::SharingNoPorts));
    }

    #[test]
    fn wrong_sharing_upstream_is_repointed() {
        let o = Observed {
            phone: up([10, 136, 188, 1]),
            carrier: Some(CarrierHealth::NotPrimaryForSharing),
            ..Default::default()
        };
        let p = plan(&Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() }, &o, &started(), 20);
        assert!(p.actions.contains(&Action::EnsureCarrier), "{:?}", p.actions);
        assert!(p.faults.contains(&Fault::SharingNeedsReselect));
        assert!(!p.faults.contains(&Fault::CarrierMissing));
    }

    #[test]
    fn routing_off_keeps_the_mac_online_through_the_phone() {
        let mut a = started();
        a.uplink = Some(UplinkKey {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(10, 136, 188, 1),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            phone_dns: vec![Ipv4Addr::new(10, 136, 188, 61)],
        });
        a.firewall = Some(FirewallKey {
            ext_ifname: "feth0".into(),
            phone_net: None,
            loop_guard: vec![],
            blocked: vec![],
            mac_shield: None,
            lan_ifname: String::new(),
            lan_cidrs: vec![],
            guard_only: false,
        });
        a.dataplane = true;
        let o = Observed { phone: up([10, 136, 188, 1]), ..Default::default() };
        let d = Desired { run: false, mac_online: true, engine_in_dataplane: true, ..Default::default() };
        let p = plan(&d, &o, &a, 20);
        // the sharing side goes …
        for x in [Action::StopDns, Action::SetForwarding(false), Action::ReleaseAwake, Action::DisableCarrier] {
            assert!(p.actions.contains(&x), "{x:?} missing: {:?}", p.actions);
        }
        // the NAT/LAN rules give way to the phone-side guard alone (never no firewall on the phone link)
        assert!(!p.actions.contains(&Action::ClearFirewall), "{:?}", p.actions);
        let guard = p.actions.iter().find_map(|x| match x {
            Action::ApplyFirewall(k) => Some(k.clone()),
            _ => None,
        });
        assert!(guard.as_ref().is_some_and(|k| k.guard_only && k.ext_ifname == "feth0" && k.lan_cidrs.is_empty()), "{guard:?}");
        // … the phone link and the Mac's own uplink stay
        assert!(!p.actions.contains(&Action::RemoveUplink) && !p.actions.contains(&Action::ClosePhoneLink), "{:?}", p.actions);
        assert_eq!(p.state, RouterState::Stopping);
        // converged: nothing left to do, the uplink kept, the engine-only data plane kept
        let mut done = a.clone();
        (done.dns, done.firewall, done.forwarding, done.awake, done.carrier, done.wired) = (false, guard, false, false, false, false);
        let p = plan(&d, &o, &done, 20);
        assert!(p.actions.is_empty(), "{:?}", p.actions);
        assert_eq!(p.state, RouterState::Off);
        // not plugged in at start: the link is opened, then the engine-only data plane started
        let fresh = Applied { recovered: true, ..Default::default() };
        let p = plan(&d, &Observed { phone: PhoneLinkState::Absent, ..Default::default() }, &fresh, 20);
        assert_eq!(p.actions, vec![Action::OpenPhoneLink], "{:?}", p.actions);
        assert!(p.faults.is_empty(), "a missing phone is no fault with Routing off: {:?}", p.faults);
        // without the setting (or at shutdown): everything goes
        let all = Desired { mac_online: false, ..d };
        let p = plan(&all, &o, &a, 20);
        assert!(p.actions.contains(&Action::RemoveUplink) && p.actions.contains(&Action::ClosePhoneLink));
        assert!(p.actions.contains(&Action::ClearFirewall));
        // the phone gone with Routing off: no uplink, so no guard either
        let p = plan(&d, &Observed { phone: PhoneLinkState::Absent, ..Default::default() }, &done, 20);
        assert!(p.actions.contains(&Action::ClearFirewall) && p.actions.contains(&Action::RemoveUplink), "{:?}", p.actions);
    }

    #[test]
    fn a_phone_network_overlapping_the_hotspot_or_pointing_dns_into_it_is_refused() {
        let d = Desired { run: true, lid_mode: false, keep_awake: true, ..Default::default() };
        let lan = vec![(Ipv4Addr::new(192, 168, 2, 1), 24)];
        let hostile = PhoneLinkState::Up {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(192, 168, 2, 77),
            prefix: 24,
            gateway: Ipv4Addr::new(192, 168, 2, 1),
            dns: vec![],
            readdressed: false,
        };
        let p = plan(&d, &Observed { phone: hostile, lan_cidrs: lan.clone(), ..Default::default() }, &started(), 20);
        assert!(!p.actions.iter().any(|a| matches!(a, Action::InstallUplink(_))), "{:?}", p.actions);
        assert!(p.faults.iter().any(|f| matches!(f, Fault::BackendError(e) if e.contains("overlaps the hotspot"))));
        // a wider phone prefix that contains the hotspot's subnet is an overlap too
        let wide = PhoneLinkState::Up {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(192, 168, 9, 5),
            prefix: 16,
            gateway: Ipv4Addr::new(192, 168, 9, 1),
            dns: vec![],
            readdressed: false,
        };
        let p = plan(&d, &Observed { phone: wide, lan_cidrs: lan.clone(), ..Default::default() }, &started(), 20);
        assert!(!p.actions.iter().any(|a| matches!(a, Action::InstallUplink(_))));
        // DNS pointing at a hotspot device is dropped, the rest kept
        let dns = PhoneLinkState::Up {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(10, 136, 188, 1),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            dns: vec![Ipv4Addr::new(192, 168, 2, 50), Ipv4Addr::new(10, 136, 188, 61)],
            readdressed: false,
        };
        let p = plan(&d, &Observed { phone: dns, lan_cidrs: lan, ..Default::default() }, &started(), 20);
        let k = p.actions.iter().find_map(|a| match a {
            Action::InstallUplink(k) => Some(k.clone()),
            _ => None,
        });
        assert_eq!(k.map(|k| k.phone_dns), Some(vec![Ipv4Addr::new(10, 136, 188, 61)]));
    }

    #[test]
    fn the_awake_hold_follows_the_policy() {
        let o = Observed { phone: up([10, 136, 188, 1]), ..Default::default() };
        let d = Desired { run: true, keep_awake: false, ..Default::default() };
        assert!(!plan(&d, &o, &Applied { recovered: true, ..Default::default() }, 20).actions.contains(&Action::HoldAwake));
        let mut a = started();
        a.awake = true;
        assert!(plan(&d, &o, &a, 20).actions.contains(&Action::ReleaseAwake), "idle on battery: let the Mac sleep");
        let keep = Desired { keep_awake: true, ..d };
        assert!(!plan(&keep, &o, &a, 20).actions.contains(&Action::ReleaseAwake));
    }

    #[test]
    fn standby_keeps_a_mac_awake_that_shares_nothing() {
        let d = Desired { standby: true, keep_awake: true, lid_mode: true, mac_online: true, ..Default::default() };
        let mut a = Applied { recovered: true, phone_link: true, ..Default::default() };
        let p = plan(&d, &Observed::default(), &a, 20);
        assert!(p.actions.contains(&Action::HoldAwake) && p.actions.contains(&Action::EnableLid), "{:?}", p.actions);
        assert_eq!(p.state, RouterState::Off);
        a.awake = true;
        a.lid_mode = true;
        assert!(plan(&d, &Observed::default(), &a, 20).actions.is_empty(), "converged");
        // over, or too hot / battery low (keep_awake false): the Mac may sleep again
        for d in [Desired { standby: false, ..d.clone() }, Desired { keep_awake: false, lid_mode: false, ..d.clone() }] {
            let p = plan(&d, &Observed::default(), &a, 20);
            assert_eq!(p.actions, vec![Action::DisableLid, Action::ReleaseAwake]);
            assert_eq!(p.state, RouterState::Off);
        }
    }

    #[test]
    fn stop_is_reverse_order_and_lid_reverts() {
        let mut a = started();
        a.lid_mode = true;
        a.uplink = Some(UplinkKey {
            ifname: "feth0".into(),
            addr: Ipv4Addr::new(10, 136, 188, 1),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 136, 188, 61),
            phone_dns: vec![],
        });
        a.firewall = Some(FirewallKey {
            ext_ifname: "feth0".into(),
            phone_net: Some((Ipv4Addr::new(10, 136, 188, 0), 24)),
            loop_guard: vec![],
            blocked: vec![],
            mac_shield: Some(vec![]),
            lan_ifname: String::new(),
            lan_cidrs: vec![],
            guard_only: false,
        });
        let p = plan(&Desired { run: false, lid_mode: true, ..Default::default() }, &Observed::default(), &a, 20);
        assert_eq!(
            p.actions,
            vec![
                Action::DisableLid,
                Action::StopDns,
                Action::RemoveUplink,
                Action::ClearFirewall,
                Action::ClosePhoneLink,
                Action::SetForwarding(false),
                Action::ReleaseAwake,
                Action::RestoreWired,
                Action::DisableCarrier,
            ]
        );
        assert_eq!(p.state, RouterState::Stopping);
        let p = plan(&Desired::default(), &Observed::default(), &Applied { recovered: true, ..Default::default() }, 20);
        assert_eq!(p.state, RouterState::Off);
        assert!(p.actions.is_empty());
    }

    #[test]
    fn lid_battery_cutoff_reverts() {
        let mut a = started();
        a.lid_mode = true;
        let o = Observed {
            phone: up([10, 136, 188, 1]),
            power: PowerFacts { battery_percent: Some(18), on_ac: false, ..PowerFacts::default() },
            ..Default::default()
        };
        let p = plan(&Desired { run: true, lid_mode: true, ..Default::default() }, &o, &a, 20);
        assert!(p.actions.contains(&Action::DisableLid));
        assert!(p.faults.contains(&Fault::BatteryCutoff));
    }

    fn hotspot_on(radio_up: bool) -> Observed {
        Observed { phone: up([10, 136, 188, 36]), ap_active: true, airdrop_up: Some(radio_up), ..Observed::default() }
    }

    #[test]
    fn airdrop_paused_while_the_hotspot_is_on_and_only_if_asked() {
        let d = Desired { run: true, lid_mode: false, pause_airdrop: true, ..Default::default() };
        let a = started();
        assert!(plan(&d, &hotspot_on(true), &a, 20).actions.contains(&Action::PauseAirDrop));
        let off = Desired { pause_airdrop: false, ..d.clone() };
        assert!(!plan(&off, &hotspot_on(true), &a, 20).actions.contains(&Action::PauseAirDrop), "setting off");
        let no_ap = Observed { ap_active: false, ..hotspot_on(true) };
        assert!(!plan(&d, &no_ap, &a, 20).actions.contains(&Action::PauseAirDrop), "wired-only sharing");
        let no_radio = Observed { airdrop_up: None, ..hotspot_on(true) };
        assert!(!plan(&d, &no_radio, &a, 20).actions.contains(&Action::PauseAirDrop), "no such radio");
    }

    #[test]
    fn airdrop_paused_again_when_found_up_and_left_alone_when_down() {
        let d = Desired { run: true, lid_mode: false, pause_airdrop: true, ..Default::default() };
        let a = Applied { airdrop_paused: true, ..started() };
        assert!(plan(&d, &hotspot_on(true), &a, 20).actions.contains(&Action::PauseAirDrop));
        let p = plan(&d, &hotspot_on(false), &a, 20);
        assert!(!p.actions.iter().any(|x| matches!(x, Action::PauseAirDrop | Action::ResumeAirDrop)));
    }

    #[test]
    fn airdrop_given_back_on_stop_sharing_off_or_setting_off() {
        let paused = Applied { airdrop_paused: true, ..started() };
        let d = Desired { run: true, lid_mode: false, pause_airdrop: true, ..Default::default() };
        let stop = Desired { run: false, ..d.clone() };
        assert!(plan(&stop, &hotspot_on(false), &paused, 20).actions.contains(&Action::ResumeAirDrop));
        let ap_off = Observed { ap_active: false, ..hotspot_on(false) };
        assert!(plan(&d, &ap_off, &paused, 20).actions.contains(&Action::ResumeAirDrop));
        let off = Desired { pause_airdrop: false, ..d };
        assert!(plan(&off, &hotspot_on(false), &paused, 20).actions.contains(&Action::ResumeAirDrop));
        // stopped, only the radio left to give back: that alone is not "stopping"
        let only = Applied { recovered: true, airdrop_paused: true, ..Applied::default() };
        let p = plan(&stop, &hotspot_on(false), &only, 20);
        assert_eq!(p.actions, vec![Action::ResumeAirDrop]);
        assert_eq!(p.state, RouterState::Off);
    }

    fn wifi(addr: [u8; 4]) -> Option<platform::WifiUplink> {
        Some(platform::WifiUplink { ifname: "en0".into(), addr: Ipv4Addr::from(addr), prefix: 24 })
    }

    fn fw_ext(p: &Plan) -> Option<String> {
        p.actions.iter().find_map(|a| match a {
            Action::ApplyFirewall(k) => Some(k.ext_ifname.clone()).filter(|e| !e.is_empty()),
            _ => None,
        })
    }

    #[test]
    fn automatic_source_uses_the_phone_then_wifi_when_the_phone_is_gone() {
        use crate::config::UplinkSource;
        let d = Desired { run: true, source: UplinkSource::Auto, ..Default::default() };
        // phone up + Wi-Fi joined: the phone
        let o = Observed { phone: up([10, 136, 188, 36]), wifi: wifi([172, 19, 47, 198]), ..Observed::default() };
        let p = plan(&d, &o, &started(), 20);
        assert_eq!(fw_ext(&p).as_deref(), Some("feth0"));
        assert!(p.actions.iter().any(|a| matches!(a, Action::InstallUplink(_))));
        // phone gone: Wi-Fi carries the LAN, no phone fault, no uplink override, running
        let gone = Observed { phone: PhoneLinkState::Absent, ..o.clone() };
        let p = plan(&d, &gone, &started(), 20);
        assert_eq!(fw_ext(&p).as_deref(), Some("en0"));
        assert!(!p.faults.contains(&Fault::PhoneAbsent), "{:?}", p.faults);
        assert!(!p.actions.iter().any(|a| matches!(a, Action::InstallUplink(_))));
        let applied = Applied {
            firewall: Some(FirewallKey {
                ext_ifname: "en0".into(),
                phone_net: None,
                loop_guard: vec![],
                blocked: vec![],
                mac_shield: Some(vec![]),
                lan_ifname: String::new(),
                lan_cidrs: vec![],
                guard_only: false,
            }),
            ..started()
        };
        assert_eq!(plan(&d, &gone, &applied, 20).state, RouterState::Running);
        // a USB blink: keep the phone (no flapping to Wi-Fi and back)
        let blink = Observed { phone: PhoneLinkState::Holding { ifname: "feth0".into(), since_unix_ms: 1 }, ..o };
        assert_eq!(fw_ext(&plan(&d, &blink, &started(), 20)), None);
    }

    #[test]
    fn forced_sources_and_a_wifi_network_that_overlaps_the_lan() {
        use crate::config::UplinkSource;
        let o = Observed { phone: up([10, 136, 188, 36]), wifi: wifi([172, 19, 47, 198]), ..Observed::default() };
        let wifi_only = Desired { run: true, source: UplinkSource::Wifi, ..Default::default() };
        let p = plan(&wifi_only, &o, &started(), 20);
        assert_eq!(fw_ext(&p).as_deref(), Some("en0"), "Wi-Fi even with the phone up");
        assert!(!p.actions.iter().any(|a| matches!(a, Action::InstallUplink(_))));
        let none = Observed { wifi: None, ..o.clone() };
        assert!(plan(&wifi_only, &none, &started(), 20).faults.contains(&Fault::NoWifiUplink));
        let phone_only = Desired { run: true, source: UplinkSource::Phone, ..Default::default() };
        let gone = Observed { phone: PhoneLinkState::Absent, ..o.clone() };
        let p = plan(&phone_only, &gone, &started(), 20);
        assert!(p.faults.contains(&Fault::PhoneAbsent) && fw_ext(&p).is_none());
        // a Wi-Fi network on the hotspot's own subnet is never used (traffic would loop)
        let overlap = Observed {
            phone: PhoneLinkState::Absent,
            wifi: wifi([192, 168, 2, 77]),
            lan_cidrs: vec![(Ipv4Addr::new(192, 168, 2, 1), 24)],
            ..Observed::default()
        };
        let auto = Desired { run: true, ..Default::default() };
        let p = plan(&auto, &overlap, &started(), 20);
        assert!(fw_ext(&p).is_none() && p.faults.contains(&Fault::PhoneAbsent));
    }

    /// Phone, cable, Wi-Fi: in this order, and what cannot be a source.
    #[test]
    fn which_connection_carries_the_hotspot() {
        use crate::config::UplinkSource::{Auto, Ethernet, Phone, Wifi};
        let cable = |addr: [u8; 4], shared| platform::EthernetUplink { ifname: "en11".into(), addr: Ipv4Addr::from(addr), prefix: 24, shared };
        let good = cable([192, 168, 0, 107], false);
        let lan = vec![(Ipv4Addr::new(192, 168, 2, 0), 24)];
        let out = |source, phone: bool, ethernet: Vec<platform::EthernetUplink>, on_wifi: bool| {
            let o = Observed {
                phone: if phone { up([10, 136, 188, 1]) } else { PhoneLinkState::Absent },
                ethernet,
                wifi: if on_wifi { wifi([192, 168, 0, 153]) } else { None },
                lan_cidrs: lan.clone(),
                lan_faults: vec![LanFault::SharingStalled { uses_wifi: true }],
                ..Default::default()
            };
            let p = plan(&Desired { run: true, source, ..Default::default() }, &o, &started(), 20);
            let nat = p.actions.iter().find_map(|a| match a {
                Action::ApplyFirewall(k) => Some(k.ext_ifname.clone()).filter(|e| !e.is_empty()),
                _ => None,
            });
            let starts = p.actions.contains(&Action::RepairLan(RepairAction::StartSharing));
            (nat.unwrap_or_default(), starts, p.faults)
        };
        let is = |r: &(String, bool, Vec<Fault>), nat: &str, starts: bool| assert!(r.0 == nat && r.1 == starts, "{r:?}");
        is(&out(Auto, true, vec![good.clone()], true), "feth0", true);
        is(&out(Auto, false, vec![good.clone()], true), "en11", true); // and the Wi-Fi is free for the hotspot
        is(&out(Auto, false, vec![], true), "en0", false);
        is(&out(Auto, false, vec![good.clone()], false), "en11", true);
        is(&out(Phone, false, vec![good.clone()], true), "", true);
        is(&out(Wifi, true, vec![good.clone()], true), "en0", false);
        is(&out(Ethernet, true, vec![good.clone()], true), "en11", true);
        let none = out(Ethernet, false, vec![], true);
        is(&none, "", true);
        assert!(none.2.contains(&Fault::NoEthernetUplink));
        assert!(!out(Ethernet, false, vec![good], false).2.iter().any(|f| matches!(f, Fault::PhoneAbsent | Fault::NoEthernetUplink)));
        // macOS shares *to* this port; or its network is the hotspot's own
        is(&out(Auto, false, vec![cable([192, 168, 0, 107], true)], false), "", true);
        is(&out(Auto, false, vec![cable([192, 168, 2, 7], false)], false), "", true);
    }
}
