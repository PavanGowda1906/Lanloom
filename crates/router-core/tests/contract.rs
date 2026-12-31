//! The app (Swift) and the broker (Rust) must understand each other: a message the app cannot read leaves it blind.
//! Both sides check the same two files. `from-service.json`: messages as the broker writes them (this test compares; the
//! app's tests read them). `to-service.json`: requests as the app writes them (the app's tests compare; this test reads
//! them). After a wanted change of a message: `UPDATE_CONTRACT=1 cargo test -p router-core --test contract`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::Ipv4Addr;
use std::path::PathBuf;

use router_core::backup::BackupView;
use router_core::faults::{Fault, RouterState};
use router_core::hotspot::HotspotView;
use router_core::ipc::*;
use router_core::notify::{Notice, NoticeKind};
use router_core::settings::Settings;

fn file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../macos/Lanloom/Tests/LanloomTests/Contract").join(name)
}

/// One of each. The match has no `_`: a new fault does not compile until it is added here, and so to the app.
fn faults() -> Vec<Fault> {
    use Fault::*;
    let text = || "detail \"x\"".to_owned();
    let all = vec![
        PhoneAbsent, PhoneTetheringOff, PhoneLinkHolding, PhoneInUse("AndroidTether (pid 526)".into()), PhoneLinkError(text()),
        PhoneNoInternet, CarrierMissing, SharingOff, SharingNeedsReselect, SharingStarting, SharingNoPorts, SharingPausedForWifi,
        MemberMissing("en11".into()), AliasMissing, DnsPortBusy(4242), FirewallTampered, FirewallHooksMissing, BatteryCutoff,
        ThermalRevert, VpnActive, NoWifiUplink, NoEthernetUplink, BackendError(text()),
    ];
    for f in &all {
        match f {
            PhoneAbsent | PhoneTetheringOff | PhoneLinkHolding | PhoneInUse(_) | PhoneLinkError(_) | PhoneNoInternet
            | CarrierMissing | SharingOff | SharingNeedsReselect | SharingStarting | SharingNoPorts | SharingPausedForWifi
            | MemberMissing(_) | AliasMissing | DnsPortBusy(_) | FirewallTampered | FirewallHooksMissing | BatteryCutoff
            | ThermalRevert | VpnActive | NoWifiUplink | NoEthernetUplink | BackendError(_) => {}
        }
    }
    all
}

/// Everything filled in, with the largest numbers.
fn full() -> Status {
    let device = |n: u8, online: bool, blocked: bool| DeviceView {
        mac: format!("02:00:00:00:00:{n:02x}"),
        name: format!("Device {n} \u{1F6F0}"),
        announced_name: n.is_multiple_of(2).then(|| format!("device-{n}")),
        custom_name: n % 2 == 1,
        ip: online.then(|| format!("192.168.2.{n}")),
        online,
        idle_secs: if online { u32::from(n) * 50 } else { u32::MAX },
        wired: n == 4,
        blocked,
    };
    Status {
        state: Some(RouterState::Running),
        faults: vec![],
        enabled: true,
        lease_held: true,
        lid_mode: true,
        airdrop_paused: true,
        active_source: Some("phone".into()),
        sharing_ports: vec![
            platform::SharingPort { ifname: "en0".into(), name: "Wi-Fi".into(), wifi: true, present: true, shared: true },
            platform::SharingPort { ifname: "en11".into(), name: "USB 10/100 LAN".into(), wifi: false, present: false, shared: false },
        ],
        sharing_on: Some(true),
        sharing_applying: true,
        sharing_error: Some("Internet Sharing did not start".into()),
        phone: Some(PhoneStatus { ifname: "feth0".into(), addr: "10.136.188.1".into(), gateway: "10.136.188.61".into(), holding: false }),
        uplink_installed: true,
        firewall_applied: true,
        dns_running: true,
        seq: u64::MAX,
        power: Some(PowerView { battery_percent: Some(79), on_ac: false, thermal_critical: true, cutoff_percent: 20 }),
        lan: Some(LanView {
            bridge_present: true,
            ap_active: true,
            members: vec!["ap1".into(), "en11".into()],
            wired: vec![WiredView { ifname: "en11".into(), bridged: true, present: true }],
        }),
        vpn_active: true,
        dataplane_restarts: u32::MAX,
        devices: vec![device(2, true, false), device(3, true, true), device(4, false, false)],
        hotspot: Some(HotspotView { ssid: "example".into(), channel: 149, security: "WPA2/WPA3 Personal".into(), sharing_on: true }),
        traffic: Some(TrafficView {
            mobile_down_bps: 23_400_000,
            mobile_up_bps: 1_100_000,
            hotspot_down_bps: 999,
            hotspot_up_bps: 640_000,
            today_mobile_bytes: 1_234_567_890,
            today_hotspot_bytes: 987_654_321,
            month_mobile_bytes: u64::MAX,
            days: vec![DayView { date: "2026-12-26".into(), mobile_bytes: 1_234_567_890, hotspot_bytes: 987_654_321 }],
        }),
        settings: Some(Settings { usb_serial: "PHONESERIAL01".into(), power_cut_backup: true, stop_without_source: true, ..Settings::default() }),
        phones: vec![platform::UsbPhone { serial: "PHONESERIAL01".into(), name: "Example Phone".into(), tethering: true }],
        phone_name: Some("Example Phone".into()),
        ethernet_ports: vec![
            platform::EthernetPort { ifname: "en11".into(), service: "LAN".into(), hardware: "USB 10/100 LAN".into(), present: true, ipv4: Some((Ipv4Addr::new(192, 168, 2, 1), 24)), shared: false },
            platform::EthernetPort { ifname: "en12".into(), service: "LAN 2".into(), hardware: "USB 10/100 LAN".into(), present: false, ipv4: None, shared: false },
        ],
        engine_placement: Some(platform::EnginePlacement::Dataplane),
        notices: vec![Notice { id: 1_798_000_000_000_000, kind: NoticeKind::PhoneNoInternet, title: "Title".into(), body: "Body".into() }],
        backup: BackupView::Sharing,
        waiting_for_source: true,
    }
}

