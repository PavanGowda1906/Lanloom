//! Full state-transition tests of the supervisor against backend-fake.
#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::net::Ipv4Addr;
use std::sync::Arc;

use backend_fake::FakeBackend;
use platform::{LanFault, PhoneLinkState};
use router_core::config::Config;
use router_core::faults::{Fault, RouterState};
use router_core::lid::PowerFacts;
use router_core::supervisor::{DataPlane, DpOutcome, LinkFds, Supervisor};

#[derive(Default)]
struct FakeDp {
    running: bool,
    port: u16,
    /// DNS address not bindable (Internet Sharing off).
    fail: bool,
    /// Pretend the link engine is handed over (Dataplane placement).
    engine: bool,
    /// The process died on its own.
    crashed: bool,
    spawns: u32,
    /// What the supervisor pushed (live settings).
    dns: Vec<Ipv4Addr>,
    allowed: Vec<(Ipv4Addr, u8)>,
}
impl DataPlane for FakeDp {
    fn ensure(&mut self, link_fds: &mut LinkFds<'_>) -> DpOutcome {
        let running = self.running && !self.crashed;
        let dns = (!self.fail).then_some(if self.port == 0 { 53 } else { self.port });
        let err = self.fail.then(|| "bind DNS on 192.168.2.1: Can't assign requested address".to_string());
        if running && dns.is_none() {
            return DpOutcome { running, dns_port: None, error: err };
        }
        let _ = link_fds();
        if dns.is_none() && !self.engine {
            self.running = false;
            return DpOutcome { running: false, dns_port: None, error: err };
        }
        self.running = true;
        self.crashed = false;
        self.spawns += 1;
        DpOutcome { running: true, dns_port: dns, error: err }
    }
    fn stop(&mut self) {
        self.running = false;
    }
    fn alive(&mut self) -> bool {
        self.running && !self.crashed
    }
    fn set_dns(&mut self, upstreams: Vec<Ipv4Addr>, _phone_fallback: bool) {
        self.dns = upstreams;
    }
    fn set_allowed(&mut self, nets: Vec<(Ipv4Addr, u8)>) {
        self.allowed = nets;
    }
}

/// A config with one "own network" wired port (en11), as this Mac has.
fn wired_cfg() -> Config {
    let mut c = Config::default();
    c.lan.wired = vec![router_core::config::WiredConfig {
        ifname: "en11".into(),
        service_name: "Portncs 100Mbps".into(),
        standalone_addr: (Ipv4Addr::UNSPECIFIED, 0),
        mode: platform::MemberAddrMode::KeepAddrWhileBridged,
    }];
    c
}

fn sup(b: &FakeBackend) -> Supervisor<FakeBackend, FakeDp> {
    Supervisor::new(Arc::new(b.clone()), FakeDp::default(), Config::default())
}

#[tokio::test]
async fn off_to_running_to_off() {
    let b = FakeBackend::new();
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), wired_cfg());
    assert_eq!(s.step().await.state, RouterState::Off);
    assert_eq!(b.calls(), vec!["recover_from_crash"]);

    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let st = s.step().await.state.clone();
    assert_eq!(st, RouterState::Running, "calls: {:?}", b.calls());
    let calls = b.calls();
    let pos = |c: &str| calls.iter().position(|x| x.starts_with(c)).unwrap();
    assert!(pos("ensure_carrier") < pos("attach_wired"));
    assert!(pos("attach_wired") < pos("open_phone_link"));
    assert!(pos("open_phone_link") < pos("install_uplink"));
    assert!(pos("install_uplink") < pos("apply_firewall"));
    let fw = b.lock().firewall.clone().unwrap();
    let nat = fw.nat.unwrap();
    assert_eq!(nat.ext_ifname, "feth0");
    assert_eq!(nat.phone_net, Some((Ipv4Addr::new(10, 136, 188, 0), 24)));
    assert!(nat.loop_guard.is_empty());
    let up = b.lock().uplinks[0].clone();
    assert_eq!(up.dns, vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9), Ipv4Addr::new(10, 136, 188, 61)]);

    s.desired.run = false;
    assert_eq!(s.step().await.state, RouterState::Off);
    let s2 = b.lock();
    assert!(!s2.carrier_enabled, "TetherSource disabled (never deleted)");
    assert!(!s2.calls.iter().any(|c| c == "delete_carrier"));
    assert!(s2.firewall.is_none() && s2.uplinks.is_empty() && !s2.phone_open && !s2.forwarding);
    assert!(s2.awake.is_empty());
}

