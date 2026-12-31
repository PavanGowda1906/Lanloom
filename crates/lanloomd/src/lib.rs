//! lanloomd library: everything testable without root (core loop, IPC server, fd passing, authorization).

//! Unix only (the Windows broker is a single service process, PLAN.md §2.4 / M10).
#![cfg(unix)]

pub mod auth;
pub mod core;
pub mod dpctl;
pub mod fdpass;
pub mod server;

/// `lanloomd --verify-power` (every 10 min via `dev.lanloom.verify-power`): lid-closed mode sets `disablesleep`, which
/// survives a broker crash. Revert it only when *we* set it (the journal exists) and the broker is gone; otherwise
/// never touch the user's power settings.
pub fn should_revert_power(lid_journal_exists: bool, broker_alive: bool) -> bool {
    lid_journal_exists && !broker_alive
}

/// One human line for `lanloomd --status` (scripts poll it; no root needed: status.sock is read-only for all).
pub fn status_line(s: &router_core::ipc::Status) -> String {
    use router_core::faults::RouterState;
    let state = match &s.state {
        Some(RouterState::Off) | None => "off",
        Some(RouterState::Starting) => "starting",
        Some(RouterState::Running) => "running",
        Some(RouterState::Degraded(_)) => "degraded",
        Some(RouterState::Stopping) => "stopping",
    };
    let phone = match &s.phone {
        Some(p) if p.holding => format!("{} holding", p.ifname),
        Some(p) => format!("{} {} gw {}", p.ifname, p.addr, p.gateway),
        None => "-".into(),
    };
    let lan = match &s.lan {
        Some(l) if l.bridge_present => {
            let wired: Vec<String> =
                l.wired
                    .iter()
                    .map(|w| {
                        let st = if !w.present { "unplugged" } else if w.bridged { "bridged" } else { "standalone" };
                        format!("{}:{st}", w.ifname)
                    })
                    .collect();
            format!("bridge up, ap {}, {}", if l.ap_active { "on" } else { "off" }, wired.join(" "))
        }
        Some(_) => "sharing off".into(),
        None => "-".into(),
    };
    let faults: Vec<String> = s.faults.iter().map(|f| format!("{f:?}")).collect();
    // "unreadable": the broker has no Full Disk Access (Hotspot Settings needs it)
    let hotspot = s.hotspot.as_ref().map_or_else(|| "unreadable".to_owned(), |h| format!("{:?} ch {}", h.ssid, h.channel));
    format!(
        "state={state} routing={} lease={} phone=[{phone}] mac_uplink={} source={} nat={} dns={} lan=[{lan}] hotspot=[{hotspot}] devices={}/{} blocked={} lid={} faults=[{}]",
        if s.enabled { "on" } else { "off" },
        if s.lease_held { "held" } else { "none" },
        if s.uplink_installed { "phone" } else { "as-before" },
        s.active_source.as_deref().unwrap_or("-"),
        if s.firewall_applied { "on" } else { "off" },
        if s.dns_running { "on" } else { "off" },
        s.devices.iter().filter(|d| d.online).count(),
        s.devices.len(),
        s.devices.iter().filter(|d| d.blocked).count(),
        if s.lid_mode { "on" } else { "off" },
        faults.join(", ")
    )
}

/// One `GetStatus` round trip on the status socket.
pub fn fetch_status(status_socket: &str) -> std::io::Result<router_core::ipc::Status> {
    use router_core::ipc::{Decoder, Request, Response, encode};
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(status_socket)?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    s.write_all(&encode(&Request::GetStatus).map_err(std::io::Error::other)?)?;
    let mut d = Decoder::default();
    let mut buf = [0u8; 8192];
    loop {
        let n = s.read(&mut buf)?;
        if n == 0 {
            return Err(std::io::Error::other("broker closed the connection"));
        }
        d.feed(&buf[..n]);
        match d.next_msg::<Response>().map_err(std::io::Error::other)? {
            Some(Response::Status(st)) | Some(Response::Event(st)) => return Ok(st),
            Some(Response::Error { message, .. }) => return Err(std::io::Error::other(message)),
            Some(_) | None => continue,
        }
    }
}

