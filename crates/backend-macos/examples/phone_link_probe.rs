//! Morning probes for the V2437 (PLAN.md M2R). Built overnight, **not run** overnight.
//!
//!   phone_link_probe list    [SERIAL]          read-only IORegistry scan; opens nothing (T-R2)
//!   phone_link_probe tr0     [SERIAL]          open + claim the RNDIS comm interface for an instant, release (T-R0;
//!                                              run as `sudo -u nobody`)
//!   phone_link_probe setup   [SERIAL]          claim RNDIS comm+data, INITIALIZE/QUERY MAC/SET filter, count bulk-IN
//!                                              transfers for 5 s, release. No feth, no network changes.
//!   phone_link_probe bringup [SERIAL] [SECS]   ROOT. Full engine: feth pair + BPF + in-engine DHCP + blink recovery.
//!                                              Never touches the default route or DNS. Prints every state change.
//!                                              Ctrl+C / SIGTERM / SIGHUP or SECS (default 300) → destroys the feth
//!                                              pair (T-R3/T-R4).
//!   phone_link_probe online  [SERIAL]          ROOT. bringup + make the phone link the Mac's main internet (browser,
//!                                              apps) via a dynamic-store service with OverridePrimary (nothing in
//!                                              System Settings; gone on reboot). DNS 1.1.1.1, 9.9.9.9, then the
//!                                              phone's. Ctrl+C → main internet back to Wi-Fi/as before.
//!   phone_link_probe sweep                     ROOT. Destroy a stale pair recorded in the probe journal (only ours).
//!
//! Output never decides teardown: stdout/stderr may be a pipe whose reader died with the same Ctrl+C (2026-12-08
//! leak: `println!` panicked on EPIPE before `close()`), so these shadow the std macros and drop write errors, and
//! the link is closed before anything is printed about it.

macro_rules! println {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}
macro_rules! eprintln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

#[cfg(target_os = "macos")]
fn main() {
    use std::process::exit;
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("list");
    let serial = args.get(2).cloned().or_else(|| std::env::var("LANLOOM_PHONE_SERIAL").ok()).unwrap_or_default();
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime: {e}");
            exit(1);
        }
    };
    let code = match cmd {
        "list" => list(&serial),
        "tr0" => rt.block_on(async {
            let uid = unsafe { libc::geteuid() };
            match backend_macos::phone_link::usb::probe_claim(&serial).await {
                Ok(m) => {
                    println!("T-R0 PASS (euid {uid}): {m}");
                    0
                }
                Err(e) => {
                    println!("T-R0 FAIL (euid {uid}): {e}");
                    1
                }
            }
        }),
        "setup" => rt.block_on(setup(&serial)),
        "bringup" => {
            let secs = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(300u64);
            rt.block_on(bringup(&serial, secs, false))
        }
        "online" => rt.block_on(bringup(&serial, 12 * 3600, true)),
        "sweep" => {
            if unsafe { libc::geteuid() } != 0 {
                eprintln!("sweep needs root");
                1
            } else {
                match sweep_all() {
                    Ok(true) => {
                        println!("swept a stale feth pair");
                        0
                    }
                    Ok(false) => {
                        println!("nothing to sweep");
                        0
                    }
                    Err(e) => {
                        println!("sweep: {e}");
                        1
                    }
                }
            }
        }
        other => {
            eprintln!("unknown command {other:?}: list | tr0 | setup | bringup | sweep");
            2
        }
    };
    exit(code);
}

#[cfg(target_os = "macos")]
fn list(pin: &str) -> i32 {
    use backend_macos::phone_link::discover;
    let seen = match discover::scan(pin) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nusb list_devices: {e}");
            return 1;
        }
    };
    println!("pinned serial: {pin}  (read-only scan; no device opened)");
    for s in &seen {
        let verdict = match &s.verdict {
            Ok(c) => format!(
                "CANDIDATE comm_if={} data_if={} loc={:#010x} held by: {}",
                c.comm_interface,
                c.data_interface,
                c.location_id,
                backend_macos::phone_link::owner::exclusive_owner(s.registry_entry_id, c.comm_interface)
                    .map_or_else(|| "nobody".into(), |h| h.shown)
            ),
            Err(e) => format!("skip: {e:?}"),
        };
        println!(
            "{:04x}:{:04x} serial={:<18} adb_if={:<5} {:<28} {}",
            s.vendor_id,
            s.product_id,
            s.serial.as_deref().unwrap_or("-"),
            s.has_adb_interface,
            s.product.as_deref().unwrap_or("-"),
            verdict
        );
    }
    println!("candidates: {}", seen.iter().filter(|s| s.verdict.is_ok()).count());
    0
}