#[tokio::test]
async fn blink_holding_keeps_uplink_then_readdress_repoints() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let n_install = |b: &FakeBackend| b.calls().iter().filter(|c| c.starts_with("install_uplink")).count();
    assert_eq!(n_install(&b), 1);

    b.set_phone(PhoneLinkState::Holding { ifname: "feth0".into(), since_unix_ms: 1 });
    assert_eq!(s.step().await.state, RouterState::Running);
    assert!(!b.calls().contains(&"remove_uplink".to_string()));

    // phone rebooted onto a new subnet
    b.set_phone(PhoneLinkState::Up {
        ifname: "feth0".into(),
        addr: Ipv4Addr::new(10, 47, 3, 9),
        prefix: 24,
        gateway: Ipv4Addr::new(10, 47, 3, 1),
        dns: vec![],
        readdressed: true,
    });
    assert_eq!(s.step().await.state, RouterState::Running);
    assert_eq!(n_install(&b), 2);
    assert_eq!(b.lock().firewall.clone().unwrap().nat.unwrap().phone_net, Some((Ipv4Addr::new(10, 47, 3, 0), 24)));
}

#[tokio::test]
async fn tethering_off_is_degraded_not_crashing() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(PhoneLinkState::TetheringOff);
    let st = s.step().await.state.clone();
    assert_eq!(st, RouterState::Degraded(vec![Fault::PhoneTetheringOff]));
    assert!(b.lock().uplinks.is_empty());
}

#[tokio::test]
async fn hooks_missing_until_user_restores() {
    let b = FakeBackend::new();
    b.lock().knobs.firewall_hooks_missing = true;
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let p = s.step().await.clone();
    assert!(p.faults.contains(&Fault::FirewallHooksMissing));
    assert_eq!(b.lock().uplinks.len(), 1, "Mac still online");
    assert!(!b.calls().contains(&"restore_stock_firewall".to_string()), "never automatic");
    s.restore_stock_firewall().await.unwrap();
    assert_eq!(s.step().await.state, RouterState::Running);
    assert!(b.lock().firewall.is_some());
}

#[tokio::test]
async fn firewall_tamper_and_member_repair() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.lock().knobs.firewall_intact = false;
    b.lock().knobs.lan_faults = vec![LanFault::MemberMissing("en11".into())];
    s.step().await;
    // pf has no change notification: tamper is found by the deep check (60 s safety tick / wake / repair) …
    assert_eq!(b.calls().iter().filter(|c| *c == "apply_firewall").count(), 1, "not on every event");
    s.request_deep_check();
    s.step().await;
    let calls = b.calls();
    assert_eq!(calls.iter().filter(|c| *c == "apply_firewall").count(), 2);
    assert!(calls.iter().any(|c| c.starts_with("repair_lan(ReAddMember(\"en11\"))")));
    assert_eq!(s.step().await.state, RouterState::Running);
}

#[tokio::test]
async fn vpn_yield_and_return() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.lock().knobs.vpn_active = true;
    s.step().await;
    assert!(b.lock().uplinks.is_empty());
    b.lock().knobs.vpn_active = false;
    s.step().await;
    assert_eq!(b.lock().uplinks.len(), 1);
}

#[tokio::test]
async fn lid_mode_cutoff_and_quit_revert() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    s.desired.lid_mode = true;
    s.set_power(PowerFacts { battery_percent: Some(80), on_ac: false, thermal_critical: false });
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert!(b.lock().lid_mode);
    s.set_power(PowerFacts { battery_percent: Some(19), on_ac: false, thermal_critical: false });
    let p = s.step().await.clone();
    assert!(!b.lock().lid_mode);
    assert!(p.faults.contains(&Fault::BatteryCutoff));
    s.set_power(PowerFacts { battery_percent: Some(90), on_ac: true, thermal_critical: false });
    s.step().await;
    assert!(b.lock().lid_mode);
    s.desired.run = false;
    s.step().await;
    assert!(!b.lock().lid_mode, "quit reverts lid mode");
}

#[tokio::test]
async fn dns_fallback_port_adds_rdr() {
    let b = FakeBackend::new();
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp { port: 5354, ..Default::default() }, Config::default());
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let fw = b.lock().firewall.clone().unwrap();
    assert_eq!(fw.dns_redirect.map(|(a, p)| (a.port(), p)), Some((53, 5354)));
}

#[tokio::test]
async fn open_failure_retries_next_step() {
    let b = FakeBackend::new();
    b.lock().knobs.fail_open_phone_link = true;
    let mut s = sup(&b);
    s.desired.run = true;
    s.step().await;
    assert!(!s.applied.phone_link);
    b.lock().knobs.fail_open_phone_link = false;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    assert_eq!(s.step().await.state, RouterState::Running);
}