/// Today's date in local time, `YYYY-MM-DD` (data-usage days follow the user's clock).
pub fn local_date() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    // SAFETY: localtime_r writes into our zeroed tm.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return "1970-01-01".into();
    }
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

/// The broker is alive if its status socket accepts a connection.
pub fn broker_alive(status_socket: &str) -> bool {
    std::os::unix::net::UnixStream::connect(status_socket).is_ok()
}

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Where launchd sends the broker's output (both plists).
pub const LOG_PATH: &str = "/var/log/lanloomd.log";

/// The state directory (device names, settings, the phone's link journal) and the log (device names and addresses,
/// phone serials) are root's only: other local accounts have no business reading them. Best effort.
pub fn make_private(state_dir: &str, log: &str) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::create_dir_all(state_dir);
    for (path, mode) in [(state_dir, 0o700), (log, 0o600)] {
        let p = std::path::Path::new(path);
        if p.exists()
            && let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
        {
            tracing::warn!("making {path} private: {e}");
        }
    }
}

/// The log is moved to `lanloomd.log.1` when it is longer than this, so the two together stay below about twice as much.
/// Nothing else trims it, and a fault that repeats every few seconds for weeks would fill the disk.
pub const MAX_LOG: u64 = 10_000_000;

/// Trim the log this process writes to (`log`, opened by launchd) if it is `path` and longer than `max`. The file itself
/// stays: launchd opened it, and the helper process and the next `--verify-power` write to it as well. `true` = trimmed.
pub fn trim_log(log: &std::fs::File, path: &Path, max: u64) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let mine = log.metadata()?;
    if !mine.is_file() || mine.len() <= max {
        return Ok(false);
    }
    let there = std::fs::symlink_metadata(path)?;
    if (there.dev(), there.ino()) != (mine.dev(), mine.ino()) {
        return Ok(false); // (run by hand, its output going somewhere else)
    }
    // Always write at the end, wherever that is now: otherwise the next line would leave a hole of the old length.
    // SAFETY: `log` is an open file; F_GETFL / F_SETFL only read and set its flags.
    unsafe {
        let flags = libc::fcntl(log.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(log.as_raw_fd(), libc::F_SETFL, flags | libc::O_APPEND) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    if let Err(e) = std::fs::copy(path, &old) {
        // the disk is full: the room is worth more than the old lines
        let _ = std::fs::remove_file(&old);
        tracing::warn!("keeping the old log: {e}");
    }
    log.set_len(0)?;
    Ok(true)
}

/// Bind a Unix socket path (removing a stale file first) with the given mode and owner.
pub fn bind_socket(path: &str, mode: u32, owner_uid: Option<u32>) -> std::io::Result<tokio::net::UnixListener> {
    if let Some(dir) = Path::new(path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(path);
    let l = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    if let Some(uid) = owner_uid {
        chown_path(path, uid)?;
    }
    Ok(l)
}

/// Give `path` to `uid` (group unchanged).
pub fn chown_path(path: &str, uid: u32) -> std::io::Result<()> {
    let c = std::ffi::CString::new(path).map_err(std::io::Error::other)?;
    // SAFETY: chown(2) on a NUL-terminated path; u32::MAX (-1) leaves the group as is.
    if unsafe { libc::chown(c.as_ptr(), uid, u32::MAX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The control socket (0600) must belong to whoever is at the console. At boot launchd starts the broker before
/// anyone logs in, while loginwindow (root) owns /dev/console, so it is bound as root's and the app is refused
/// (EACCES) until it changes hands. Returns the uid to give it to, or None to leave it: nobody logged in yet
/// (console is root or unknown), or it already belongs to the console user. Fast user switching moves it too.
pub fn ctl_owner_update(current_owner: u32, console: Option<u32>) -> Option<u32> {
    match console {
        Some(c) if c != 0 && c != current_owner => Some(c),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_power_only_reverts_our_journaled_setting_when_the_broker_is_gone() {
        assert!(should_revert_power(true, false));
        assert!(!should_revert_power(true, true), "broker running: lid mode is intended");
        assert!(!should_revert_power(false, false), "not ours: never touch disablesleep");
        assert!(!should_revert_power(false, true));
        assert!(!broker_alive("/nonexistent/lanloom/status.sock"));
    }

    #[test]
    fn ctl_socket_follows_the_console_user_once_someone_logs_in() {
        assert_eq!(ctl_owner_update(0, Some(0)), None, "login window: wait");
        assert_eq!(ctl_owner_update(0, None), None, "no console: leave it");
        assert_eq!(ctl_owner_update(0, Some(501)), Some(501), "bound at boot as root: hand it to the user");
        assert_eq!(ctl_owner_update(501, Some(501)), None, "already theirs");
        assert_eq!(ctl_owner_update(501, Some(502)), Some(502), "fast user switching");
        assert_eq!(ctl_owner_update(501, Some(0)), None, "logged out: keep it (mutations re-check the console uid)");
    }

    #[test]
    fn status_line_is_one_readable_line() {
        let s = router_core::ipc::Status {
            state: Some(router_core::faults::RouterState::Degraded(vec![router_core::faults::Fault::SharingOff])),
            faults: vec![router_core::faults::Fault::SharingOff],
            enabled: true,
            lease_held: true,
            phone: Some(router_core::ipc::PhoneStatus {
                ifname: "feth0".into(),
                addr: "10.136.188.36/24".into(),
                gateway: "10.136.188.61".into(),
                holding: false,
            }),
            uplink_installed: true,
            ..Default::default()
        };
        let l = status_line(&s);
        assert!(!l.contains('\n'));
        assert!(l.starts_with("state=degraded routing=on lease=held phone=[feth0 10.136.188.36/24 gw 10.136.188.61] mac_uplink=phone"), "{l}");
        assert!(l.contains("faults=[SharingOff]"));
    }

    #[test]
    fn the_log_is_trimmed_and_goes_on_at_its_start() {
        use std::io::Write;
        let d = std::env::temp_dir().join(format!("lanloom-log-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (path, old) = (d.join("lanloomd.log"), d.join("lanloomd.log.1"));
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut log = std::fs::OpenOptions::new().write(true).open(&path).unwrap(); // without O_APPEND: the harder case
        for round in 1..=3 {
            assert!(!trim_log(&log, &path, 100).unwrap(), "short: left alone");
            log.write_all(format!("round {round}\n").as_bytes()).unwrap();
            log.write_all(&[b'x'; 200]).unwrap();
            assert!(trim_log(&log, &path, 100).unwrap());
            assert!(std::fs::read_to_string(&old).unwrap().starts_with(&format!("round {round}\n")));
            assert_eq!(std::fs::metadata(&old).unwrap().permissions().mode() & 0o777, 0o600, "still private");
            log.write_all(b"next\n").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"next\n", "no hole, nothing lost");
            log.set_len(0).unwrap();
        }
        // not the file this process writes to: never touched
        std::fs::write(d.join("other"), [b'y'; 500]).unwrap();
        log.write_all(&[b'x'; 200]).unwrap();
        assert!(!trim_log(&log, &d.join("other"), 100).unwrap());
        assert_eq!(std::fs::metadata(d.join("other")).unwrap().len(), 500);
        // the old lines cannot be kept: the log is trimmed all the same
        std::fs::remove_file(&old).unwrap();
        std::fs::create_dir(&old).unwrap();
        assert!(trim_log(&log, &path, 100).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(d);
    }
}