#[cfg(target_os = "macos")]
async fn setup(serial: &str) -> i32 {
    use backend_macos::phone_link::control::Control;
    use backend_macos::phone_link::engine::{BulkIn, DeviceSource, SourceEvent};
    use backend_macos::phone_link::usb::NusbSource;
    let mut src = NusbSource::new(serial);
    let s = match tokio::time::timeout(std::time::Duration::from_secs(10), src.next()).await {
        Ok(SourceEvent::Attached(s)) => s,
        Ok(SourceEvent::TetheringOff) => {
            println!("phone present but USB tethering is OFF");
            return 1;
        }
        Ok(SourceEvent::Absent) => {
            println!("phone {serial} not found");
            return 1;
        }
        Ok(SourceEvent::InUse(by)) => {
            println!("phone {serial} is in use by {by}: quit that program first");
            return 1;
        }
        Err(_) => {
            println!("timed out opening {serial}");
            return 1;
        }
    };
    let mut rx = s.rx;
    let mut ctl = Control::new(s.ctl);
    match ctl.initialize().await {
        Ok(info) => println!(
            "RNDIS OK: max_transfer={} max_packets={} alignment={} device_mac={:02x?} indications={:x?}",
            info.max_transfer, info.max_packets_per_transfer, info.alignment, info.device_mac, ctl.indications
        ),
        Err(e) => {
            println!("RNDIS init FAILED: {e}");
            return 1;
        }
    }
    let (mut transfers, mut frames) = (0u32, 0u32);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while let Ok(Ok(buf)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        transfers += 1;
        frames += backend_macos::phone_link::rndis::packets(&buf).filter(|p| p.is_ok()).count() as u32;
    }
    println!("bulk IN in 5 s: {transfers} transfers, {frames} frames (released on exit)");
    0
}

#[cfg(target_os = "macos")]
async fn bringup(serial: &str, secs: u64, online: bool) -> i32 {
    use backend_macos::mac::sc;
    use backend_macos::phone_link::host::MacPhoneLink;
    use platform::{PhoneLinkState, UplinkSpec};
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("bringup needs root (feth + BPF): sudo …");
        return 1;
    }
    let state_dir = "/tmp/lanloom-probe";
    if online && sc::withdraw_uplink() {
        println!("removed a leftover phone-internet setting from an earlier run");
    }
    match sweep_all() {
        Ok(true) => println!("swept a stale feth pair from a previous run"),
        Ok(false) => {}
        Err(e) => println!("sweep: {e}"),
    }
    let spec = platform::PhoneLinkSpec::new(serial);
    let link = match MacPhoneLink::open(&spec, state_dir) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("open phone link: {e}");
            return 1;
        }
    };
    println!("feth host side: {}  (default route untouched; test with: curl --interface {} …)", link.ifname(), link.ifname());
    let mut st = link.state();
    let t0 = std::time::Instant::now();
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(secs));
    tokio::pin!(deadline);
    // SIGTERM/SIGHUP too, so a wrapper's trap (or a closed terminal) still destroys the feth pair.
    use tokio::signal::unix::{SignalKind, signal};
    let (mut term, mut hup) = match (signal(SignalKind::terminate()), signal(SignalKind::hangup())) {
        (Ok(t), Ok(h)) => (t, h),
        _ => {
            let _ = link.close().await;
            eprintln!("signal handlers unavailable");
            return 1;
        }
    };
    let mut why = "";
    loop {
        tokio::select! {
            r = st.changed() => {
                if r.is_err() { break; }
                let cur = st.borrow().clone();
                println!("[{:>8.3}s @{}] {:?}", t0.elapsed().as_secs_f64(), wall(), cur);
                if online {
                    match &cur {
                        PhoneLinkState::Up { ifname, addr, prefix, gateway, dns, .. } => {
                            let mut servers = vec![std::net::Ipv4Addr::new(1, 1, 1, 1), std::net::Ipv4Addr::new(9, 9, 9, 9)];
                            for d in dns {
                                if !servers.contains(d) {
                                    servers.push(*d);
                                }
                            }
                            let spec = UplinkSpec {
                                ifname: ifname.clone(), addr: *addr, prefix: *prefix, gateway: *gateway,
                                dns: servers, make_primary: true,
                            };
                            if sc::publish_uplink(&spec) {
                                println!(">>> PHONE INTERNET ON: the Mac's browser and apps now use the USB link. Ctrl+C to stop.");
                            } else {
                                println!(">>> could not make the phone link the main internet (SCDynamicStore)");
                            }
                        }
                        PhoneLinkState::Holding { .. } => println!(">>> phone USB blinked; holding the connection…"),
                        _ => {
                            sc::withdraw_uplink();
                            println!(">>> phone internet unavailable (tethering off / unplugged); the Mac falls back to Wi-Fi");
                        }
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => { why = "Ctrl+C"; break; }
            _ = term.recv() => { why = "SIGTERM"; break; }
            _ = hup.recv() => { why = "SIGHUP"; break; }
            _ = &mut deadline => { why = "time limit reached"; break; }
        }
    }
    // Teardown first, report after (see the module note).
    if online {
        sc::withdraw_uplink();
    }
    let closed = link.close().await;
    println!("{why}");
    if online {
        println!(">>> PHONE INTERNET OFF: the Mac's main internet is back to how it was");
    }
    match closed {
        Ok(()) => println!("closed: feth pair destroyed, address removed"),
        Err(e) => println!("close: {e} (run `phone_link_probe sweep` to retry)"),
    }
    0
}

/// Wall-clock HH:MM:SS.mmm (local offset not applied: UTC) for correlating with the wrapper's ping log.
#[cfg(target_os = "macos")]
fn wall() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}.{:03}Z", (s / 3600) % 24, (s / 60) % 60, s % 60, d.subsec_millis())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("macOS only");
}

/// The probe's journal dir, plus the one used before the Lanloom rename (a pair leaked there is swept once).
#[cfg(target_os = "macos")]
const STATE_DIRS: [&str; 2] = ["/tmp/lanloom-probe", "/tmp/omni-router-probe"];

#[cfg(target_os = "macos")]
fn sweep_all() -> std::io::Result<bool> {
    let mut any = false;
    for d in STATE_DIRS {
        any |= backend_macos::phone_link::host::sweep_stale(d)?;
    }
    Ok(any)
}