#[tokio::test]
async fn sharing_off_still_brings_the_mac_online() {
    // Internet Sharing off: no bridge100 (attach fails) and no 192.168.2.1 (DNS bind fails).
    let b = FakeBackend::new();
    b.lock().knobs.no_bridge = true;
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp { fail: true, ..Default::default() }, wired_cfg());
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let p = s.step().await.clone();
    assert!(b.lock().phone_open, "phone link opened despite LAN failures");
    assert_eq!(b.lock().uplinks.len(), 1, "Mac online");
    assert!(b.lock().firewall.is_some(), "NAT staged for when the LAN appears");
    // Sharing off is a choice now (the menu switch): the Mac is online, so Running, with SharingOff shown and the
    // LAN steps' consequential errors folded into it.
    assert_eq!(p.state, RouterState::Running, "{:?}", p.faults);
    assert!(p.faults.contains(&Fault::SharingOff));
    assert!(!p.faults.iter().any(|f| matches!(f, Fault::BackendError(e) if e.starts_with("attach wired") || e.starts_with("start dns"))));
    // Sharing comes up: everything converges.
    b.lock().knobs.no_bridge = false;
    let p = s.step().await.clone();
    assert!(!p.faults.iter().any(|f| matches!(f, Fault::BackendError(e) if e.starts_with("attach wired"))));
}

#[tokio::test]
async fn engine_runs_while_dns_cannot_bind_then_dns_joins() {
    // Dataplane placement with Internet Sharing off: the engine process must still start (Mac online), and DNS joins
    // with one respawn once 192.168.2.1 exists.
    let b = FakeBackend::new();
    let dp = FakeDp { fail: true, engine: true, ..Default::default() };
    let mut s = Supervisor::new(Arc::new(b.clone()), dp, Config::default());
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert!(s.applied.dataplane && !s.applied.dns);
    assert_eq!(s.dataplane_mut().spawns, 1);
    s.step().await;
    assert_eq!(s.dataplane_mut().spawns, 1, "no respawn while DNS still cannot bind");
    s.dataplane_mut().fail = false;
    let p = s.step().await.clone();
    assert!(s.applied.dns);
    assert_eq!(s.dataplane_mut().spawns, 2, "one respawn to add DNS");
    assert_eq!(p.state, RouterState::Running, "{:?}", p.faults);
    s.desired.run = false;
    s.step().await;
    assert!(!s.dataplane_mut().running && !s.applied.dataplane);
}

#[tokio::test(start_paused = true)]
async fn dataplane_crash_restarts_with_backoff() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert_eq!(s.dataplane_mut().spawns, 1);
    // first crash: immediate restart
    s.dataplane_mut().crashed = true;
    s.step().await;
    assert_eq!(s.dataplane_mut().spawns, 2);
    assert_eq!(s.status(true, true).dataplane_restarts, 1);
    // crashes again right away: backoff, no spin
    s.dataplane_mut().crashed = true;
    let p = s.step().await.clone();
    assert_eq!(s.dataplane_mut().spawns, 2, "waits out the backoff");
    assert!(p.faults.iter().any(|f| matches!(f, Fault::BackendError(e) if e.contains("retry in"))));
    assert!(s.dataplane_retry_at().is_some());
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    s.step().await;
    assert_eq!(s.dataplane_mut().spawns, 3);
    assert!(s.applied.dns);
    assert_eq!(router_core::supervisor::dataplane_backoff(8), std::time::Duration::from_secs(60));
}

#[tokio::test]
async fn wake_reasserts_uplink_firewall_forwarding_and_carrier() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let count = |b: &FakeBackend, c: &str| b.calls().iter().filter(|x| x.starts_with(c)).count();
    let (u, f, fw, c) = (count(&b, "install_uplink"), count(&b, "apply_firewall"), count(&b, "set_ip_forwarding(true)"), count(&b, "ensure_carrier"));
    s.after_wake();
    let p = s.step().await.clone();
    assert_eq!(p.state, RouterState::Running);
    assert_eq!(count(&b, "install_uplink"), u + 1);
    assert_eq!(count(&b, "apply_firewall"), f + 1);
    assert_eq!(count(&b, "set_ip_forwarding(true)"), fw + 1);
    assert_eq!(count(&b, "ensure_carrier"), c + 1);
    assert!(!b.calls().iter().any(|x| x == "remove_uplink" || x == "clear_firewall"), "no teardown on wake");
    assert!(!b.calls().iter().any(|x| x == "delete_carrier"));
}

#[tokio::test]
async fn tethersource_turned_off_while_running_is_reenabled() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.lock().carrier_enabled = false; // someone disabled it in System Settings
    s.step().await;
    assert!(b.lock().carrier_enabled);
    assert!(!b.calls().iter().any(|x| x == "delete_carrier"));
}

