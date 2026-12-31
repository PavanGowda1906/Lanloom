//! Broker integration: real Unix sockets (temp dir), fake backend, fake data plane.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use backend_fake::FakeBackend;
use lanloomd::auth::UidAuthorizer;
use lanloomd::core::{Core, CoreMsg};
use lanloomd::server::{ServerCtx, serve};
use platform::{PlatformEvent, PowerEvent};
use router_core::backup::BackupView;
use router_core::config::Config;
use router_core::faults::RouterState;
use router_core::ipc::{Decoder, ErrorCode, Request, Response, Status, encode};
use router_core::lid::PowerFacts;
use router_core::supervisor::{DataPlane, DpOutcome, LinkFds};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, watch};

struct Dp;
impl DataPlane for Dp {
    fn ensure(&mut self, _fds: &mut LinkFds<'_>) -> DpOutcome {
        DpOutcome { running: true, dns_port: Some(53), error: None }
    }
    fn stop(&mut self) {}
}

/// A data plane that can be killed from outside.
#[derive(Clone, Default)]
struct MortalDp(Arc<std::sync::Mutex<(bool, u32)>>); // (running, starts)
impl DataPlane for MortalDp {
    fn ensure(&mut self, _fds: &mut LinkFds<'_>) -> DpOutcome {
        let mut g = self.0.lock().unwrap();
        if !g.0 {
            *g = (true, g.1 + 1);
        }
        DpOutcome { running: true, dns_port: Some(53), error: None }
    }
    fn stop(&mut self) {
        self.0.lock().unwrap().0 = false;
    }
    fn alive(&mut self) -> bool {
        self.0.lock().unwrap().0
    }
}

