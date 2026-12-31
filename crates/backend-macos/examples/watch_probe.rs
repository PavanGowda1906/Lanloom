//! Read-only smoke test of the native watchers (M6): registers for SCDynamicStore / SCPreferences / power /
//! clamshell / battery / thermal notifications and prints every event for SECS seconds. Changes nothing (sleep is
//! never vetoed; a sleep during the run is acknowledged within 100 ms like the broker does).
//!
//!   watch_probe [SECS=20]

#[cfg(target_os = "macos")]
fn main() {
    use backend_macos::mac::{events, watch};
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20);
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime: {e}");
            std::process::exit(1);
        }
    };
    let (b, ac) = watch::battery();
    println!(
        "now: battery {:?}% on_ac {ac}; thermal level {} (serious {}); clamshell closed {:?}",
        b,
        watch::thermal_level(),
        events::thermal_serious(watch::thermal_level()),
        watch::clamshell_closed()
    );
    println!("lid closing sleeps the Mac: {:?}; user idle {:?}", watch::clamshell_causes_sleep(), watch::user_idle());
    rt.block_on(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let ack = watch::start(tx, vec!["en11".into()], "en0".into());
        let t0 = std::time::Instant::now();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(secs));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                e = rx.recv() => match e {
                    Some(e) => {
                        println!("[{:>7.3}s] {e:?}", t0.elapsed().as_secs_f64());
                        if let platform::PlatformEvent::Power(platform::PowerEvent::WillSleep { ack: a }) = e {
                            ack.ack(a.0);
                        }
                    }
                    None => break,
                },
                _ = &mut deadline => break,
            }
        }
    });
    println!("done");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