#[tokio::test]
async fn repair_phone_link_reopens_link_and_engine() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    s.repair(router_core::ipc::RepairKind::All).await;
    let p = s.step().await.clone();
    assert_eq!(p.state, RouterState::Running, "{:?}", p.faults);
    let calls = b.calls();
    assert_eq!(calls.iter().filter(|c| c.starts_with("open_phone_link")).count(), 2);
    assert!(calls.contains(&"close_phone_link".to_string()));
    assert_eq!(s.dataplane_mut().spawns, 2, "engine restarted with the new link");
    assert!(b.lock().phone_open);
}

#[tokio::test]
async fn phone_absent_at_start_never_installs_an_uplink() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(PhoneLinkState::Absent);
    let p = s.step().await.clone();
    assert!(b.lock().uplinks.is_empty(), "Wi-Fi stays the Mac's internet");
    assert!(p.faults.contains(&Fault::PhoneAbsent));
    b.set_phone(PhoneLinkState::TetheringOff);
    let p = s.step().await.clone();
    assert!(p.faults.contains(&Fault::PhoneTetheringOff) && b.lock().uplinks.is_empty());
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let p = s.step().await.clone();
    assert_eq!(p.state, RouterState::Running);
    assert_eq!(b.lock().uplinks.len(), 1, "converges the moment the phone attaches");
}

fn cleared(b: &FakeBackend) {
    let st = b.lock();
    assert!(st.uplinks.is_empty(), "uplink removed");
    assert!(st.firewall.is_none(), "anchor cleared");
    assert!(!st.carrier_enabled, "TetherSource disabled");
    assert!(!st.forwarding && !st.phone_open && st.awake.is_empty());
    assert!(!st.calls.iter().any(|c| c == "delete_carrier"));
}

#[tokio::test]
async fn wake_while_holding_then_absent_removes_the_uplink() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.set_phone(PhoneLinkState::Holding { ifname: "feth0".into(), since_unix_ms: 1 });
    s.step().await;
    s.after_wake();
    s.step().await;
    assert_eq!(b.lock().uplinks.len(), 1, "kept (and re-published) through the hold");
    b.set_phone(PhoneLinkState::Absent); // unplugged while asleep
    s.step().await;
    assert!(b.lock().uplinks.is_empty(), "no stale OverridePrimary on a dead feth0");
    s.desired.run = false;
    s.step().await;
    cleared(&b);
}

#[tokio::test]
async fn wake_with_phone_gone_then_stop_clears_everything() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.set_phone(PhoneLinkState::Absent);
    s.after_wake();
    s.step().await;
    s.desired.run = false;
    assert_eq!(s.step().await.state, RouterState::Off);
    cleared(&b);
}

#[tokio::test]
async fn repair_all_with_phone_absent_then_stop_clears_everything() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.set_phone(PhoneLinkState::Absent);
    b.lock().knobs.no_bridge = true; // sharing went off too
    s.repair(router_core::ipc::RepairKind::All).await;
    s.step().await;
    s.desired.run = false;
    assert_eq!(s.step().await.state, RouterState::Off);
    cleared(&b);
    assert!(b.calls().iter().any(|c| c == "restore_wired_standalone"), "wired restored on Stop");
}

#[tokio::test(start_paused = true)]
async fn a_fix_that_does_not_stick_is_rate_limited() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.lock().knobs.carrier_stuck_disabled = true;
    b.lock().carrier_enabled = false;
    let n = |b: &FakeBackend| b.calls().iter().filter(|c| c.starts_with("ensure_carrier")).count();
    let before = n(&b);
    for _ in 0..20 {
        s.step().await; // every write would fire an SCPreferences event → another pass
    }
    assert_eq!(n(&b), before + 1, "one attempt, then rate-limited");
    tokio::time::advance(router_core::supervisor::REPAIR_MIN_INTERVAL).await;
    s.step().await;
    assert_eq!(n(&b), before + 2);
    s.request_deep_check();
    s.step().await;
    assert_eq!(n(&b), before + 3, "deep passes (safety tick, wake, repair) are not limited");
}

#[tokio::test]
async fn sharing_off_shows_one_actionable_fault_not_its_consequences() {
    let b = FakeBackend::new();
    b.lock().knobs.no_bridge = true;
    b.lock().knobs.lan_faults = vec![LanFault::SharingOff];
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp { fail: true, engine: true, ..Default::default() }, Config::default());
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let p = s.step().await.clone();
    assert_eq!(p.faults, vec![Fault::SharingOff], "{:?}", p.faults);
    assert_eq!(b.lock().uplinks.len(), 1, "Mac still online");
}

#[tokio::test]
async fn forwarding_reset_by_internet_sharing_is_reenabled() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert!(b.lock().forwarding);
    b.lock().forwarding = false; // Internet Sharing stopped/started and wrote 0
    s.step().await;
    assert!(b.lock().forwarding, "re-enabled on the next pass");
    s.desired.run = false;
    s.step().await;
    assert!(!b.lock().forwarding);
}

