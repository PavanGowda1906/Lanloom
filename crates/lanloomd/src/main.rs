//! lanloomd: the privileged broker (launchd daemon, root). PLAN.md §2.2.
//!
//!   lanloomd [--config /Library/Application Support/Lanloom/config.toml]
//!   lanloomd --verify-power [--config …]   revert a journaled `disablesleep` if the broker is gone (every 10 min)
//!   lanloomd --status [--config …]         print one status line from the running broker (any user)
//!   lanloomd --check-config --config …     can this version use that file? Changes nothing (scripts/install.sh)
//!
//! Without a config file the defaults (this Mac, PLAN.md) are used. `LANLOOM_DEV=1` allows running as a normal user
//! (IPC/state paths should then point somewhere writable via the config).

#[cfg(target_os = "macos")]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    use std::sync::Arc;

    use backend_macos::MacBackend;
    use lanloomd::auth::{Authorizer, console_uid, mac::MacAuthorizer};
    use lanloomd::core::Core;
    use lanloomd::dpctl::DataplaneProc;
    use lanloomd::server::{ServerCtx, serve};
    use platform::PlatformBackend;
    use router_core::config::Config;
    use router_core::lid::PowerFacts;
    use tokio::sync::{broadcast, mpsc, watch};

    let args: Vec<String> = std::env::args().collect();
    // Logs go to stderr (launchd: /var/log/lanloomd.log); `--status` keeps stdout to its one line and stays quiet.
    let default_filter = if args.iter().any(|a| a == "--status") { "error" } else { "info" };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| default_filter.into()))
        .try_init();
    let path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1).cloned())
        .unwrap_or_else(|| "/Library/Application Support/Lanloom/config.toml".into());
    let check_only = args.iter().any(|a| a == "--check-config");
    let cfg = if std::path::Path::new(&path).exists() {
        match Config::load(std::path::Path::new(&path)) {
            Ok(c) => c,
            // The crash guard has to work just then: this config is why no broker is running.
            Err(e) if args.iter().any(|a| a == "--verify-power") => {
                tracing::warn!("config {path}: {e}; checking with the defaults");
                Config::default()
            }
            Err(e) => {
                eprintln!("config {path}: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        if check_only {
            eprintln!("config {path}: no such file");
            return ExitCode::from(2);
        }
        tracing::warn!("no config at {path}; using defaults");
        Config::default()
    };
    if check_only {
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--status") {
        // Read-only, any user: one status line from the running broker (scripts/router.sh polls this).
        return match lanloomd::fetch_status(&cfg.ipc.status_socket) {
            Ok(s) => {
                println!("{}", lanloomd::status_line(&s));
                ExitCode::SUCCESS
            }
            Err(e) => {
                println!("broker not reachable on {}: {e}", cfg.ipc.status_socket);
                ExitCode::from(3)
            }
        };
    }
    if args.iter().any(|a| a == "--verify-power") {
        // Crash guard for lid-closed mode (dev.lanloom.verify-power, every 10 min).
        let journal = std::path::Path::new(&cfg.ipc.state_dir).join("lid.journal").exists();
        let alive = lanloomd::broker_alive(&cfg.ipc.status_socket);
        if !lanloomd::should_revert_power(journal, alive) {
            return ExitCode::SUCCESS;
        }
        tracing::warn!("lid-closed mode journaled but the broker is gone: reverting disablesleep");
        let b = MacBackend::new(cfg.ipc.state_dir.clone());
        return match b.disable_lid_mode().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("verify-power: {e}");
                ExitCode::from(1)
            }
        };
    }
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 && std::env::var("LANLOOM_DEV").as_deref() != Ok("1") {
        eprintln!("lanloomd must run as root (launchd daemon); set LANLOOM_DEV=1 for unprivileged IPC development");
        return ExitCode::from(1);
    }
    // SAFETY: as above.
    if unsafe { libc::geteuid() } == 0 {
        lanloomd::make_private(&cfg.ipc.state_dir, lanloomd::LOG_PATH);
    }
    // A thread of its own: copying a long log must not hold up the router.
    std::thread::spawn(|| {
        use std::os::fd::AsFd;
        let Ok(log) = std::io::stderr().as_fd().try_clone_to_owned().map(std::fs::File::from) else { return };
        loop {
            if let Err(e) = lanloomd::trim_log(&log, std::path::Path::new(lanloomd::LOG_PATH), lanloomd::MAX_LOG) {
                tracing::debug!("trimming the log: {e}");
            }
            std::thread::sleep(std::time::Duration::from_secs(600));
        }
    });

    let backend = Arc::new(
        MacBackend::new(cfg.ipc.state_dir.clone())
            .with_watch_ifnames(cfg.lan.wired.iter().map(|w| w.ifname.clone()).collect())
            .with_never_use(cfg.phone.never_use.clone()),
    );
    let (events, _) = broadcast::channel(32);
    let (core_tx, core_rx) = mpsc::channel(64);
    let auth: Arc<dyn Authorizer> = Arc::new(MacAuthorizer {
        requirement: cfg.ipc.client_requirement.clone(),
        require_signature: cfg.ipc.require_signature,
    });
    let ctl = match lanloomd::bind_socket(&cfg.ipc.ctl_socket, 0o600, console_uid()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind {}: {e}", cfg.ipc.ctl_socket);
            return ExitCode::from(1);
        }
    };
    let status = match lanloomd::bind_socket(&cfg.ipc.status_socket, 0o666, None) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind {}: {e}", cfg.ipc.status_socket);
            return ExitCode::from(1);
        }
    };
    // Keep ctl.sock owned by the console user (bound as root's when the broker starts before login, e.g. at boot).
    let ctl_path = cfg.ipc.ctl_socket.clone();
    tokio::spawn(async move {
        use std::os::unix::fs::MetadataExt;
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        let mut warned = None;
        loop {
            tick.tick().await;
            let Ok(m) = std::fs::metadata(&ctl_path) else { continue };
            if let Some(uid) = lanloomd::ctl_owner_update(m.uid(), console_uid()) {
                match lanloomd::chown_path(&ctl_path, uid) {
                    Ok(()) => tracing::info!("control socket handed to console user uid {uid}"),
                    Err(e) if warned != Some(uid) => {
                        warned = Some(uid);
                        tracing::warn!("chown {ctl_path} to uid {uid}: {e}");
                    }
                    Err(_) => {}
                }
            }
        }
    });
    tokio::spawn(serve(ctl, ServerCtx { readonly: false, auth: Arc::clone(&auth), core: core_tx.clone(), events: events.clone() }));
    tokio::spawn(serve(status, ServerCtx { readonly: true, auth, core: core_tx, events: events.clone() }));

    let platform_events = backend.subscribe();
    let pb = Arc::clone(&backend);
    let power = Box::new(move || {
        let f = pb.power_facts();
        PowerFacts {
            battery_percent: f.battery_percent,
            on_ac: f.on_ac,
            thermal_critical: f.thermal_critical,
            thermal_emergency: f.thermal_emergency,
        }
    });
    let (sd_tx, sd_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => return,
        };
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        sd_tx.send_replace(true);
    });
    tracing::info!("lanloomd up: ctl={} status={}", cfg.ipc.ctl_socket, cfg.ipc.status_socket);
    let dp = DataplaneProc::new(cfg.clone());
    Core::new(backend, dp, cfg, power, events).run(core_rx, platform_events, sd_rx).await;
    ExitCode::SUCCESS
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("lanloomd: v1 targets macOS; Linux/Windows backends are stubs (PLAN.md M9/M10)");
    std::process::exit(1);
}