fn from_service() -> Vec<Response> {
    let mut v = vec![Response::Hello { version: PROTOCOL_VERSION }, Response::Ok];
    v.push(Response::Status(Status::default()));
    v.push(Response::Status(full()));
    v.push(Response::Status(full().redacted()));
    for state in [None, Some(RouterState::Off), Some(RouterState::Starting), Some(RouterState::Stopping), Some(RouterState::Degraded(faults()))] {
        v.push(Response::Event(Status { state, faults: faults(), ..Status::default() }));
    }
    for backup in [BackupView::Off, BackupView::NotReady, BackupView::Ready, BackupView::WaitingForPhone, BackupView::Sharing] {
        v.push(Response::Event(Status { backup, ..full() }));
    }
    use ErrorCode::*;
    for code in [BadRequest, Unauthorized, ReadOnly, RateLimited, LeaseHeld, NotLeaseHolder, NotConfirmed, Internal] {
        v.push(Response::Error { code, message: "why \"it\" failed".into() });
    }
    v
}

#[test]
fn the_app_is_tested_with_what_the_broker_really_sends() {
    let now = serde_json::to_string_pretty(&from_service()).unwrap() + "\n";
    let path = file("from-service.json");
    if std::env::var_os("UPDATE_CONTRACT").is_some() {
        std::fs::write(&path, &now).unwrap();
    }
    let saved = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(saved == now, "messages to the app changed: check the app (Protocol.swift), then UPDATE_CONTRACT=1 (see the top of this file)");
}

#[test]
fn the_broker_reads_every_request_the_app_writes() {
    let text = std::fs::read_to_string(file("to-service.json")).expect("written by the app's tests: UPDATE_CONTRACT=1 swift test");
    let list: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    let mut ops = std::collections::BTreeSet::new();
    for v in &list {
        let r: Request = serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{v}: {e}"));
        ops.insert(v["op"].as_str().unwrap().to_owned());
        if let Request::SetSettings { settings } = &r {
            // a setting the app forgets to send would silently go back to its default
            let (sent, full) = (v["settings"].as_object().unwrap(), serde_json::to_value(settings).unwrap());
            for key in full.as_object().unwrap().keys() {
                assert!(sent.contains_key(key), "the app does not send the setting \"{key}\"");
            }
        }
    }
    assert_eq!(ops.len(), 16, "one of each: {ops:?}");
}