#[tokio::test]
async fn automatic_phone_choice_absent_tethering_off_never_use_and_switching() {
    use platform::UsbPhone;
    let phone = |s: &str, t: bool| UsbPhone { serial: s.into(), name: s.into(), tethering: t };
    let b = FakeBackend::new();
    let mut cfg = Config::default();
    cfg.phone.never_use = vec!["PHONESERIAL02".into()];
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), cfg);
    s.desired.run = true;
    // no phone at all: shown as absent, not as an error
    b.lock().knobs.usb_phones = Some(vec![]);
    let p = s.step().await.clone();
    assert!(p.faults.contains(&Fault::PhoneAbsent));
    assert!(!p.faults.iter().any(|f| matches!(f, Fault::BackendError(_))), "{:?}", p.faults);
    // a phone without tethering, plus the never-use V2503 tethering: tethering-off, the V2503 is never picked
    b.lock().knobs.usb_phones = Some(vec![phone("A1", false), phone("PHONESERIAL02", true)]);
    let p = s.step().await.clone();
    assert!(p.faults.contains(&Fault::PhoneTetheringOff), "{:?}", p.faults);
    assert!(!b.calls().iter().any(|c| c.contains("PHONESERIAL02")));
    // tethering on: opened
    b.lock().knobs.usb_phones = Some(vec![phone("A1", true)]);
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert!(b.calls().iter().any(|c| c == "open_phone_link(A1)"));
    assert_eq!(s.link_serial(), Some("A1"));
    // A1 unplugged, B2 tethering: switched automatically
    b.lock().knobs.usb_phones = Some(vec![phone("B2", true)]);
    b.set_phone(PhoneLinkState::Absent);
    s.step().await;
    assert!(b.calls().iter().any(|c| c == "open_phone_link(B2)"), "{:?}", b.calls());
    assert_eq!(s.link_serial(), Some("B2"));
}

#[tokio::test]
async fn hotspot_bridge_and_subnet_are_followed_not_assumed() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let fw = b.lock().firewall.clone().unwrap();
    assert_eq!(fw.lan_ifname, "bridge100");
    assert!(fw.nat.unwrap().lan_cidrs.contains(&(Ipv4Addr::new(192, 168, 2, 0), 24)));
    // Sharing comes back on another bridge and subnet
    b.lock().knobs.lan_bridges = Some(vec![("bridge101".into(), Ipv4Addr::new(192, 168, 3, 1), 24)]);
    s.step().await;
    let fw = b.lock().firewall.clone().unwrap();
    assert_eq!(fw.lan_ifname, "bridge101", "rules rebuilt for the live bridge");
    let nat = fw.nat.unwrap();
    assert!(nat.lan_cidrs.contains(&(Ipv4Addr::new(192, 168, 3, 0), 24)), "{:?}", nat.lan_cidrs);
    assert!(!nat.lan_cidrs.contains(&(Ipv4Addr::new(192, 168, 2, 0), 24)));
    assert_eq!(s.config().dns.listen, Ipv4Addr::new(192, 168, 3, 1), "DNS redirect target follows");
    assert!(s.dataplane_mut().allowed.contains(&(Ipv4Addr::new(192, 168, 3, 0), 24)), "DNS answers the new subnet");
}

#[tokio::test]
async fn saved_dns_reaches_the_data_plane_before_it_starts() {
    let b = FakeBackend::new();
    let mut cfg = Config::default();
    cfg.dns.upstreams = vec![Ipv4Addr::new(8, 8, 8, 8)]; // as applied from settings.json by the broker
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), cfg);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert_eq!(s.dataplane_mut().dns, vec![Ipv4Addr::new(8, 8, 8, 8)]);
    assert!(s.dataplane_mut().allowed.contains(&(Ipv4Addr::new(192, 168, 2, 0), 24)));
}

#[tokio::test]
async fn own_network_port_nats_its_live_subnet_and_generic_installs_skip_wired_entirely() {
    let b = FakeBackend::new();
    // generic install: no wired ports → no attach call at all, even with Sharing off
    b.lock().knobs.no_bridge = true;
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let p = s.step().await.clone();
    assert!(!b.calls().iter().any(|c| c.starts_with("attach_wired")));
    assert!(!p.faults.iter().any(|f| matches!(f, Fault::BackendError(e) if e.starts_with("attach wired"))));
    // own-network port en11 with its own 192.168.5.2/16: NATed by its live subnet
    let b = FakeBackend::new();
    b.lock().knobs.iface_ipv4.insert("en11".into(), vec![(Ipv4Addr::new(192, 168, 5, 2), 16)]);
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), wired_cfg());
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let cidrs = b.lock().firewall.clone().unwrap().nat.unwrap().lan_cidrs;
    assert!(cidrs.contains(&(Ipv4Addr::new(192, 168, 0, 0), 16)), "{cidrs:?}");
    // the adapter is unplugged: its subnet leaves the rules
    b.lock().knobs.iface_ipv4.clear();
    s.step().await;
    let cidrs = b.lock().firewall.clone().unwrap().nat.unwrap().lan_cidrs;
    assert_eq!(cidrs, vec![(Ipv4Addr::new(192, 168, 2, 0), 24)]);
}