#[tokio::test(start_paused = true)]
async fn a_dead_dns_process_is_replaced_within_seconds_and_a_crash_loop_is_paced() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.to_string_lossy().into();
    let dp = MortalDp::default();
    let (events, _) = broadcast::channel(8);
    let core = Core::new(Arc::new(b.clone()), dp.clone(), cfg, Box::new(PowerFacts::default), events);
    let (_tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(1);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    tokio::time::sleep(Duration::from_secs(61)).await; // just after a safety pass: the next one is 60 s away
    assert_eq!(*dp.0.lock().unwrap(), (true, 1));
    dp.0.lock().unwrap().0 = false;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(*dp.0.lock().unwrap(), (true, 2), "not only at the next safety pass");
    for _ in 0..60 {
        dp.0.lock().unwrap().0 = false; // dies again and again
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let starts = dp.0.lock().unwrap().1;
    assert!((4..12).contains(&starts), "backed off, not restarted every 2 s: {starts}");
    task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn a_phone_without_internet_is_shown_and_nothing_else_changes() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    b.lock().knobs.internet = Some(true);
    let core = core_with(&b, &dir);
    let (tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(1);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    let status = async || {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        tx.send(CoreMsg::Request { conn: 1, req: Request::GetStatus, reply: rtx }).await.unwrap();
        let Response::Status(s) = rrx.await.unwrap() else { panic!() };
        s
    };
    let offline = |s: &Status| s.faults.iter().any(|f| matches!(f, router_core::faults::Fault::PhoneNoInternet));
    tokio::time::sleep(Duration::from_secs(130)).await;
    assert!(!offline(&status().await));
    b.lock().knobs.internet = Some(false);
    tokio::time::sleep(Duration::from_secs(100)).await;
    let s = status().await;
    assert!(offline(&s));
    assert_eq!(s.state, Some(RouterState::Running), "shown, not a state of its own");
    assert_eq!(s.notices.iter().filter(|n| n.title == "The phone has no internet").count(), 1);
    assert!(b.lock().uplinks.len() == 1 && b.lock().carrier_enabled);
    assert!(!b.calls().iter().any(|c| c == "remove_uplink" || c.starts_with("close_phone_link")));
    b.lock().knobs.internet = Some(true);
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert!(!offline(&status().await), "noticed soon, not after a minute");
    task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

fn uid() -> u32 {
    // SAFETY: no preconditions.
    unsafe { libc::getuid() }
}

struct Env {
    dir: std::path::PathBuf,
    ctl: String,
    status: String,
    backend: FakeBackend,
    _sd: watch::Sender<bool>,
}

/// Nobody left who could ask it to stop (no signal handler): the broker goes on working and does not spin. (With a
/// spinning loop the paused clock never moves and this test hangs.)
#[tokio::test(start_paused = true)]
async fn the_broker_goes_on_without_a_stop_signal() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.to_string_lossy().into();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let (events, _) = broadcast::channel(8);
    let (_tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(1);
    let (sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(PowerFacts::default), events).run(rx, prx, sd_rx));
    drop(sd);
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert!(!task.is_finished() && b.lock().firewall.is_some(), "still routing");
    task.abort();
    let _ = std::fs::remove_dir_all(dir);
}

async fn start(allowed_uid: u32) -> Env {
    let dir = std::env::temp_dir().join(format!("lanloom-ipc-{}-{}", std::process::id(), rand()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.join("state").to_string_lossy().into();
    let ctl = dir.join("ctl.sock").to_string_lossy().to_string();
    let status = dir.join("status.sock").to_string_lossy().to_string();
    let backend = FakeBackend::new();
    backend.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let (events, _) = broadcast::channel::<Status>(32);
    let (core_tx, core_rx) = mpsc::channel::<CoreMsg>(64);
    let auth = Arc::new(UidAuthorizer { allowed_uid });
    let l1 = lanloomd::bind_socket(&ctl, 0o600, None).unwrap();
    let l2 = lanloomd::bind_socket(&status, 0o666, None).unwrap();
    tokio::spawn(serve(l1, ServerCtx { readonly: false, auth: auth.clone(), core: core_tx.clone(), events: events.clone() }));
    tokio::spawn(serve(l2, ServerCtx { readonly: true, auth, core: core_tx, events: events.clone() }));
    let (_ptx, prx) = mpsc::channel(1);
    let (sd, sd_rx) = watch::channel(false);
    let core = Core::new(Arc::new(backend.clone()), Dp, cfg, Box::new(PowerFacts::default), events);
    tokio::spawn(core.run(core_rx, prx, sd_rx));
    Env { dir, ctl, status, backend, _sd: sd }
}

fn rand() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // unique per run too: a failed run leaves its state dir behind, which must not leak into the next one
    u64::from(std::process::id()) << 20 | N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

struct Client {
    s: UnixStream,
    d: Decoder,
}
impl Client {
    async fn connect(p: &str) -> Self {
        Self { s: UnixStream::connect(p).await.unwrap(), d: Decoder::default() }
    }
    async fn send(&mut self, r: &Request) {
        self.s.write_all(&encode(r).unwrap()).await.unwrap();
    }
    async fn recv(&mut self) -> Response {
        loop {
            if let Some(m) = self.d.next_msg::<Response>().unwrap() {
                return m;
            }
            let mut b = [0u8; 4096];
            let n = tokio::time::timeout(Duration::from_secs(5), self.s.read(&mut b)).await.unwrap().unwrap();
            assert!(n > 0, "server closed");
            self.d.feed(&b[..n]);
        }
    }
    async fn call(&mut self, r: Request) -> Response {
        self.send(&r).await;
        loop {
            match self.recv().await {
                Response::Event(_) => continue,
                other => return other,
            }
        }
    }
}

fn code(r: &Response) -> Option<ErrorCode> {
    match r {
        Response::Error { code, .. } => Some(*code),
        _ => None,
    }
}

#[tokio::test]
async fn lease_enable_runs_router_and_release_stops_it() {
    let e = start(uid()).await;
    let mut c = Client::connect(&e.ctl).await;
    assert_eq!(c.call(Request::Hello { version: 1 }).await, Response::Hello { version: 1 });
    assert_eq!(c.call(Request::AcquireLease).await, Response::Ok);
    assert_eq!(c.call(Request::SetEnabled { enabled: true }).await, Response::Ok);
    let st = match c.call(Request::GetStatus).await {
        Response::Status(s) => s,
        r => panic!("{r:?}"),
    };
    assert_eq!(st.state, Some(RouterState::Running), "{st:?}");
    assert!(st.lease_held && st.uplink_installed && st.firewall_applied);
    assert_eq!(c.call(Request::ReleaseLease).await, Response::Ok);
    let st = match c.call(Request::GetStatus).await {
        Response::Status(s) => s,
        r => panic!("{r:?}"),
    };
    assert_eq!(st.state, Some(RouterState::Off));
    // sharing is undone, but this Mac keeps its internet through the phone (setting on by default)
    assert!(!e.backend.lock().carrier_enabled);
    let fw = e.backend.lock().firewall.clone();
    assert!(fw.as_ref().is_some_and(|p| p.nat.is_none() && p.uplink_guard.is_some()), "only the phone-side guard: {fw:?}");
    assert!(st.uplink_installed && e.backend.lock().uplinks.len() == 1, "the Mac stays online: {st:?}");
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test]
async fn status_socket_is_read_only_and_unauthorized_cannot_mutate() {
    let e = start(uid()).await;
    let mut s = Client::connect(&e.status).await;
    assert!(matches!(s.call(Request::GetStatus).await, Response::Status(_)));
    assert_eq!(code(&s.call(Request::SetEnabled { enabled: false }).await), Some(ErrorCode::ReadOnly));
    let e2 = start(uid().wrapping_add(4242)).await;
    let mut c = Client::connect(&e2.ctl).await;
    assert_eq!(code(&c.call(Request::AcquireLease).await), Some(ErrorCode::Unauthorized));
    assert!(matches!(c.call(Request::GetStatus).await, Response::Status(_)));
    let _ = std::fs::remove_dir_all(&e.dir);
    let _ = std::fs::remove_dir_all(&e2.dir);
}

#[tokio::test]
async fn second_client_cannot_steal_live_lease_and_restore_needs_confirmation() {
    let e = start(uid()).await;
    let mut a = Client::connect(&e.ctl).await;
    let mut b = Client::connect(&e.ctl).await;
    assert_eq!(a.call(Request::AcquireLease).await, Response::Ok);
    assert_eq!(code(&b.call(Request::AcquireLease).await), Some(ErrorCode::LeaseHeld));
    assert_eq!(code(&b.call(Request::Heartbeat).await), Some(ErrorCode::NotLeaseHolder));
    assert_eq!(code(&a.call(Request::RestoreStockFirewall { confirmed: false }).await), Some(ErrorCode::NotConfirmed));
    assert!(!e.backend.calls().contains(&"restore_stock_firewall".to_string()));
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test]
async fn subscribers_get_pushed_events() {
    let e = start(uid()).await;
    let mut sub = Client::connect(&e.status).await;
    assert!(matches!(sub.call(Request::Subscribe).await, Response::Status(_)));
    let mut c = Client::connect(&e.ctl).await;
    c.call(Request::AcquireLease).await;
    c.call(Request::SetEnabled { enabled: true }).await;
    let mut got_running = false;
    for _ in 0..10 {
        if let Response::Event(s) = sub.recv().await
            && s.state == Some(RouterState::Running)
        {
            got_running = true;
            break;
        }
    }
    assert!(got_running);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test]
async fn malformed_frames_and_floods_are_handled() {
    let e = start(uid()).await;
    let mut c = Client::connect(&e.ctl).await;
    for _ in 0..80 {
        c.send(&Request::GetStatus).await;
    }
    let mut limited = 0;
    for _ in 0..80 {
        if code(&c.recv().await) == Some(ErrorCode::RateLimited) {
            limited += 1;
        }
    }
    assert!(limited > 0, "rate limiter engaged");
    let mut bad = Client::connect(&e.ctl).await;
    let body = br#"{"op":"exec","cmd":"pfctl -d"}"#;
    bad.s.write_all(&(body.len() as u32).to_le_bytes()).await.unwrap();
    bad.s.write_all(body).await.unwrap();
    assert_eq!(code(&bad.recv().await), Some(ErrorCode::BadRequest));
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[tokio::test(start_paused = true)]
async fn app_crash_or_silence_never_stops_routing_only_an_explicit_stop_does() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.to_string_lossy().into();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let (events, _) = broadcast::channel(8);
    let mut core = Core::new(Arc::new(b.clone()), Dp, cfg.clone(), Box::new(PowerFacts::default), events);
    assert_eq!(core.handle(1, Request::AcquireLease).await, Response::Ok);
    assert_eq!(core.handle(1, Request::SetEnabled { enabled: true }).await, Response::Ok);
    assert_eq!(core.status().state, Some(RouterState::Running));
    core.disconnected(1).await; // app crashed
    tokio::time::advance(Duration::from_secs(120)).await;
    core.tick().await;
    assert_eq!(core.status().state, Some(RouterState::Running), "routing outlives the app");
    assert!(b.lock().carrier_enabled, "TetherSource untouched → Internet Sharing keeps running");
    let toggles = |b: &FakeBackend| b.calls().iter().filter(|c| c.starts_with("disable_carrier")).count();
    assert_eq!(toggles(&b), 0);
    // the app comes back and the user explicitly stops
    assert_eq!(core.handle(2, Request::AcquireLease).await, Response::Ok);
    assert_eq!(core.handle(2, Request::ReleaseLease).await, Response::Ok);
    assert_eq!(core.status().state, Some(RouterState::Off));
    assert!(!b.lock().carrier_enabled, "sharing stopped");
    assert_eq!(b.lock().uplinks.len(), 1, "the Mac itself stays online through the phone");
    // a broker restart (reboot) remembers the explicit stop …
    let (events, _) = broadcast::channel(8);
    let mut core2 = Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(PowerFacts::default), events);
    core2.tick().await;
    core2.tick().await;
    assert_eq!(core2.status().state, Some(RouterState::Off), "stays stopped until the app is opened");
    // … and opening the app resumes
    assert_eq!(core2.handle(3, Request::AcquireLease).await, Response::Ok);
    assert_eq!(core2.status().state, Some(RouterState::Running));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn routing_starts_at_boot_without_any_app() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let mut core = core_with(&b, &dir);
    core.tick().await;
    core.tick().await;
    assert_eq!(core.status().state, Some(RouterState::Running));
    assert!(!core.status().lease_held);
    let _ = std::fs::remove_dir_all(&dir);
}

fn core_with(b: &FakeBackend, dir: &std::path::Path) -> Core<FakeBackend, Dp> {
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.to_string_lossy().into();
    cfg.phone.never_use = vec!["PHONESERIAL02".into()];
    let (events, _) = broadcast::channel(8);
    Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(PowerFacts::default), events)
}

#[tokio::test(start_paused = true)]
async fn heartbeats_do_not_reconcile_and_sleep_is_acked_at_once() {
    use platform::SleepAckToken;
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    core.handle(1, Request::SetEnabled { enabled: true }).await;
    let seq = core.status().seq;
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(core.handle(1, Request::Heartbeat).await, Response::Ok);
    }
    assert_eq!(core.status().seq, seq, "heartbeats only extend the lease");
    let n = b.calls().len();
    core.on_platform_event(PlatformEvent::Power(PowerEvent::WillSleep { ack: SleepAckToken(77) })).await;
    assert_eq!(b.calls()[n..], ["ack_sleep(77)".to_string()], "ack first and only: no reconcile before sleep");
    core.on_platform_event(PlatformEvent::Power(PowerEvent::DidWake)).await;
    assert_eq!(core.status().state, Some(RouterState::Running));
    assert!(b.calls()[n..].iter().any(|c| c.starts_with("install_uplink")), "wake re-asserts the uplink");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn event_loop_keeps_routing_when_the_app_goes_silent() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let core = core_with(&b, &dir);
    let (tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(1);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    for req in [Request::AcquireLease, Request::SetEnabled { enabled: true }] {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        tx.send(CoreMsg::Request { conn: 1, req, reply: rtx }).await.unwrap();
        assert_eq!(rrx.await.unwrap(), Response::Ok);
    }
    assert!(b.lock().carrier_enabled && b.lock().uplinks.len() == 1);
    // The menu stays open for minutes (no heartbeats): nothing is torn down.
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert!(b.lock().carrier_enabled, "TetherSource stays enabled → Internet Sharing is not restarted");
    assert!(b.lock().uplinks.len() == 1 && b.lock().phone_open);
    assert!(!b.calls().iter().any(|c| c == "disable_carrier(TetherSource)" || c == "remove_uplink"));
    task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn phone_attach_is_picked_up_without_any_tick() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(platform::PhoneLinkState::Absent);
    let core = core_with(&b, &dir);
    let (tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(1);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    for req in [Request::AcquireLease, Request::SetEnabled { enabled: true }] {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        tx.send(CoreMsg::Request { conn: 1, req, reply: rtx }).await.unwrap();
        rrx.await.unwrap();
    }
    assert!(b.lock().uplinks.is_empty(), "phone absent: Wi-Fi untouched");
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(b.lock().uplinks.len(), 1, "converged on the link's state change, not a timer");
    task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn block_a_hotspot_device_by_mac_and_it_survives_a_restart() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(&dir).unwrap();
    let leases = dir.join("dhcpd_leases");
    std::fs::write(
        &leases,
        "{\n\tname=example-iphone\n\tip_address=192.168.2.17\n\thw_address=1,3a:b2:7:44:c1:5e\n\tidentifier=1,3a:b2:7:44:c1:5e\n\tlease=0x6b17dc72\n}\n",
    )
    .unwrap();
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.join("state").to_string_lossy().into();
    cfg.ipc.bootpd_leases = leases.to_string_lossy().into();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    b.lock().knobs.clients =
        vec![platform::LanClient { mac: [0x3a, 0xb2, 0x07, 0x44, 0xc1, 0x5e], via: "ap1".into(), idle_secs: 4 }];
    let (events, _) = broadcast::channel(8);
    let mut core = Core::new(Arc::new(b.clone()), Dp, cfg.clone(), Box::new(PowerFacts::default), events);
    core.handle(1, Request::AcquireLease).await;
    let st = core.status();
    assert_eq!(st.devices.len(), 1);
    assert_eq!(st.devices[0].name, "example-iphone");
    assert_eq!(st.devices[0].ip.as_deref(), Some("192.168.2.17"));
    assert!(st.devices[0].online && !st.devices[0].blocked);

    let r = core.handle(1, Request::SetDeviceBlocked { mac: "3A:B2:07:44:C1:5E".into(), blocked: true }).await;
    assert_eq!(r, Response::Ok);
    let nat = b.lock().firewall.clone().unwrap().nat.unwrap();
    assert_eq!(nat.blocked, vec![Ipv4Addr::new(192, 168, 2, 17)], "firewall re-applied with the device blocked");
    assert!(core.status().devices[0].blocked);
    assert!(b.lock().carrier_enabled, "blocking never touches Internet Sharing");
    assert_eq!(
        code(&core.handle(1, Request::SetDeviceBlocked { mac: "not-a-mac".into(), blocked: true }).await),
        Some(ErrorCode::BadRequest)
    );
    core.handle(1, Request::SetDeviceName { mac: "3a:b2:07:44:c1:5e".into(), name: Some("Alex".into()) }).await;

    // restart: the choice is remembered
    let (events, _) = broadcast::channel(8);
    let mut core2 = Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(PowerFacts::default), events);
    core2.tick().await;
    core2.tick().await;
    let d = &core2.status().devices[0];
    assert!(d.blocked && d.name == "Alex" && d.custom_name);
    core2.handle(1, Request::SetDeviceBlocked { mac: "3a:b2:07:44:c1:5e".into(), blocked: false }).await;
    assert!(b.lock().firewall.clone().unwrap().nat.unwrap().blocked.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn hotspot_settings_are_validated_then_applied_and_the_password_is_never_recorded() {
    use router_core::ipc::Secret;
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.lock().knobs.hotspot = Some(platform::HotspotSettings {
        ssid: "lanloom-test".into(),
        channel: 11,
        security: "WPA2/WPA3 Personal".into(),
        sharing_on: true,
    });
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    let h = core.status().hotspot.unwrap();
    assert_eq!((h.ssid.as_str(), h.channel, h.sharing_on), ("lanloom-test", 11, true));

    let set = |ssid: &str, ch: u32, pw: Option<&str>| Request::SetHotspot {
        ssid: ssid.into(),
        channel: ch,
        security: "WPA3 Personal".into(),
        password: pw.map(|p| Secret(p.into())),
    };
    for bad in [set("", 11, None), set(&"x".repeat(33), 11, None), set("ok", 13, None), set("ok", 11, Some("short"))] {
        assert_eq!(code(&core.handle(1, bad).await), Some(ErrorCode::BadRequest));
    }
    assert!(!b.calls().iter().any(|c| c.starts_with("set_hotspot")), "nothing written for invalid input");

    assert_eq!(core.handle(1, set("Lanloom", 6, Some("correct horse battery"))).await, Response::Ok);
    let h = core.status().hotspot.unwrap();
    assert_eq!((h.ssid.as_str(), h.channel, h.security.as_str()), ("Lanloom", 6, "WPA3 Personal"));
    let calls = b.calls().join("\n");
    assert!(calls.contains("set_hotspot(Lanloom, ch 6, WPA3 Personal, password: true)"));
    assert!(!calls.contains("correct horse"), "the password is never recorded");
    assert!(b.lock().carrier_enabled, "TetherSource untouched");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn live_speed_and_todays_usage_reach_the_status_and_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await; // opens the link (feth0)
    b.lock().knobs.counters.insert("feth0".into(), (1_000, 1_000));
    b.lock().knobs.counters.insert("bridge100".into(), (0, 0));
    core.meter_tick();
    tokio::time::advance(Duration::from_secs(2)).await;
    b.lock().knobs.counters.insert("feth0".into(), (1_000 + 5_000_000, 1_000 + 500_000));
    b.lock().knobs.counters.insert("bridge100".into(), (400_000, 4_000_000));
    core.meter_tick();
    let t = core.status().traffic.unwrap();
    assert_eq!((t.mobile_down_bps, t.mobile_up_bps), (20_000_000, 2_000_000));
    assert_eq!((t.hotspot_down_bps, t.hotspot_up_bps), (16_000_000, 1_600_000));
    assert_eq!(t.today_mobile_bytes, 5_500_000);
    assert_eq!(t.today_hotspot_bytes, 4_400_000);
    assert_eq!(t.days.len(), 1);
    // a clean broker stop saves usage; a new broker shows today's total again
    let (tx, rx) = mpsc::channel(1);
    let (_ptx, prx) = mpsc::channel(1);
    let (sd_tx, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    sd_tx.send_replace(true);
    task.await.unwrap();
    drop(tx);
    let core2 = core_with(&b, &dir);
    assert_eq!(core2.status().traffic.unwrap().today_mobile_bytes, 5_500_000);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn unplug_is_announced_after_it_settles_and_replug_too() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let core = core_with(&b, &dir);
    let (tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(1);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    let call = |req: Request| {
        let tx = tx.clone();
        async move {
            let (rtx, rrx) = tokio::sync::oneshot::channel();
            tx.send(CoreMsg::Request { conn: 1, req, reply: rtx }).await.unwrap();
            rrx.await.unwrap()
        }
    };
    call(Request::AcquireLease).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    b.set_phone(platform::PhoneLinkState::Absent); // unplugged
    tokio::time::sleep(Duration::from_secs(3)).await;
    let st = match call(Request::GetStatus).await { Response::Status(s) => s, r => panic!("{r:?}") };
    assert!(st.notices.is_empty(), "not yet: must settle 5 s");
    tokio::time::sleep(Duration::from_secs(6)).await;
    let st = match call(Request::GetStatus).await { Response::Status(s) => s, r => panic!("{r:?}") };
    assert_eq!(st.notices.iter().map(|n| n.kind).collect::<Vec<_>>(), vec![router_core::notify::NoticeKind::PhoneDisconnected]);
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let st = match call(Request::GetStatus).await { Response::Status(s) => s, r => panic!("{r:?}") };
    assert_eq!(st.notices.last().unwrap().kind, router_core::notify::NoticeKind::PhoneConnected);
    task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn hotspot_devices_joining_sleeping_and_leaving_are_reported_correctly() {
    use router_core::notify::NoticeKind;
    const A: [u8; 6] = [0x9e, 0xb1, 0x0d, 0x3c, 0x4e, 0xa7];
    const B: [u8; 6] = [0x3a, 0xb2, 0x07, 0x44, 0xc1, 0x5e];
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let leases = dir.join("dhcpd_leases");
    std::fs::write(
        &leases,
        "{\n\tname=realme-9\n\tip_address=192.168.2.19\n\thw_address=1,9e:b1:d:3c:4e:a7\n}\n{\n\tname=example-iphone\n\tip_address=192.168.2.17\n\thw_address=1,3a:b2:7:44:c1:5e\n}\n",
    )
    .unwrap();
    // both seen before (so they are "known", not "new")
    std::fs::write(dir.join("state/devices.json"), r#"{"seen":["9e:b1:0d:3c:4e:a7","3a:b2:07:44:c1:5e"]}"#).unwrap();
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.join("state").to_string_lossy().into();
    cfg.ipc.bootpd_leases = leases.to_string_lossy().into();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let client = |mac: [u8; 6], idle: u32| platform::LanClient { mac, via: "ap1".into(), idle_secs: idle };
    b.lock().knobs.clients = vec![client(A, 0)];
    let (events, _) = broadcast::channel(8);
    let mut core = Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(PowerFacts::default), events);
    core.handle(1, Request::AcquireLease).await;
    core.meter_tick();
    probe(&mut core, &b, vec![A]).await;
    let kinds = |c: &Core<FakeBackend, Dp>| c.status().notices.iter().map(|n| n.kind).collect::<Vec<_>>();
    assert!(kinds(&core).is_empty(), "already connected at start: quiet");
    assert_eq!(core.status().devices[0].name, "realme-9", "the name each device announces, by MAC");

    // the iPhone joins
    b.lock().knobs.clients = vec![client(A, 2), client(B, 0)];
    core.tick().await;
    core.meter_tick();
    assert_eq!(kinds(&core), vec![NoticeKind::DeviceJoined]);
    assert_eq!(core.status().notices[0].title, "example-iphone connected");

    // the Realme sleeps for 5 minutes: no traffic, but it answers ARP → never reported as left
    for i in 1..=20u32 {
        tokio::time::advance(Duration::from_secs(15)).await;
        b.lock().knobs.clients = vec![client(A, 15 * i), client(B, 0)];
        core.tick().await;
        core.meter_tick();
        probe(&mut core, &b, vec![A, B]).await;
    }
    assert_eq!(kinds(&core).len(), 1, "sleeping is not leaving");

    // the Realme leaves the Wi-Fi: the bridge still lists it (it forgets after 20 min) but ARP goes unanswered
    for i in 1..=5u32 {
        tokio::time::advance(Duration::from_secs(15)).await;
        b.lock().knobs.clients = vec![client(A, 300 + 15 * i), client(B, 0)];
        core.tick().await;
        core.meter_tick();
        probe(&mut core, &b, vec![B]).await;
    }
    assert_eq!(kinds(&core), vec![NoticeKind::DeviceJoined, NoticeKind::DeviceLeft]);
    assert_eq!(core.status().notices[1].title, "realme-9 left");
    let a = core.status().devices.iter().find(|d| d.mac == "9e:b1:0d:3c:4e:a7").cloned().unwrap();
    assert!(!a.online, "shown as away in the device list too");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn engine_placement_switch_reopens_the_link_and_is_remembered() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    assert_eq!(core.status().engine_placement, Some(platform::EnginePlacement::Dataplane));
    let opens = |b: &FakeBackend| b.calls().iter().filter(|c| c.starts_with("open_phone_link")).count();
    assert_eq!(opens(&b), 1);
    let r = core.handle(1, Request::SetEnginePlacement { placement: platform::EnginePlacement::Broker }).await;
    assert_eq!(r, Response::Ok);
    assert_eq!(core.status().engine_placement, Some(platform::EnginePlacement::Broker));
    assert_eq!(opens(&b), 2, "link reopened with the new placement");
    assert_eq!(core.status().state, Some(RouterState::Running));
    assert!(b.lock().carrier_enabled, "Internet Sharing untouched");
    // same placement again: nothing happens
    core.handle(1, Request::SetEnginePlacement { placement: platform::EnginePlacement::Broker }).await;
    assert_eq!(opens(&b), 2);
    // restart remembers it
    let core2 = core_with(&b, &dir);
    assert_eq!(core2.status().engine_placement, Some(platform::EnginePlacement::Broker));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn settings_are_validated_applied_live_and_remembered() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    let mut s = core.status().settings.unwrap();
    assert_eq!(s.dns_upstreams, vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)]);
    let opens = |b: &FakeBackend| b.calls().iter().filter(|c| c.starts_with("open_phone_link")).count();

    // invalid: refused, nothing saved
    let mut bad = s.clone();
    bad.lid_cutoff_percent = 5;
    assert_eq!(code(&core.handle(1, Request::SetSettings { settings: bad }).await), Some(ErrorCode::BadRequest));
    assert!(!dir.join("settings.json").exists());

    // DNS: applied live, the Mac's resolver list is re-published, the phone link is NOT reopened
    s.dns_upstreams = vec![Ipv4Addr::new(8, 8, 8, 8)];
    s.daily_data_warning_mb = 2000;
    s.lid_cutoff_percent = 30;
    assert_eq!(core.handle(1, Request::SetSettings { settings: s.clone() }).await, Response::Ok);
    assert_eq!(opens(&b), 1);
    let dns = b.lock().uplinks.last().unwrap().dns.clone();
    assert_eq!(dns[0], Ipv4Addr::new(8, 8, 8, 8), "Mac resolvers follow the setting: {dns:?}");
    assert_eq!(core.status().settings.unwrap(), s);

    // phone: the link is reopened with the new serial
    s.usb_serial = "OTHERPHONE42".into();
    core.handle(1, Request::SetSettings { settings: s.clone() }).await;
    assert!(b.calls().iter().any(|c| c == "open_phone_link(OTHERPHONE42)"));
    assert!(b.lock().carrier_enabled, "Internet Sharing untouched");

    // never-use serials are refused
    let mut v2503 = s.clone();
    v2503.usb_serial = "PHONESERIAL02".into();
    assert_eq!(code(&core.handle(1, Request::SetSettings { settings: v2503 }).await), Some(ErrorCode::BadRequest));
    assert!(!b.calls().iter().any(|c| c.contains("PHONESERIAL02")));

    // restart: remembered
    let core2 = core_with(&b, &dir);
    assert_eq!(core2.status().settings.unwrap(), s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One real presence probe through the broker: start_probe (targets from the bridge list + leases) → the fake
/// backend answers with `answers` → probe_done.
async fn probe(core: &mut Core<FakeBackend, Dp>, b: &FakeBackend, answers: Vec<[u8; 6]>) {
    b.lock().knobs.probe_answers = Some(answers);
    let (tx, mut rx) = mpsc::channel(2);
    core.start_probe(&tx);
    let r = rx.recv().await.unwrap();
    core.probe_done(r);
}

#[tokio::test(start_paused = true)]
async fn nobody_starts_with_ports_or_names_they_never_set() {
    let b = FakeBackend::new();
    // a new install, and one that has seen devices but whose user never saved a setting
    for seen_devices in [false, true] {
        let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
        std::fs::create_dir_all(&dir).unwrap();
        if seen_devices {
            std::fs::write(dir.join("devices.json"), "{}").unwrap();
        }
        let s = core_with(&b, &dir).status().settings.unwrap();
        assert!(s.wired_ports.is_empty() && s.local_names.is_empty(), "devices seen: {seen_devices}");
        assert_eq!(s.usb_serial, "", "automatic phone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A full disk: switching Routing off works, and the user is told that it will not last.
#[tokio::test(start_paused = true)]
async fn a_routing_switch_that_cannot_be_saved_applies_and_says_so() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(dir.join("enabled/in-the-way")).unwrap(); // the file cannot be replaced
    let b = FakeBackend::new();
    let mut core = core_with(&b, &dir);
    for enabled in [true, false] {
        match core.handle(1, Request::SetEnabled { enabled }).await {
            Response::Error { message, .. } => assert!(message.contains("could not be saved"), "{message}"),
            r => panic!("{r:?}"),
        }
        assert_eq!(core.status().enabled, enabled);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes a fully populated Status as the app receives it (for the Swift decoding check) when LANLOOM_STATUS_JSON
/// is set; otherwise just checks it serialises.
#[tokio::test(start_paused = true)]
async fn full_status_json_for_the_app() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(&dir).unwrap();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    b.lock().knobs.clients = vec![platform::LanClient { mac: [2, 0, 0, 0, 0, 1], via: "ap1".into(), idle_secs: 3 }];
    b.lock().knobs.hotspot =
        Some(platform::HotspotSettings { ssid: "lanloom-test".into(), channel: 11, security: "WPA2/WPA3 Personal".into(), sharing_on: true });
    b.lock().knobs.counters.insert("feth0".into(), (1, 1));
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    core.meter_tick();
    let mut st = core.status();
    st.ethernet_ports = vec![platform::EthernetPort {
        ifname: "en11".into(),
        service: "Portncs 100Mbps".into(),
        hardware: "USB 10/100 LAN".into(),
        present: true,
        ipv4: Some((Ipv4Addr::new(192, 168, 5, 2), 16)),
        shared: false,
    }];
    st.phones = vec![platform::UsbPhone { serial: "X".into(), name: "V2437".into(), tethering: true }];
    let json = serde_json::to_string(&Response::Status(st)).unwrap();
    if let Ok(p) = std::env::var("LANLOOM_STATUS_JSON") {
        std::fs::write(p, &json).unwrap();
    }
    assert!(json.contains("\"ethernet_ports\""));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Automatic phone choice: a phone plugged in while no link is open connects within seconds, without waiting
/// for the 60 s safety pass (there is no USB hot-plug event; the broker checks USB every meter tick).
#[tokio::test]
async fn a_phone_plugged_in_later_connects_within_seconds() {
    let env = start(uid()).await;
    env.backend.lock().knobs.usb_phones = Some(vec![]);
    let mut c = Client::connect(&env.ctl).await;
    assert_eq!(c.call(Request::AcquireLease).await, Response::Ok);
    let running = |r: &Response| matches!(r, Response::Status(s) if s.state == Some(RouterState::Running));
    let st = c.call(Request::GetStatus).await;
    assert!(!running(&st), "no phone yet: {st:?}");
    // plug it in
    env.backend.lock().knobs.usb_phones =
        Some(vec![platform::UsbPhone { serial: "FAKEPHONE1".into(), name: "Fake".into(), tethering: true }]);
    let t0 = std::time::Instant::now();
    loop {
        if running(&c.call(Request::GetStatus).await) {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(6), "phone not connected within 6 s");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A device that leaves between reconcile passes goes offline within ~30 s: the meter's 2 s re-feeds of the last
/// pass's bridge snapshot must not make its (old) traffic look new, and the probe round re-reads the bridge.
#[tokio::test(start_paused = true)]
async fn a_device_leaving_between_passes_goes_offline_from_probe_rounds_alone() {
    const A: [u8; 6] = [0x9e, 0xb1, 0x0d, 0x3c, 0x4e, 0xa7];
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let leases = dir.join("dhcpd_leases");
    std::fs::write(&leases, "{\n\tname=realme-9\n\tip_address=192.168.2.19\n\thw_address=1,9e:b1:d:3c:4e:a7\n}\n").unwrap();
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.join("state").to_string_lossy().into();
    cfg.ipc.bootpd_leases = leases.to_string_lossy().into();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let client = |idle: u32| vec![platform::LanClient { mac: A, via: "ap1".into(), idle_secs: idle }];
    b.lock().knobs.clients = client(1);
    let (events, _) = broadcast::channel(8);
    let mut core = Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(PowerFacts::default), events);
    core.handle(1, Request::AcquireLease).await; // one pass: snapshot says "traffic 1 s ago"
    probe(&mut core, &b, vec![A]).await;
    let online = |c: &Core<FakeBackend, Dp>| c.status().devices.iter().find(|d| d.mac == "9e:b1:0d:3c:4e:a7").unwrap().online;
    assert!(online(&core));
    // it leaves; no reconcile pass happens. Meter every 2 s, probe every 10 s; the real bridge entry ages.
    for s in (2..=34u32).step_by(2) {
        tokio::time::advance(Duration::from_secs(2)).await;
        core.meter_tick();
        if s % 10 == 0 {
            b.lock().knobs.clients = client(1 + s);
            probe(&mut core, &b, vec![]).await;
        }
        if s <= 20 {
            assert!(online(&core), "still within the grace window at {s} s");
        }
    }
    assert!(!online(&core), "offline ~25–35 s after leaving, without waiting for a pass");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 26 December: the app went on listing a phone that had been unplugged, and showed one plugged in again half a minute late.
#[tokio::test(start_paused = true)]
async fn the_list_of_phones_follows_the_cable_within_seconds() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    b.lock().knobs.usb_phones = Some(vec![]);
    let mut core = core_with(&b, &dir);
    core.safety_tick().await;
    let listed = |c: &Core<FakeBackend, Dp>| c.status().phones.len();
    let phone = platform::UsbPhone { serial: "FAKEPHONE1".into(), name: "Fake".into(), tethering: false };
    for there in [true, false] {
        b.lock().knobs.usb_phones = Some(if there { vec![phone.clone()] } else { vec![] });
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(2)).await;
            core.meter_tick();
        }
        assert_eq!(listed(&core), usize::from(there), "6 s after the cable moved");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn internet_sharing_switch_validates_ports_and_reports_them() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    core.refresh_phones();
    let st = core.status();
    assert_eq!(st.sharing_ports.len(), 2);
    assert!(st.sharing_ports.iter().any(|p| p.ifname == "en0" && p.wifi && p.shared));
    // only listed ports; at least one while on
    let r = core.handle(1, Request::SetSharing { enabled: true, ports: vec!["en9".into()] }).await;
    assert_eq!(code(&r), Some(ErrorCode::BadRequest));
    let r = core.handle(1, Request::SetSharing { enabled: true, ports: vec![] }).await;
    assert_eq!(code(&r), Some(ErrorCode::BadRequest));
    assert!(!b.calls().iter().any(|c| c.starts_with("set_internet_sharing")));
    // hotspot off, Ethernet only
    let r = core.handle(1, Request::SetSharing { enabled: true, ports: vec!["en11".into()] }).await;
    assert_eq!(code(&r), None, "{r:?}");
    // applied in the background: status says so at once, a second change waits its turn
    assert!(core.status().sharing_applying);
    let r = core.handle(1, Request::SetSharing { enabled: false, ports: vec![] }).await;
    assert_eq!(code(&r), Some(ErrorCode::BadRequest));
    core.finish_sharing().await;
    assert!(!core.status().sharing_applying);
    assert_eq!(core.status().sharing_error, None);
    assert!(b.calls().contains(&"set_internet_sharing(true, en11)".to_string()));
    let st = core.status();
    assert!(st.sharing_ports.iter().any(|p| p.ifname == "en11" && p.shared));
    assert!(st.sharing_ports.iter().any(|p| p.ifname == "en0" && !p.shared));
    // everything off
    let r = core.handle(1, Request::SetSharing { enabled: false, ports: vec![] }).await;
    assert_eq!(code(&r), None);
    core.finish_sharing().await;
    assert_eq!(core.status().sharing_on, Some(false));
    let _ = std::fs::remove_dir_all(dir);
}

/// Every port is offered, so the ones that would harm the network are refused when ticked; an unplugged one may be ticked.
#[tokio::test]
async fn any_port_can_be_ticked_but_not_one_the_internet_comes_from() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let b = FakeBackend::new();
    let port = |ifname: &str, name: &str, present: bool| platform::SharingPort { ifname: ifname.into(), name: name.into(), wifi: false, present, shared: false };
    b.lock().knobs.sharing_ports = Some(vec![port("en13", "UNO Q", true), port("en9", "V2437", true), port("en10", "SZNX LAN 100M", false)]);
    // the phone tethers on en9
    b.lock().knobs.ethernet = vec![platform::EthernetUplink { ifname: "en9".into(), addr: Ipv4Addr::new(10, 1, 2, 3), prefix: 24, shared: false }];
    let mut core = core_with(&b, &dir);
    core.handle(1, Request::AcquireLease).await;
    let r = core.handle(1, Request::SetSharing { enabled: true, ports: vec!["en13".into(), "en9".into()] }).await;
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("tethering phone")), "{r:?}");
    assert!(!b.calls().iter().any(|c| c.starts_with("set_internet_sharing")));
    let r = core.handle(1, Request::SetSharing { enabled: true, ports: vec!["en13".into()] }).await;
    assert_eq!(code(&r), None, "{r:?}");
    core.finish_sharing().await;
    assert!(core.status().sharing_ports.iter().any(|p| p.ifname == "en13" && p.shared));
    // nothing comes up for an unplugged port: that is no error
    b.lock().knobs.sharing_never_back = true;
    for (ports, fine) in [(vec!["en10".to_owned()], true), (vec!["en10".to_owned(), "en13".to_owned()], false)] {
        let r = core.handle(1, Request::SetSharing { enabled: true, ports }).await;
        assert_eq!(code(&r), None, "{r:?}");
        core.finish_sharing().await;
        assert_eq!(core.status().sharing_error.is_none(), fine);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Routing (sharing) off keeps this Mac online through the phone by default; with that setting off, or when the
/// broker shuts down, everything goes, the Mac's own uplink included.
#[tokio::test]
async fn routing_off_keeps_the_mac_online_unless_the_setting_is_off_and_shutdown_removes_all() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.to_string_lossy().into();
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let (events, _) = broadcast::channel(8);
    let mut core = Core::new(Arc::new(b.clone()), Dp, cfg.clone(), Box::new(PowerFacts::default), events);
    assert_eq!(core.handle(1, Request::AcquireLease).await, Response::Ok);
    // Routing off from the start: the phone still carries the Mac
    assert_eq!(core.handle(1, Request::SetEnabled { enabled: false }).await, Response::Ok);
    core.tick().await;
    let st = core.status();
    assert_eq!(st.state, Some(RouterState::Off));
    assert!(st.uplink_installed && !b.lock().carrier_enabled, "{st:?}");
    let fw = b.lock().firewall.clone();
    assert!(fw.as_ref().is_some_and(|p| p.nat.is_none() && p.uplink_guard.as_deref() == Some("feth0")), "guard only: {fw:?}");
    assert!(!b.lock().forwarding, "nothing is forwarded for others");
    // the setting off: the uplink goes too
    let mut s = router_core::settings::Settings::from_config(&cfg, 0);
    s.keep_mac_online = false;
    assert_eq!(core.handle(1, Request::SetSettings { settings: s.clone() }).await, Response::Ok);
    core.tick().await;
    assert!(!core.status().uplink_installed && b.lock().uplinks.is_empty());
    // back on, then a broker shutdown: full teardown
    s.keep_mac_online = true;
    assert_eq!(core.handle(1, Request::SetSettings { settings: s }).await, Response::Ok);
    core.tick().await;
    assert!(core.status().uplink_installed);
    core.sup_mut().begin_shutdown();
    core.sup_mut().step().await;
    assert!(b.lock().uplinks.is_empty(), "shutdown removes the Mac's uplink too");
    let _ = std::fs::remove_dir_all(&dir);
}

/// On battery the Mac is kept awake (and running with the lid closed) only while the Wi-Fi hotspot is used: quiet for
/// the timeout → the awake hold and lid mode go, and a closed lid sleeps. A Wi-Fi device resets the clock, a wired
/// one does not (an always-on server would keep it awake for ever). On power there is no limit. Never a sleep at
/// broker shutdown.
#[tokio::test(start_paused = true)]
async fn battery_idle_releases_the_awake_hold_and_lid_mode_power_never_does() {
    const WIFI: [u8; 6] = [0x9e, 0xb1, 0x0d, 0x3c, 0x4e, 0xa7];
    const WIRED: [u8; 6] = [0xfa, 0x3d, 0xc1, 0x1f, 0xb5, 0x85];
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let leases = dir.join("dhcpd_leases");
    std::fs::write(
        &leases,
        "{\n\tname=realme-9\n\tip_address=192.168.2.19\n\thw_address=1,9e:b1:d:3c:4e:a7\n}\n{\n\tname=debian\n\tip_address=192.168.2.250\n\thw_address=1,fa:3d:c1:1f:b5:85\n}\n",
    )
    .unwrap();
    let mut cfg = Config::default();
    cfg.ipc.state_dir = dir.join("state").to_string_lossy().into();
    cfg.ipc.bootpd_leases = leases.to_string_lossy().into();
    assert_eq!((cfg.power.auto_lid, cfg.power.idle_sleep_minutes), (true, 30), "defaults: automatic, 30 min");
    let b = FakeBackend::new();
    b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
    let power = Arc::new(std::sync::Mutex::new(PowerFacts { battery_percent: Some(80), on_ac: false, ..PowerFacts::default() }));
    let pw = Arc::clone(&power);
    let (events, _) = broadcast::channel(8);
    let mut core = Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(move || *pw.lock().unwrap()), events);
    core.handle(1, Request::AcquireLease).await;
    let wifi = platform::LanClient { mac: WIFI, via: "ap1".into(), idle_secs: 0 };
    let wired = platform::LanClient { mac: WIRED, via: "en11".into(), idle_secs: 0 };
    let awake = |b: &FakeBackend| !b.lock().awake.is_empty();
    let lid = |b: &FakeBackend| b.lock().lid_mode;

    // routing just started on battery: a window for devices to join
    core.tick().await;
    assert!(awake(&b) && lid(&b), "kept awake, lid mode armed while sharing starts");
    // only the wired server for 31 min: it does not count
    b.lock().knobs.clients = vec![wired.clone()];
    for _ in 0..31 {
        tokio::time::advance(Duration::from_secs(60)).await;
        core.tick().await;
        probe(&mut core, &b, vec![WIRED]).await;
    }
    core.tick().await;
    assert!(!awake(&b) && !lid(&b), "quiet hotspot on battery: the Mac may sleep");
    assert!(b.calls().iter().any(|c| c == "sleep_if_lid_closed"), "a closed lid is put to sleep");

    // a phone joins the Wi-Fi hotspot: awake again, and kept while it stays
    b.lock().knobs.clients = vec![wired.clone(), wifi.clone()];
    probe(&mut core, &b, vec![WIRED, WIFI]).await;
    core.tick().await;
    assert!(awake(&b) && lid(&b), "a device on the hotspot keeps it running");
    for _ in 0..45 {
        tokio::time::advance(Duration::from_secs(60)).await;
        probe(&mut core, &b, vec![WIRED, WIFI]).await;
        core.tick().await;
    }
    assert!(awake(&b), "still used after 45 min: no timeout while a device is on it");

    // on power: no limit at all, even with nobody on the hotspot
    power.lock().unwrap().on_ac = true;
    b.lock().knobs.clients = vec![];
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(3600)).await;
        probe(&mut core, &b, vec![]).await;
        core.tick().await;
    }
    assert!(awake(&b) && lid(&b), "on power it keeps running as long as sharing is on");

    // a broker shutdown tears lid mode down but never sleeps the Mac (a restart / shutdown is under way)
    let sleeps = |b: &FakeBackend| b.calls().iter().filter(|c| *c == "sleep_if_lid_closed").count();
    let before = sleeps(&b);
    core.sup_mut().begin_shutdown();
    core.sup_mut().step().await;
    assert!(!lid(&b) && !awake(&b));
    assert_eq!(sleeps(&b), before, "no sleep at shutdown");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The power-cut backup in the broker: a Mac at home on power and on the router's Wi-Fi, Routing off, setting on.
struct Home {
    dir: std::path::PathBuf,
    b: FakeBackend,
    power: Arc<std::sync::Mutex<PowerFacts>>,
    core: Core<FakeBackend, Dp>,
}

impl Home {
    fn cfg(dir: &std::path::Path) -> Config {
        let mut cfg = Config::default();
        cfg.ipc.state_dir = dir.to_string_lossy().into();
        cfg.ipc.bootpd_leases = dir.join("dhcpd_leases").to_string_lossy().into();
        cfg.power.power_cut_backup = true;
        cfg
    }
    fn core(b: &FakeBackend, cfg: Config, power: &Arc<std::sync::Mutex<PowerFacts>>) -> Core<FakeBackend, Dp> {
        let pw = Arc::clone(power);
        let (events, _) = broadcast::channel(8);
        Core::new(Arc::new(b.clone()), Dp, cfg, Box::new(move || *pw.lock().unwrap()), events)
    }
    async fn new(change: impl FnOnce(&mut Config)) -> Self {
        let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("enabled"), "0").unwrap();
        let b = FakeBackend::new();
        let power = Arc::new(std::sync::Mutex::new(PowerFacts { battery_percent: Some(90), on_ac: true, ..PowerFacts::default() }));
        let mut cfg = Self::cfg(&dir);
        change(&mut cfg);
        let core = Self::core(&b, cfg, &power);
        let mut h = Self { dir, b, power, core };
        h.wifi(true);
        h.phone(true);
        h.core.tick().await;
        h
    }
    fn wifi(&self, on: bool) {
        let up = platform::WifiUplink { ifname: "en0".into(), addr: Ipv4Addr::new(192, 168, 1, 23), prefix: 24 };
        self.b.lock().knobs.wifi = on.then_some(up);
    }
    fn phone(&self, on: bool) {
        self.b.lock().knobs.usb_phones = (!on).then(Vec::new);
        self.b.set_phone(if on { FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)) } else { platform::PhoneLinkState::Absent });
    }
    fn ac(&self, on: bool) {
        self.power.lock().unwrap().on_ac = on;
    }
    fn power_cut(&self) {
        self.ac(false);
        self.wifi(false);
    }
    /// Passes every 10 s.
    async fn pass(&mut self, secs: u64) {
        self.core.tick().await;
        for _ in 0..secs / 10 {
            tokio::time::advance(Duration::from_secs(10)).await;
            self.core.tick().await;
        }
    }
    fn view(&self) -> BackupView {
        self.core.status().backup
    }
    fn routing(&self) -> bool {
        self.core.status().enabled && self.b.lock().carrier_enabled
    }
    /// Held awake, lid closed included.
    fn awake(&self) -> bool {
        let s = self.b.lock();
        !s.awake.is_empty() && s.lid_mode
    }
    fn count(&self, call: &str) -> usize {
        self.b.calls().iter().filter(|c| *c == call).count()
    }
    fn persisted(&self) -> String {
        std::fs::read_to_string(self.dir.join("enabled")).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test(start_paused = true)]
async fn power_cut_backup_starts_stays_up_and_ends_by_itself() {
    let mut h = Home::new(|_| {}).await;
    assert_eq!(h.view(), BackupView::Ready);
    assert!(h.awake() && !h.routing(), "awake to notice a cut, sharing nothing");
    h.pass(600).await;
    assert!(!h.routing());

    h.power_cut();
    h.pass(10).await;
    assert!(!h.routing(), "the Wi-Fi may come back");
    h.pass(10).await;
    assert_eq!(h.view(), BackupView::Sharing);
    assert!(h.routing() && h.awake());
    assert_eq!(h.persisted(), "0", "Routing itself stays off for later");
    assert_eq!(h.count("disable_lid_mode"), 0, "a closed Mac is never let to sleep on the way");

    // phones doze for hours (nobody online): it must not sleep, a closed Mac could not be woken by them
    h.pass(2 * 3600).await;
    assert!(h.routing() && h.awake());
    // until the battery cutoff
    h.power.lock().unwrap().battery_percent = Some(20);
    h.pass(10).await;
    assert!(!h.awake());
    h.power.lock().unwrap().battery_percent = Some(21);

    h.ac(true);
    h.pass(170).await;
    assert!(h.routing(), "the router is still booting");
    let sleeps = h.count("sleep_if_lid_closed");
    h.pass(10).await;
    assert!(!h.routing());
    assert!(h.awake(), "or it would sleep through the next cut");
    assert_eq!(h.count("sleep_if_lid_closed"), sleeps);
    h.wifi(true);
    h.pass(10).await;
    assert_eq!(h.view(), BackupView::Ready);
    // and again
    h.power_cut();
    h.pass(20).await;
    assert!(h.routing());
    let told: Vec<_> = h.core.status().notices.iter().map(|n| n.title.clone()).collect();
    let cut = "Power cut: sharing the phone's internet";
    assert_eq!(told.iter().filter(|t| *t == cut).count(), 2, "{told:?}");
    assert_eq!(told.iter().filter(|t| *t == "Power is back").count(), 1, "{told:?}");
}

/// Lid closed all the time: one release of the lid mode puts the Mac to sleep, and it misses what comes next.
#[tokio::test(start_paused = true)]
async fn a_closed_mac_stays_awake_from_one_power_cut_to_the_next() {
    // a blip: the power is back before anything was shared, the router boots
    let mut h = Home::new(|_| {}).await;
    h.power_cut();
    h.pass(10).await;
    h.ac(true);
    h.pass(120).await;
    assert!(h.awake() && !h.routing());
    h.wifi(true);
    h.pass(1200).await;
    // a real one, and a second one before the Mac was back on the Wi-Fi
    h.power_cut();
    h.pass(3600).await;
    assert!(h.routing());
    h.ac(true);
    h.pass(300).await;
    assert!(!h.routing());
    h.ac(false);
    h.pass(20).await;
    assert!(h.routing());
    assert_eq!((h.count("disable_lid_mode"), h.count("sleep_if_lid_closed")), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn power_cut_backup_is_not_fooled() {
    // off by default, and with the setting off the Mac is not held awake
    let mut h = Home::new(|c| c.power.power_cut_backup = false).await;
    assert_eq!(h.view(), BackupView::Off);
    assert!(!h.awake());
    h.power_cut();
    h.pass(600).await;
    assert!(!h.routing());
    // only the charger
    let mut h = Home::new(|_| {}).await;
    h.ac(false);
    h.pass(300).await;
    h.wifi(false); // left the house with it
    h.pass(600).await;
    assert!(!h.routing() && !h.awake());
    // only the Wi-Fi
    let mut h = Home::new(|_| {}).await;
    h.wifi(false);
    h.pass(1200).await;
    assert!(!h.routing() && !h.awake());
    // sharing from Wi-Fi was chosen: there is nothing to fall back to
    let mut h = Home::new(|c| c.phone.uplink_source = router_core::config::UplinkSource::Wifi).await;
    h.power_cut();
    h.pass(600).await;
    assert!(!h.routing());
    // closed, unplugged, opened somewhere else
    let mut h = Home::new(|_| {}).await;
    h.core.on_platform_event(PlatformEvent::Power(PowerEvent::WillSleep { ack: platform::SleepAckToken(1) })).await;
    h.power_cut();
    h.core.on_platform_event(PlatformEvent::Power(PowerEvent::DidWake)).await;
    h.pass(600).await;
    assert!(!h.routing());
}

#[tokio::test(start_paused = true)]
async fn power_cut_backup_waits_for_the_phone_but_not_awake_for_ever() {
    let mut h = Home::new(|c| c.phone.keep_mac_online = false).await;
    h.phone(false);
    h.pass(10).await;
    h.power_cut();
    h.pass(30).await;
    assert_eq!(h.view(), BackupView::WaitingForPhone);
    assert!(h.awake() && !h.routing());
    assert_eq!(h.core.status().notices.last().unwrap().title, "Power cut: the phone is missing");
    h.pass(600).await;
    assert!(!h.awake(), "maybe it is in a bag");
    assert_eq!(h.count("sleep_if_lid_closed"), 1);
    h.phone(true);
    h.pass(0).await;
    assert!(h.routing() && h.awake(), "one pass after the phone is there");
}

#[tokio::test(start_paused = true)]
async fn switching_routing_off_or_quitting_ends_the_backup_for_this_power_cut() {
    for stop in [Request::SetEnabled { enabled: false }, Request::ReleaseLease] {
        let mut h = Home::new(|_| {}).await;
        assert_eq!(h.core.handle(1, Request::AcquireLease).await, Response::Ok);
        h.power_cut();
        h.pass(20).await;
        assert!(h.routing());
        assert_eq!(h.core.handle(1, stop).await, Response::Ok);
        assert!(!h.routing());
        assert_eq!(h.core.handle(1, Request::AcquireLease).await, Response::Ok); // the app opened again
        h.pass(3600).await;
        assert!(!h.routing() && !h.awake(), "stays off");
        h.ac(true);
        h.wifi(true);
        h.pass(10).await;
        assert_eq!(h.view(), BackupView::Ready);
        h.power_cut();
        h.pass(20).await;
        assert!(h.routing(), "the next cut counts again");
    }
    // Routing switched on by hand during the cut: it is the user's from then on
    let mut h = Home::new(|_| {}).await;
    h.core.handle(1, Request::AcquireLease).await;
    h.power_cut();
    h.pass(20).await;
    h.core.handle(1, Request::SetEnabled { enabled: true }).await;
    h.ac(true);
    h.pass(600).await;
    assert!(h.routing());
    assert_eq!(h.count("disable_carrier(TetherSource)"), 0);
}

/// Setting "Turn the hotspot off when there is no internet to share", Routing on.
impl Home {
    async fn following(change: impl FnOnce(&mut Config)) -> Self {
        let mut h = Home::new(|c| {
            c.phone.stop_without_source = true;
            change(c);
        })
        .await;
        h.phone(false);
        h.hotspot(false);
        h.pass(10).await;
        h.core.handle(1, Request::AcquireLease).await;
        assert_eq!(h.core.handle(1, Request::SetEnabled { enabled: true }).await, Response::Ok);
        h
    }
    /// The hotspot is up: it has the Wi-Fi radio.
    fn hotspot(&self, up: bool) {
        {
            let k = &mut self.b.lock().knobs;
            (k.no_bridge, k.sharing_stalled) = (!up, !up); // switched on in System Settings, up or not
        }
        self.wifi(!up);
    }
    fn cable(&self, on: bool) {
        let up = platform::EthernetUplink { ifname: "en11".into(), addr: Ipv4Addr::new(192, 168, 0, 107), prefix: 24, shared: false };
        self.b.lock().knobs.ethernet = if on { vec![up] } else { vec![] };
    }
    fn waits(&self) -> bool {
        let st = self.core.status();
        assert!(!st.waiting_for_source || st.enabled, "Routing stays on for the user");
        st.waiting_for_source && !self.b.lock().carrier_enabled
    }
}

#[tokio::test(start_paused = true)]
async fn the_hotspot_runs_only_while_there_is_internet_to_share() {
    let mut h = Home::following(|c| c.phone.keep_mac_online = false).await;
    assert!(h.waits() && h.awake(), "nothing to share: the Mac stays on its Wi-Fi, and awake to notice a phone");
    h.pass(600).await;
    assert!(h.waits() && h.count("ensure_carrier(TetherSource)") == 0, "its own Wi-Fi is no reason to start: {:?}", h.b.calls());
    // the phone comes, although "keep this Mac online" is off
    h.phone(true);
    h.pass(0).await;
    assert!(h.routing() && !h.waits(), "one pass after the phone is there");
    h.hotspot(true);
    h.pass(300).await;
    // gone for less than a minute, then for good
    h.phone(false);
    h.pass(50).await;
    assert!(h.routing());
    h.phone(true);
    h.pass(20).await;
    h.phone(false);
    h.pass(50).await;
    assert!(h.routing(), "a new minute");
    h.pass(10).await;
    assert!(h.waits() && h.awake());
    assert_eq!(h.core.status().notices.last().unwrap().title, "Hotspot is off: no internet to share");
    h.hotspot(false);
    let starts = h.count("ensure_carrier(TetherSource)");
    h.pass(1800).await;
    assert!(h.waits());
    assert_eq!(h.count("ensure_carrier(TetherSource)"), starts, "back on Wi-Fi: no start and stop in a circle");
    // a cable does it too
    h.cable(true);
    h.pass(0).await;
    assert!(h.routing());
    assert_eq!(h.core.status().active_source.as_deref(), Some("ethernet"));
    h.hotspot(true);
    h.cable(false);
    h.pass(60).await;
    assert!(h.waits());
    // switched off: the hotspot is there for its devices, internet or not
    let settings = router_core::settings::Settings { stop_without_source: false, ..h.core.status().settings.unwrap() };
    assert_eq!(h.core.handle(1, Request::SetSettings { settings: settings.clone() }).await, Response::Ok);
    h.hotspot(true);
    h.pass(1800).await;
    assert!(h.routing() && !h.waits());
    // switched on again while nothing is there: the running hotspot gets its minute
    let settings = router_core::settings::Settings { stop_without_source: true, ..settings };
    h.core.handle(1, Request::SetSettings { settings }).await;
    h.pass(50).await;
    assert!(h.routing());
    h.pass(10).await;
    assert!(h.waits());
    // Routing off is off
    h.core.handle(1, Request::SetEnabled { enabled: false }).await;
    h.phone(true);
    h.pass(300).await;
    assert!(!h.routing() && !h.core.status().waiting_for_source);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_internet_on_battery_a_closed_mac_stays_awake_ten_minutes() {
    let mut h = Home::following(|_| {}).await;
    h.phone(true);
    h.pass(0).await;
    h.hotspot(true);
    h.ac(false);
    h.pass(100).await;
    h.phone(false);
    h.pass(60).await;
    assert!(h.waits() && h.awake());
    assert_eq!(h.count("sleep_if_lid_closed"), 0, "not even for a moment: the phone may be on its way");
    h.pass(590).await;
    assert!(h.awake());
    h.pass(20).await;
    assert!(!h.awake() && h.count("sleep_if_lid_closed") == 1, "maybe it is in a bag");
    h.phone(true);
    h.pass(0).await;
    assert!(h.routing() && h.awake());
}

#[tokio::test(start_paused = true)]
async fn waiting_for_internet_leaves_the_other_ways_to_share_alone() {
    // "Share from" this Mac's Wi-Fi: nothing to wait for
    let h = Home::following(|c| c.phone.uplink_source = router_core::config::UplinkSource::Wifi).await;
    assert!(h.routing() && !h.waits());
    // only wired ports are shared: the Wi-Fi is the source, and no hotspot takes it away
    let mut h = Home::following(|_| {}).await;
    let port = |ifname: &str, wifi: bool| platform::SharingPort { ifname: ifname.into(), name: ifname.into(), wifi, present: true, shared: !wifi };
    h.b.lock().knobs.sharing_ports = Some(vec![port("en0", true), port("en7", false)]);
    h.core.safety_tick().await;
    assert!(h.routing() && !h.waits());
    h.pass(600).await;
    assert!(h.routing());
    h.wifi(false);
    h.pass(60).await;
    assert!(h.waits(), "the Wi-Fi is gone too");
}

#[tokio::test(start_paused = true)]
async fn a_restart_does_not_drop_a_hotspot_whose_phone_comes_right_back() {
    let mut h = Home::following(|_| {}).await;
    h.phone(true);
    h.pass(0).await;
    h.hotspot(true);
    h.pass(60).await;
    // killed: the hotspot is still up, the phone link has to come up again
    let mut cfg = Home::cfg(&h.dir);
    cfg.phone.stop_without_source = true;
    let stops = h.count("disable_carrier(TetherSource)");
    h.phone(false);
    h.core = Home::core(&h.b, cfg.clone(), &h.power);
    h.pass(20).await;
    h.phone(true);
    h.pass(120).await;
    assert!(h.routing());
    assert_eq!(h.count("disable_carrier(TetherSource)"), stops);
    // after a restart of the Mac there is no hotspot yet: nothing starts without a source
    h.phone(false);
    h.hotspot(false);
    h.b.lock().carrier_enabled = false;
    let starts = h.count("ensure_carrier(TetherSource)");
    h.core = Home::core(&h.b, cfg, &h.power);
    h.pass(300).await;
    assert!(h.waits());
    assert_eq!(h.count("ensure_carrier(TetherSource)"), starts);
}

/// Nothing but the phone link itself says that the phone is gone: the minute must end on time, without waiting for the
/// next safety pass.
#[tokio::test(start_paused = true)]
async fn the_event_loop_stops_the_hotspot_on_time() {
    let mut h = Home::following(|_| {}).await;
    h.phone(true);
    h.pass(0).await;
    h.hotspot(true);
    let mut cfg = Home::cfg(&h.dir);
    cfg.phone.stop_without_source = true;
    let core = std::mem::replace(&mut h.core, Home::core(&h.b, cfg.clone(), &h.power));
    let (_tx, rx) = mpsc::channel(8);
    let (_ptx, prx) = mpsc::channel(8);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    tokio::time::sleep(Duration::from_secs(70)).await;
    h.phone(false);
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert!(h.b.lock().carrier_enabled);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!h.b.lock().carrier_enabled, "60 s after the phone went");
    h.phone(true);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(h.b.lock().carrier_enabled, "back within seconds");
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_broker_restart_in_a_power_cut_goes_on_sharing() {
    let mut h = Home::new(|_| {}).await;
    h.power_cut();
    h.pass(60).await;
    assert!(h.routing());
    h.b.lock().calls.clear();
    h.core = Home::core(&h.b, Home::cfg(&h.dir), &h.power);
    h.core.tick().await;
    assert!(h.routing() && h.awake());
    assert_eq!(h.count("recover_from_crash(resume)"), 1, "TetherSource and the wired port are left as they are");
    // the same while the phone is still missing
    let mut w = Home::new(|_| {}).await;
    w.phone(false);
    w.power_cut();
    w.pass(60).await;
    assert_eq!(w.view(), BackupView::WaitingForPhone);
    w.core = Home::core(&w.b, Home::cfg(&w.dir), &w.power);
    w.pass(10).await;
    assert_eq!(w.view(), BackupView::WaitingForPhone);
    w.phone(true);
    w.pass(0).await;
    assert!(w.routing());
    // (marked as sharing at once, not at the next refresh)
    w.phone(false);
    w.core = Home::core(&w.b, Home::cfg(&w.dir), &w.power);
    w.pass(0).await;
    assert!(w.routing());
    // over: the mark goes too, and the next start is an ordinary one
    h.ac(true);
    h.pass(200).await;
    assert!(!h.routing() && !h.dir.join("backup_active").exists());
    // an old mark (the Mac was off for a while) resumes nothing
    std::fs::write(h.dir.join("backup_active"), "sharing").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options().write(true).open(h.dir.join("backup_active")).unwrap().set_modified(old).unwrap();
    h.power_cut();
    h.core = Home::core(&h.b, Home::cfg(&h.dir), &h.power);
    h.pass(600).await;
    assert!(!h.routing());
    assert!(!h.dir.join("backup_active").exists());
}

/// Heat ends standby and sharing alike, but not the short readings that pass by themselves.
#[tokio::test(start_paused = true)]
async fn heat_ends_the_awake_hold_only_when_it_lasts() {
    let mut h = Home::new(|_| {}).await;
    for cut in [false, true] {
        if cut {
            h.power_cut();
            h.pass(20).await;
            assert!(h.routing());
        }
        let sleeps = h.count("sleep_if_lid_closed");
        h.power.lock().unwrap().thermal_critical = true;
        h.pass(240).await;
        assert!(h.awake(), "4 min: the longest reading seen live");
        h.pass(60).await;
        assert!(!h.awake());
        h.pass(120).await;
        assert_eq!(h.count("sleep_if_lid_closed"), sleeps + 1, "put to sleep once");
        h.power.lock().unwrap().thermal_critical = false;
        h.pass(10).await;
        assert!(h.awake());
        // macOS about to act itself: at once
        h.power.lock().unwrap().thermal_emergency = true;
        h.pass(0).await;
        assert!(!h.awake());
        h.power.lock().unwrap().thermal_emergency = false;
        h.pass(0).await;
    }
}

/// The broker's own loop finds the cut from the events alone (its safety pass comes only every 60 s).
#[tokio::test(start_paused = true)]
async fn the_event_loop_starts_and_ends_the_backup_on_time() {
    let mut h = Home::new(|_| {}).await;
    let core = std::mem::replace(&mut h.core, Home::core(&h.b, Home::cfg(&h.dir), &h.power));
    let (_tx, rx) = mpsc::channel(8);
    let (ptx, prx) = mpsc::channel(8);
    let (_sd, sd_rx) = watch::channel(false);
    let task = tokio::spawn(core.run(rx, prx, sd_rx));
    tokio::time::sleep(Duration::from_secs(61)).await;
    h.power_cut();
    ptx.send(PlatformEvent::Power(PowerEvent::BatteryChanged { percent: 90, on_ac: false })).await.unwrap();
    tokio::time::sleep(Duration::from_secs(19)).await;
    assert!(!h.b.lock().carrier_enabled);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(h.b.lock().carrier_enabled, "20 s after the cut");
    h.ac(true);
    ptx.send(PlatformEvent::Power(PowerEvent::BatteryChanged { percent: 89, on_ac: true })).await.unwrap();
    tokio::time::sleep(Duration::from_secs(179)).await;
    assert!(h.b.lock().carrier_enabled);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!h.b.lock().carrier_enabled, "3 min after the power came back");
    task.abort();
}

/// Any local account may open the status socket: a flood of idle connections must neither exhaust the root broker
/// nor lock the app out once they go away.
#[tokio::test]
async fn a_connection_flood_is_capped_and_the_broker_keeps_answering() {
    use tokio::io::AsyncReadExt;
    let e = start(uid()).await;
    let mut flood = Vec::new();
    for _ in 0..(lanloomd::server::MAX_PER_USER + 8) {
        flood.push(tokio::net::UnixStream::connect(&e.status).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // the ones over the cap were closed at once (read returns 0)
    let mut closed = 0;
    for s in flood.iter_mut() {
        let mut b = [0u8; 1];
        if let Ok(Ok(0)) = tokio::time::timeout(Duration::from_millis(20), s.read(&mut b)).await {
            closed += 1;
        }
    }
    assert_eq!(closed, 8, "exactly the connections over the cap are refused");
    // the control socket has its own slots: the app still gets through during the flood
    let mut c = Client::connect(&e.ctl).await;
    assert!(matches!(c.call(Request::GetStatus).await, Response::Status(_)));
    // subscribers that hang up free their slots at once, although no status change comes along
    drop(flood);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut subs = Vec::new();
    for _ in 0..lanloomd::server::MAX_PER_USER {
        let mut s = Client::connect(&e.status).await;
        assert!(matches!(s.call(Request::Subscribe).await, Response::Status(_)));
        subs.push(s);
    }
    let flood = subs;
    // once the flood goes away, the status socket serves again
    drop(flood);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut s = Client::connect(&e.status).await;
    assert!(matches!(s.call(Request::GetStatus).await, Response::Status(_)));
    let _ = std::fs::remove_dir_all(&e.dir);
}

/// Whatever is left of the state files (a full disk, a crash, a bad backup): the broker starts, answers, and does not
/// switch a hotspot on by itself.
#[tokio::test(start_paused = true)]
async fn damaged_state_files_never_stop_the_broker_or_start_routing() {
    let files = ["enabled", "settings.json", "devices.json", "usage.json", "engine_placement", "backup_active", "dhcpd_leases"];
    let junk: [&[u8]; 9] =
        [b"", b"\0", b"{", b"null", b"[]", b"{\"days\":{\"x\":-1},\"dns_upstreams\":7}", b"\xff\xfe\x00\xd8", b"1e999", &[b'9'; 70_000]];
    for file in files {
        for bytes in junk {
            let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("enabled"), "0").unwrap();
            std::fs::write(dir.join(file), bytes).unwrap();
            let b = FakeBackend::new();
            b.set_phone(FakeBackend::phone_up(Ipv4Addr::new(10, 136, 188, 1)));
            let mut cfg = Home::cfg(&dir);
            cfg.power.power_cut_backup = false;
            let mut core = Home::core(&b, cfg, &Arc::default());
            for _ in 0..3 {
                tokio::time::advance(Duration::from_secs(61)).await;
                core.safety_tick().await;
                core.meter_tick();
            }
            let what = format!("{file} = {:?}", String::from_utf8_lossy(&bytes[..bytes.len().min(20)]));
            assert!(!b.lock().carrier_enabled && !core.status().enabled, "{what}: routing started");
            assert_eq!(b.lock().uplinks.len(), 1, "{what}: the Mac is online through the phone");
            let r = core.handle(1, Request::SetEnabled { enabled: true }).await;
            assert!(matches!(r, Response::Ok), "{what}: {r:?}");
            assert_eq!(std::fs::read_to_string(dir.join("enabled")).unwrap(), "1", "{what}");
            assert!(b.lock().carrier_enabled, "{what}: Routing by hand");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// The adapter that once had a PC behind it goes to the router now: it is taken off the list of the hotspot's ports, for
/// good and with a word about it, and cannot be put back while the router is there.
#[tokio::test(start_paused = true)]
async fn a_port_to_the_router_leaves_the_settings() {
    let wired = router_core::settings::WiredPort { ifname: "en11".into(), service_name: "USB LAN".into() };
    let mut h = Home::new(|c| {
        c.lan.wired = vec![router_core::config::WiredConfig {
            ifname: "en11".into(),
            service_name: "USB LAN".into(),
            standalone_addr: (Ipv4Addr::UNSPECIFIED, 0),
            mode: platform::MemberAddrMode::KeepAddrWhileBridged,
        }];
        c.power.power_cut_backup = false;
    })
    .await;
    let ports = |h: &Home| h.core.status().settings.unwrap().wired_ports;
    assert_eq!(ports(&h), std::slice::from_ref(&wired), "nothing behind it: as the user set it");
    let cable = platform::EthernetUplink { ifname: "en11".into(), addr: Ipv4Addr::new(192, 168, 0, 107), prefix: 24, shared: false };
    h.b.lock().knobs.ethernet = vec![cable];
    h.pass(20).await;
    assert!(ports(&h).is_empty());
    let saved: router_core::settings::Settings =
        serde_json::from_slice(&std::fs::read(h.dir.join("settings.json")).unwrap()).unwrap();
    assert!(saved.wired_ports.is_empty(), "after a restart as well");
    let told = h.core.status().notices.iter().filter(|n| n.kind == router_core::notify::NoticeKind::WiredPort).count();
    assert_eq!(told, 1, "once");

    let mut again = saved.clone();
    again.wired_ports = vec![wired];
    let r = h.core.handle(1, Request::SetSettings { settings: again }).await;
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("router")), "{r:?}");
    // the other way to join it to the hotspot: Internet Sharing's own list
    let r = h.core.handle(1, Request::SetSharing { enabled: true, ports: vec!["en0".into(), "en11".into()] }).await;
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("router")), "{r:?}");
    let _ = std::fs::remove_dir_all(&h.dir);
}
