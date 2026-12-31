//! Guarded command runner (PLAN.md §5.3, T4.6, O-R4 harness). Every argv the backend executes goes through
//! `Guard::check` first; forbidden operations are refused *before* anything runs, and tests assert on them.

use std::io;
use std::process::{Command, Stdio};

use platform::BackendError;

pub const ANCHOR: &str = "com.apple/400.lanloom";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Explicit, narrow permissions for the two user-confirmed destructive paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Allow {
    /// `pfctl -f /etc/pf.conf` — only via the user-confirmed "Restore stock pf ruleset" (§7 Q3).
    pub stock_pf_restore: bool,
    /// `networksetup -removenetworkservice TetherSource` — only via full uninstall.
    pub carrier_delete: bool,
}

pub struct Guard;

impl Guard {
    pub fn check(argv: &[&str], allow: Allow) -> Result<(), BackendError> {
        let deny = |why: &str| Err(BackendError::Forbidden(format!("{why}: {}", argv.join(" "))));
        let Some(prog) = argv.first() else { return deny("empty argv") };
        let prog = prog.rsplit('/').next().unwrap_or(prog);
        let has = |s: &str| argv.contains(&s);
        match prog {
            // O-R4: the phone link uses ioctls / AF_ROUTE; these are never shelled.
            // `arp -an` (read the table) is the one exception: it lists fixed-address LAN devices; every form that
            // changes ARP (-d, -s, -S) stays refused.
            "arp" if argv.len() == 2 && argv[1] == "-an" => Ok(()),
            "arp" | "route" | "ipconfig" | "scutil" | "sh" | "bash" | "zsh" | "adb" => deny("program not allowed"),
            "pfctl" => {
                if has("-d") {
                    return deny("pfctl -d is forbidden (release our token instead)");
                }
                if has("-F") && !(has("-a") && has(ANCHOR)) {
                    return deny("pfctl -F outside our anchor");
                }
                if has("-f") && !has("-a") {
                    let target = argv.iter().skip_while(|a| **a != "-f").nth(1).copied();
                    if target == Some("/etc/pf.conf") && allow.stock_pf_restore {
                        return Ok(());
                    }
                    return deny("loading the main ruleset");
                }
                if has("-a") && !has(ANCHOR) {
                    return deny("touching another anchor");
                }
                Ok(())
            }
            "ifconfig" => {
                if has("destroy") || has("create") {
                    return deny("ifconfig create/destroy (bridge100 is Internet Sharing's; feth uses ioctls)");
                }
                if argv.iter().any(|a| a.starts_with("feth")) {
                    return deny("feth is managed by ioctls only");
                }
                Ok(())
            }
            "networksetup" => {
                if has("-setdnsservers") || has("-setsearchdomains") {
                    return deny("global DNS takeover");
                }
                if (has("-removenetworkservice") || has("-deletenetworkservice")) && !allow.carrier_delete {
                    return deny("deleting a network service");
                }
                if has("-ordernetworkservices") {
                    return deny("reordering services");
                }
                Ok(())
            }
            "sysctl" => {
                if argv.iter().any(|a| a.contains('=') && !a.starts_with("net.inet.ip.forwarding=") && !a.starts_with("net.inet.ip.redirect=")) {
                    return deny("sysctl write outside forwarding");
                }
                Ok(())
            }
            "pmset" if argv.len() == 2 && argv[1] == "sleepnow" => Ok(()),
            "pmset" => {
                let ok = argv.iter().skip(1).all(|a| matches!(*a, "-a" | "-g" | "batt" | "therm" | "disablesleep" | "0" | "1"));
                if ok { Ok(()) } else { deny("pmset outside disablesleep / status reads") }
            }
            _ => deny("program not on the allow-list"),
        }
    }
}

pub trait Runner: Send + Sync {
    fn exec(&self, argv: &[&str], stdin: Option<&str>) -> io::Result<Output>;
}

/// Real process execution (absolute program paths, no shell).
pub struct SystemRunner;

fn abs(prog: &str) -> &str {
    match prog {
        "pfctl" => "/sbin/pfctl",
        "ifconfig" => "/sbin/ifconfig",
        "sysctl" => "/usr/sbin/sysctl",
        "networksetup" => "/usr/sbin/networksetup",
        "pmset" => "/usr/bin/pmset",
        p => p,
    }
}

impl Runner for SystemRunner {
    fn exec(&self, argv: &[&str], stdin: Option<&str>) -> io::Result<Output> {
        let (prog, args) = argv.split_first().ok_or_else(|| io::Error::other("empty argv"))?;
        let mut c = Command::new(abs(prog));
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        let mut child = c.spawn()?;
        if let (Some(input), Some(mut si)) = (stdin, child.stdin.take()) {
            use std::io::Write;
            si.write_all(input.as_bytes())?;
        }
        let o = child.wait_with_output()?;
        Ok(Output {
            status: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        })
    }
}

/// Records argv, returns scripted outputs (tests and dry runs).
#[derive(Default)]
pub struct RecordingRunner {
    pub log: std::sync::Mutex<Vec<String>>,
    pub replies: std::sync::Mutex<Vec<(String, Output)>>,
}