#[tokio::test]
async fn phone_waiting_only_when_a_usable_phone_is_really_there() {
    let b = FakeBackend::new();
    let mut cfg = Config::default();
    cfg.phone.usb_serial = "CHOSEN1".into();
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), cfg);
    s.desired.run = true;
    b.lock().knobs.usb_phones = Some(vec![]);
    assert!(!s.phone_waiting(), "chosen phone not plugged in: nothing to do");
    b.lock().knobs.usb_phones = Some(vec![platform::UsbPhone { serial: "CHOSEN1".into(), name: "P".into(), tethering: false }]);
    assert!(!s.phone_waiting(), "tethering off");
    b.lock().knobs.usb_phones = Some(vec![platform::UsbPhone { serial: "CHOSEN1".into(), name: "P".into(), tethering: true }]);
    assert!(s.phone_waiting());
}

#[tokio::test]
async fn airdrop_paused_while_the_hotspot_is_on_and_given_back_on_stop() {
    let b = FakeBackend::new();
    b.lock().knobs.airdrop = Some(true);
    let mut cfg = Config::default();
    cfg.lan.pause_airdrop = true;
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), cfg);
    s.step().await;
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    assert_eq!(s.step().await.state, RouterState::Running);
    assert_eq!(b.lock().knobs.airdrop, Some(false), "paused: {:?}", b.calls());
    assert!(s.status(true, true).airdrop_paused);

    // macOS brings it back: paused again (rate-limited, so at most once in the window)
    b.lock().knobs.airdrop = Some(true);
    s.step().await;
    s.step().await;
    let pauses = b.calls().iter().filter(|c| *c == "pause_airdrop").count();
    assert_eq!(pauses, 2, "{:?}", b.calls());
    assert!(s.status(true, true).airdrop_paused);
    // back again inside the rate-limit window: left up for now, and not shown as paused
    b.lock().knobs.airdrop = Some(true);
    s.step().await;
    assert_eq!(b.calls().iter().filter(|c| *c == "pause_airdrop").count(), 2);
    assert!(!s.status(true, true).airdrop_paused, "up right now: not shown as paused");

    s.desired.run = false;
    assert_eq!(s.step().await.state, RouterState::Off);
    assert_eq!(b.lock().knobs.airdrop, Some(true), "given back on stop");
    assert!(b.calls().contains(&"resume_airdrop".to_string()));
}

#[tokio::test]
async fn airdrop_pause_failing_or_setting_off_never_degrades_routing() {
    let b = FakeBackend::new();
    b.lock().knobs.airdrop = Some(true);
    b.lock().knobs.fail_pause_airdrop = true;
    let mut cfg = Config::default();
    cfg.lan.pause_airdrop = true;
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp::default(), cfg);
    s.step().await;
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    assert_eq!(s.step().await.state, RouterState::Running);

    // setting off (default): the radio is never touched
    let b2 = FakeBackend::new();
    b2.lock().knobs.airdrop = Some(true);
    let mut s2 = sup(&b2);
    s2.step().await;
    s2.desired.run = true;
    b2.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s2.step().await;
    s2.desired.run = false;
    s2.step().await;
    assert!(!b2.calls().iter().any(|c| c.contains("airdrop")), "{:?}", b2.calls());
}

#[tokio::test]
async fn phone_unplugged_wifi_carries_the_lan_and_the_phone_takes_over_again() {
    let b = FakeBackend::new();
    b.lock().knobs.wifi = Some(platform::WifiUplink { ifname: "en0".into(), addr: Ipv4Addr::new(172, 19, 47, 198), prefix: 24 });
    let mut s = sup(&b);
    s.step().await;
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    assert_eq!(s.step().await.state, RouterState::Running);
    assert_eq!(b.lock().firewall.as_ref().and_then(|f| f.nat.as_ref()).map(|n| n.ext_ifname.clone()).as_deref(), Some("feth0"));
    assert_eq!(s.status(true, true).active_source.as_deref(), Some("phone"));

    // unplugged (absent): NAT moves to Wi-Fi, the phone's uplink override goes, still running
    b.set_phone(PhoneLinkState::Absent);
    let st = s.step().await.state.clone();
    assert_eq!(st, RouterState::Running, "calls: {:?}", b.calls());
    let nat = b.lock().firewall.as_ref().and_then(|f| f.nat.clone()).unwrap();
    assert_eq!(nat.ext_ifname, "en0");
    assert_eq!(nat.phone_net, None);
    assert!(b.lock().uplinks.is_empty());
    assert_eq!(s.status(true, true).active_source.as_deref(), Some("wifi"));

    // back: the phone again
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert_eq!(b.lock().firewall.as_ref().and_then(|f| f.nat.as_ref()).map(|n| n.ext_ifname.clone()).as_deref(), Some("feth0"));
    assert_eq!(b.lock().uplinks.len(), 1);
}

