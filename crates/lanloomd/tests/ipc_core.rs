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
    use platform::{PlatformEvent, PowerEvent, SleepAckToken};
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
async fn existing_installs_keep_their_setup_new_installs_start_generic() {
    // existing install: it has run before (devices.json) but never saved settings
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("devices.json"), "{}").unwrap();
    let b = FakeBackend::new();
    let core = core_with(&b, &dir);
    let s = core.status().settings.unwrap();
    assert_eq!(s.wired_ports.len(), 1);
    assert_eq!(s.wired_ports[0].ifname, "en11");
    assert_eq!(s.local_names[0].name, "deb");
    assert!(dir.join("settings.json").exists(), "migrated once, then it is just settings");
    let _ = std::fs::remove_dir_all(&dir);
    // fresh install
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    let core = core_with(&b, &dir);
    let s = core.status().settings.unwrap();
    assert!(s.wired_ports.is_empty() && s.local_names.is_empty());
    assert_eq!(s.usb_serial, "", "automatic phone");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes a fully populated Status as the app receives it (for the Swift decoding check) when LANLOOM_STATUS_JSON
/// is set; otherwise just checks it serialises.
#[tokio::test(start_paused = true)]
async fn full_status_json_for_the_app() {
    let dir = std::env::temp_dir().join(format!("lanloom-core-{}", rand()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("devices.json"), "{}").unwrap(); // migrated settings: wired port + local name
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
    let power = Arc::new(std::sync::Mutex::new(PowerFacts { battery_percent: Some(80), on_ac: false, thermal_critical: false }));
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

/// Any local account may open the status socket: a flood of idle connections must neither exhaust the root broker
/// nor lock the app out once they go away.
#[tokio::test]
async fn a_connection_flood_is_capped_and_the_broker_keeps_answering() {
    use tokio::io::AsyncReadExt;
    let e = start(uid()).await;
    let mut flood = Vec::new();
    for _ in 0..(lanloomd::server::MAX_CONNECTIONS + 8) {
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
    // once the flood goes away, the status socket serves again
    drop(flood);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut s = Client::connect(&e.status).await;
    assert!(matches!(s.call(Request::GetStatus).await, Response::Status(_)));
    let _ = std::fs::remove_dir_all(&e.dir);
}