impl RecordingRunner {
    pub fn reply(&self, prefix: &str, stdout: &str) {
        if let Ok(mut r) = self.replies.lock() {
            r.push((prefix.into(), Output { status: 0, stdout: stdout.into(), stderr: String::new() }));
        }
    }
    /// Script a failing command (exit status `status`).
    pub fn fail(&self, prefix: &str, status: i32) {
        if let Ok(mut r) = self.replies.lock() {
            r.push((prefix.into(), Output { status, stdout: String::new(), stderr: "does not exist".into() }));
        }
    }
    pub fn lines(&self) -> Vec<String> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

impl Runner for RecordingRunner {
    fn exec(&self, argv: &[&str], stdin: Option<&str>) -> io::Result<Output> {
        let line = argv.join(" ");
        if let Ok(mut l) = self.log.lock() {
            l.push(match stdin {
                Some(s) => format!("{line} <<< {}", s.replace('\n', "\\n")),
                None => line.clone(),
            });
        }
        let replies = self.replies.lock().map_err(|_| io::Error::other("poisoned"))?;
        Ok(replies
            .iter()
            .rev()
            .find(|(p, _)| line.starts_with(p.as_str()))
            .map(|(_, o)| o.clone())
            .unwrap_or(Output { status: 0, stdout: String::new(), stderr: String::new() }))
    }
}

/// Guard + runner. `allow` is per call so destructive permissions can't leak into other operations.
pub fn run(r: &dyn Runner, argv: &[&str], stdin: Option<&str>, allow: Allow) -> Result<Output, BackendError> {
    Guard::check(argv, allow)?;
    r.exec(argv, stdin).map_err(|e| BackendError::Other(format!("{}: {e}", argv.join(" "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(a: &[&str]) -> bool {
        Guard::check(a, Allow::default()).is_ok()
    }

    #[test]
    fn forbidden_operations_are_refused() {
        assert!(!ok(&["pfctl", "-d"]));
        assert!(!ok(&["pfctl", "-F", "all"]));
        assert!(!ok(&["pfctl", "-F", "all", "-a", "com.apple/250.ApplicationFirewall"]));
        assert!(!ok(&["pfctl", "-f", "/etc/pf.conf"]));
        assert!(!ok(&["pfctl", "-f", "/etc/pf.anchors/tether_share"]));
        assert!(!ok(&["ifconfig", "bridge100", "destroy"]));
        assert!(!ok(&["/sbin/ifconfig", "bridge100", "destroy"]));
        assert!(!ok(&["ifconfig", "feth0", "inet", "10.0.0.1"]));
        assert!(!ok(&["networksetup", "-removenetworkservice", "TetherSource"]));
        // pmset: disablesleep and `sleepnow` only (the idle Mac with the lid already closed); no other setting
        assert!(ok(&["pmset", "sleepnow"]));
        assert!(!ok(&["pmset", "sleepnow", "-a"]));
        assert!(!ok(&["pmset", "-a", "sleep", "0"]));
        assert!(!ok(&["pmset", "-a", "hibernatemode", "0"]));
        assert!(!ok(&["pmset", "schedule", "wake", "12/21/26 12:00:00"]));
        assert!(!ok(&["networksetup", "-setdnsservers", "Wi-Fi", "1.1.1.1"]));
        assert!(!ok(&["networksetup", "-ordernetworkservices", "Wi-Fi"]));
        assert!(!ok(&["route", "add", "-net", "0.0.0.0/1", "10.0.0.1"]));
        assert!(!ok(&["arp", "-d", "10.136.188.61"]));
        assert!(ok(&["arp", "-an"]), "reading the table is allowed");
        assert!(!ok(&["arp", "-an", "-d"]) && !ok(&["arp", "-s", "1.2.3.4", "0:1:2:3:4:5"]) && !ok(&["arp", "-a"]));
        assert!(!ok(&["ipconfig", "set", "feth0", "DHCP"]));
        assert!(!ok(&["sh", "-c", "pfctl -d"]));
        assert!(!ok(&["adb", "tcpip", "5555"]));
        assert!(!ok(&["sysctl", "-w", "kern.securelevel=0"]));
        assert!(!ok(&["pmset", "-a", "sleep", "0"]));
        assert!(!ok(&["curl", "x"]));
        assert!(!ok(&[]));
    }

    #[test]
    fn allowed_operations_pass() {
        assert!(ok(&["pfctl", "-a", ANCHOR, "-f", "-"]));
        assert!(ok(&["pfctl", "-a", ANCHOR, "-F", "all"]));
        assert!(ok(&["pfctl", "-E"]));
        assert!(ok(&["pfctl", "-X", "12345"]));
        assert!(ok(&["pfctl", "-s", "nat"]));
        assert!(ok(&["ifconfig", "bridge100", "addm", "en11"]));
        assert!(ok(&["networksetup", "-setnetworkserviceenabled", "TetherSource", "off"]));
        assert!(ok(&["sysctl", "-w", "net.inet.ip.forwarding=1"]));
        assert!(ok(&["pmset", "-a", "disablesleep", "1"]));
        assert!(ok(&["pmset", "-g", "batt"]));
    }

    #[test]
    fn destructive_paths_need_explicit_allow() {
        let restore = Allow { stock_pf_restore: true, ..Default::default() };
        assert!(Guard::check(&["pfctl", "-f", "/etc/pf.conf"], restore).is_ok());
        assert!(Guard::check(&["pfctl", "-d"], restore).is_err(), "restore never permits -d");
        assert!(Guard::check(&["pfctl", "-f", "/tmp/x"], restore).is_err());
        let del = Allow { carrier_delete: true, ..Default::default() };
        assert!(Guard::check(&["networksetup", "-removenetworkservice", "TetherSource"], del).is_ok());
    }

    #[test]
    fn run_refuses_before_executing() {
        let r = RecordingRunner::default();
        assert!(run(&r, &["pfctl", "-d"], None, Allow::default()).is_err());
        assert!(r.lines().is_empty(), "nothing executed");
        run(&r, &["pfctl", "-s", "info"], None, Allow::default()).unwrap();
        assert_eq!(r.lines(), vec!["pfctl -s info"]);
    }
}