#[tokio::test]
async fn sharing_off_by_choice_still_runs_and_wifi_without_any_phone_runs() {
    // Internet Sharing off (no bridge): the Mac is still online through the phone → Running, not stuck Starting
    let b = FakeBackend::new();
    b.lock().knobs.no_bridge = true;
    let mut s = Supervisor::new(Arc::new(b.clone()), FakeDp { fail: true, ..Default::default() }, Config::default());
    s.step().await;
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let p = s.step().await.clone();
    assert_eq!(p.state, RouterState::Running, "faults {:?} calls {:?}", p.faults, b.calls());

    // no phone ever plugged in, the Mac on Wi-Fi: the LAN goes out Wi-Fi → Running
    let b = FakeBackend::new();
    b.lock().knobs.usb_phones = Some(vec![]);
    b.lock().knobs.wifi = Some(platform::WifiUplink { ifname: "en0".into(), addr: Ipv4Addr::new(172, 19, 47, 198), prefix: 24 });
    let mut s = sup(&b);
    s.step().await;
    s.desired.run = true;
    s.step().await;
    let p = s.step().await.clone();
    assert_eq!(p.state, RouterState::Running, "faults {:?} calls {:?}", p.faults, b.calls());
    assert_eq!(b.lock().firewall.as_ref().and_then(|f| f.nat.as_ref()).map(|n| n.ext_ifname.clone()).as_deref(), Some("en0"));
}

fn kicks(b: &FakeBackend) -> usize {
    b.calls().iter().filter(|c| c.contains("StartSharing")).count()
}

/// The 2026-12-21 failure: Internet Sharing switched on but not running (its upstream went away). Lanloom restarts
/// it on its own, after a grace period (it may just be starting), and not again while it is coming up.
#[tokio::test(start_paused = true)]
async fn stalled_sharing_is_restarted_after_grace_then_runs() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    {
        let mut st = b.lock();
        st.knobs.no_bridge = true;
        st.knobs.sharing_stalled = true;
        st.knobs.sharing_starts_on_kick = true;
    }
    let p = s.step().await.clone();
    assert!(p.faults.contains(&Fault::SharingStarting), "{:?}", p.faults);
    assert!(!matches!(p.state, RouterState::Degraded(_)), "starting is not a failure: {:?}", p.state);
    for _ in 0..10 {
        s.step().await;
    }
    assert_eq!(kicks(&b), 0, "not restarted inside the grace period (Sharing takes 10-30 s to start)");
    tokio::time::advance(router_core::supervisor::SHARING_GRACE).await;
    s.step().await;
    assert_eq!(kicks(&b), 1, "restarted once the grace period is over");
    let p = s.step().await.clone();
    assert!(!p.faults.iter().any(|f| matches!(f, Fault::SharingStarting | Fault::SharingOff)), "{:?}", p.faults);
    assert_eq!(s.sharing_restarts(), 1, "kept until it has run stably");
    tokio::time::advance(router_core::supervisor::SHARING_STABLE_AFTER).await;
    s.step().await;
    assert_eq!(s.sharing_restarts(), 0, "running stably clears the count");
}

/// 2026-12-21's shape: it comes up after a restart, then dies again within seconds, over and over. The count must
/// keep growing (longer and longer waits, then an error), not start over at each short-lived start.
#[tokio::test(start_paused = true)]
async fn sharing_that_starts_then_dies_backs_off_further_each_time() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    let die = |b: &FakeBackend| {
        let mut st = b.lock();
        st.knobs.no_bridge = true;
        st.knobs.sharing_stalled = true;
        st.knobs.sharing_starts_on_kick = true;
    };
    die(&b);
    s.step().await;
    tokio::time::advance(router_core::supervisor::SHARING_GRACE).await;
    s.step().await;
    assert_eq!(kicks(&b), 1);
    for n in 1..=4u32 {
        s.step().await; // up again (the kick brought it back)...
        tokio::time::advance(std::time::Duration::from_secs(14)).await;
        die(&b); // ...and dead 14 s later
        s.step().await;
        // not again before the grown backoff
        tokio::time::advance(router_core::supervisor::sharing_restart_backoff(n) - std::time::Duration::from_secs(20)).await;
        s.step().await;
        assert_eq!(kicks(&b) as u32, n, "attempt {n}: waits out the backoff");
        tokio::time::advance(std::time::Duration::from_secs(20)).await;
        s.step().await;
        assert_eq!(kicks(&b) as u32, n + 1, "attempt {n}: then restarts");
    }
    assert!(s.sharing_restarts() >= router_core::supervisor::SHARING_KICKS_BEFORE_ERROR);
}

/// A sharing that will not stay up is retried with backoff (each restart drops the hotspot), and after a few tries
/// the failure is shown as an error, not as "starting" forever.
#[tokio::test(start_paused = true)]
async fn sharing_that_never_starts_backs_off_and_surfaces_an_error() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.lock().knobs.no_bridge = true;
    b.lock().knobs.sharing_stalled = true;
    s.step().await;
    tokio::time::advance(router_core::supervisor::SHARING_GRACE).await;
    s.step().await;
    assert_eq!(kicks(&b), 1);
    for _ in 0..20 {
        s.step().await;
    }
    assert_eq!(kicks(&b), 1, "no restart storm between attempts");
    for n in 1..router_core::supervisor::SHARING_KICKS_BEFORE_ERROR {
        tokio::time::advance(router_core::supervisor::sharing_restart_backoff(n)).await;
        s.step().await;
    }
    assert_eq!(kicks(&b) as u32, router_core::supervisor::SHARING_KICKS_BEFORE_ERROR);
    let p = s.step().await.clone();
    assert!(
        p.faults.iter().any(|f| matches!(f, Fault::BackendError(e) if e.contains("does not stay on"))),
        "{:?}",
        p.faults
    );
    // Repair Connections tries again at once
    s.repair(router_core::ipc::RepairKind::All).await;
    s.step().await;
    assert_eq!(kicks(&b) as u32, router_core::supervisor::SHARING_KICKS_BEFORE_ERROR + 1);
}

/// Switched off by the user, or held while the broker applies the user's own change: never restarted.
#[tokio::test(start_paused = true)]
async fn sharing_switched_off_or_being_changed_is_never_restarted() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    b.lock().knobs.no_bridge = true; // switched off
    s.step().await;
    tokio::time::advance(std::time::Duration::from_secs(3600)).await;
    s.step().await;
    assert_eq!(kicks(&b), 0, "off is a choice");

    b.lock().knobs.sharing_stalled = true; // the user switched it on: the broker restarts it itself
    s.hold_sharing_repair(true);
    s.step().await;
    tokio::time::advance(std::time::Duration::from_secs(120)).await;
    s.step().await;
    assert_eq!(kicks(&b), 0, "not under the user's own change");
    s.hold_sharing_repair(false);
    s.step().await;
    assert_eq!(kicks(&b), 0, "the grace period starts over after the change");
    tokio::time::advance(router_core::supervisor::SHARING_GRACE).await;
    s.step().await;
    assert_eq!(kicks(&b), 1);
}

/// Internet Sharing pointed at another service (System Settings, a phone interface macOS made, a recreated
/// TetherSource): re-pointed without the user.
#[tokio::test]
async fn sharing_upstream_changed_behind_our_back_is_repointed() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    s.request_deep_check();
    let n = |b: &FakeBackend| b.calls().iter().filter(|c| c.starts_with("ensure_carrier")).count();
    let before = n(&b);
    b.lock().knobs.sharing_not_primary = true;
    let p = s.step().await.clone();
    assert_eq!(n(&b), before + 1, "re-pointed");
    assert!(!p.faults.contains(&Fault::SharingNeedsReselect), "{:?}", p.faults);
    assert!(!b.lock().knobs.sharing_not_primary);
}

/// The broker sleeps until the next restart is due: never a deadline in the past (that would spin its loop), and
/// none while the plan leaves sharing down on purpose.
#[tokio::test(start_paused = true)]
async fn sharing_retry_deadline_is_future_only() {
    let b = FakeBackend::new();
    let mut s = sup(&b);
    s.desired.run = true;
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    s.step().await;
    assert!(s.sharing_retry_at().is_none(), "running: nothing due");
    b.lock().knobs.no_bridge = true;
    b.lock().knobs.sharing_stalled = true;
    s.step().await;
    let due = s.sharing_retry_at().expect("stalled: a restart is due after the grace period");
    assert!(due > tokio::time::Instant::now());
    tokio::time::advance(router_core::supervisor::SHARING_GRACE * 2).await;
    // past the deadline without a pass (the plan may also have chosen not to restart): no deadline in the past
    assert!(s.sharing_retry_at().is_none_or(|t| t > tokio::time::Instant::now()));
    s.step().await;
    assert_eq!(kicks(&b), 1);
    assert!(s.sharing_retry_at().is_some_and(|t| t > tokio::time::Instant::now()), "next attempt scheduled");
}
