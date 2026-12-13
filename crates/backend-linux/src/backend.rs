//! `PlatformBackend` for Linux (PLAN.md §2.4, M9).
//!
//! | capability | how |
//! |---|---|
//! | phone link | the kernel's `rndis_host` interface, found by USB serial in sysfs (`link`) |
//! | uplink | one extra default route (metric 20) out of the phone link; the host's DNS is left to the system |
//! | LAN | own bridge `lanloom0`: hostapd on a virtual access-point interface, wired ports, dnsmasq for DHCP |
//! | firewall | `table ip lanloom` (`nft`), plus the bridge in firewalld's runtime `trusted` zone and Docker's `DOCKER-USER` |
//! | power | `systemd-inhibit` locks that end with the broker |
//!
//! Everything changed on the system is journaled first under the state directory and undone on Stop and by
//! `recover_from_crash` (§5.5).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use platform::*;
use tokio::sync::mpsc;

use crate::cmd::{self, AP_IF, BRIDGE, Daemon, NFT_TABLE, Runner, SystemRunner, UPLINK_METRIC};
use crate::lan::{self, Sharing};
use crate::link::InboxLink;
use crate::sysfs::{self, Sys};

/// Where the backend keeps things.
#[derive(Debug, Clone)]
pub struct Paths {
    /// Journals and the sharing / hotspot choices (root only), e.g. `/var/lib/lanloom`.
    pub state_dir: PathBuf,
    /// Generated configuration of the helpers, e.g. `/run/lanloom`.
    pub run_dir: PathBuf,
    /// dnsmasq's lease file (the broker reads device names and addresses from it).
    pub leases: PathBuf,
}

/// The helpers of a running LAN.
#[derive(Default)]
struct LanRt {
    /// Routing is on: the LAN should be up whenever sharing is on.
    wanted: bool,
    hostapd: Option<Box<dyn Daemon>>,
    dnsmasq: Option<Box<dyn Daemon>>,
    /// Wired ports we put into the bridge.
    members: Vec<String>,
    /// Why a port could not be shared (shown once through the sharing result, then as a missing member).
    port_errors: Vec<String>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct LanJournal {
    members: Vec<String>,
    /// (program name, pid) of helpers started by us.
    pids: Vec<(String, u32)>,
}

struct Inner {
    runner: Arc<dyn Runner>,
    sys: Sys,
    paths: Paths,
    lan_cidr: (Ipv4Addr, u8),
    sharing: Mutex<Sharing>,
    rt: tokio::sync::Mutex<LanRt>,
    /// "Own network" wired ports: LAN interfaces next to the bridge.
    own_wired: Mutex<Vec<String>>,
    uplink: Mutex<Option<(String, Ipv4Addr)>>,
    awake: Mutex<HashMap<u64, Option<Box<dyn Daemon>>>>,
    lid: Mutex<Option<Box<dyn Daemon>>>,
    next_token: AtomicU64,
    /// Pause between checks while a helper starts (zero in tests).
    settle: Duration,
    poll: Duration,
}

pub struct LinuxBackend {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

fn other(e: impl std::fmt::Display) -> BackendError {
    BackendError::Other(e.to_string())
}

fn alive(d: &mut Option<Box<dyn Daemon>>) -> bool {
    d.as_mut().is_some_and(|d| d.alive())
}

fn stop(d: &mut Option<Box<dyn Daemon>>) {
    if let Some(mut d) = d.take() {
        d.stop();
    }
}

const TUNNEL_PREFIXES: [&str; 9] = ["tun", "tap", "wg", "ppp", "tailscale", "nordlynx", "ipsec", "vti", "proton"];

impl LinuxBackend {
    pub fn new(paths: Paths, lan_cidr: (Ipv4Addr, u8)) -> Self {
        Self::with(Arc::new(SystemRunner), Sys::default(), paths, lan_cidr, Duration::from_millis(250), Duration::from_secs(1))
    }

    /// Tests: scripted commands, a made-up `/sys` and no waiting.
    pub fn with(runner: Arc<dyn Runner>, sys: Sys, paths: Paths, lan_cidr: (Ipv4Addr, u8), settle: Duration, poll: Duration) -> Self {
        let sharing = Sharing::load(&paths.state_dir.join("sharing.json"));
        Self {
            inner: Arc::new(Inner {
                runner,
                sys,
                paths,
                lan_cidr,
                sharing: Mutex::new(sharing),
                rt: tokio::sync::Mutex::new(LanRt::default()),
                own_wired: Mutex::new(Vec::new()),
                uplink: Mutex::new(None),
                awake: Mutex::new(HashMap::new()),
                lid: Mutex::new(None),
                next_token: AtomicU64::new(1),
                settle,
                poll,
            }),
        }
    }

    /// (battery percent, on external power, thermal critical) for the lid policy.
    pub fn power_facts(&self) -> (Option<u8>, bool, bool) {
        let (pct, ac) = self.inner.sys.power();
        (pct, ac, false)
    }

    /// The user at the local console (active session on seat0): the one allowed to control the router.
    pub fn console_uid(&self) -> Option<u32> {
        self.inner.sys.console_uid()
    }
}

impl Inner {
    fn sh(&self, argv: &[&str]) -> Result<cmd::Output> {
        cmd::run(&*self.runner, argv, None)
    }

    fn sh_ok(&self, argv: &[&str]) -> Result<cmd::Output> {
        cmd::run_ok(&*self.runner, argv, None)
    }

    fn sharing(&self) -> Sharing {
        lock(&self.sharing).clone()
    }

    fn journal(&self, name: &str) -> PathBuf {
        self.paths.state_dir.join(name)
    }

    fn write_journal(&self, name: &str, content: &str) -> Result<()> {
        std::fs::create_dir_all(&self.paths.state_dir).map_err(|e| BackendError::os("state dir", &e))?;
        std::fs::write(self.journal(name), content).map_err(|e| BackendError::os("journal", &e))
    }

    fn addrs(&self, dev: Option<&str>) -> Vec<(String, Ipv4Addr, u8)> {
        let o = match dev {
            Some(d) if !self.sys.iface_exists(d) => return Vec::new(),
            Some(d) => self.sh(&["ip", "-4", "-o", "addr", "show", "dev", d]),
            None => self.sh(&["ip", "-4", "-o", "addr", "show"]),
        };
        o.map(|o| sysfs::parse_ip_addrs(&o.stdout)).unwrap_or_default()
    }

    /// The Wi-Fi interface the hotspot is created on (never our own access-point interface).
    fn wifi_if(&self) -> Option<String> {
        self.sys.ifaces().into_iter().find(|i| i != AP_IF && self.sys.is_wifi(i))
    }

    fn phone_ifs(&self) -> Vec<String> {
        self.sys.usb_devices().into_iter().filter_map(|d| d.ifname).collect()
    }

    /// Wired ports that could be shared to: real Ethernet ports, not a phone's tethering interface.
    fn wired_ports(&self) -> Vec<String> {
        let phones = self.phone_ifs();
        self.sys.ifaces().into_iter().filter(|i| self.sys.is_ethernet(i) && !phones.contains(i)).collect()
    }

    /// NetworkManager must leave our interfaces alone (it would address them or take them down). Best effort:
    /// without NetworkManager there is nothing to tell.
    fn nm_managed(&self, ifname: &str, managed: bool) {
        let _ = self.sh(&["nmcli", "device", "set", ifname, "managed", if managed { "yes" } else { "no" }]);
    }

    /// firewalld drops what it does not know: the bridge joins the runtime `trusted` zone while it exists (what
    /// LAN devices may reach is decided by our own table). Best effort: no firewalld, nothing to do.
    fn firewalld(&self, add: bool) {
        if self.sh(&["firewall-cmd", "--state"]).is_ok_and(|o| o.ok()) {
            let op = format!("--{}-interface={BRIDGE}", if add { "add" } else { "remove" });
            let _ = self.sh(&["firewall-cmd", "-q", "--zone=trusted", &op]);
        }
    }

    fn save_lan_journal(&self, rt: &LanRt) {
        let mut pids = Vec::new();
        for (name, d) in [("hostapd", &rt.hostapd), ("dnsmasq", &rt.dnsmasq)] {
            if let Some(pid) = d.as_ref().and_then(|d| d.pid()) {
                pids.push((name.to_owned(), pid));
            }
        }
        let j = LanJournal { members: rt.members.clone(), pids };
        if let Err(e) = self.write_journal("lan.journal", &serde_json::to_string(&j).unwrap_or_default()) {
            tracing::warn!("lan journal: {e}");
        }
    }

    fn sta_freq(&self, sta: &str) -> Option<u32> {
        self.sh(&["iw", "dev", sta, "link"]).ok().and_then(|o| sysfs::parse_link_freq(&o.stdout))
    }

    /// The access point: a virtual interface on the Wi-Fi radio (so the machine can stay connected to a Wi-Fi
    /// network), put into the bridge by hostapd.
    async fn wifi_up(&self, rt: &mut LanRt, s: &Sharing, sta: &str) -> Result<()> {
        // One radio: while the Wi-Fi is connected, the hotspot has to use that network's channel.
        let channel = match self.sta_freq(sta) {
            Some(f) => lan::channel_of(f)
                .ok_or_else(|| other("The Wi-Fi is connected on 6 GHz; the hotspot cannot share that channel."))?,
            None => s.channel,
        };
        // checked before anything is created
        lan::hostapd_conf(s, AP_IF, BRIDGE, channel, None).map_err(other)?;
        if !self.sys.iface_exists(AP_IF) {
            let mac = self.sys.mac(sta).and_then(|m| lan::ap_mac(&m)).ok_or_else(|| other(format!("no address for {sta}")))?;
            self.sh_ok(&["iw", "dev", sta, "interface", "add", AP_IF, "type", "__ap", "addr", &mac])
                .map_err(|e| other(format!("This Wi-Fi adapter cannot host an access point next to its own connection ({e}).")))?;
        }
        self.nm_managed(AP_IF, false);
        let country = self.sh(&["iw", "reg", "get"]).ok().and_then(|o| sysfs::parse_country(&o.stdout));
        let conf = lan::hostapd_conf(s, AP_IF, BRIDGE, channel, country.as_deref()).map_err(other)?;
        let path = self.paths.run_dir.join("hostapd.conf");
        write_private(&path, &conf).map_err(|e| BackendError::os("hostapd.conf", &e))?;
        let mut d = cmd::spawn(&*self.runner, &["hostapd", &path.to_string_lossy()], false)?;
        // hostapd either dies within a moment (driver refused the mode or channel) or brings the interface up
        for _ in 0..32 {
            if !d.alive() {
                return Err(other(format!("hostapd could not start the hotspot on channel {channel} (details in the service log).")));
            }
            if self.sys.operstate(AP_IF).as_deref() == Some("up") && self.sys.bridge_members(BRIDGE).iter().any(|m| m == AP_IF) {
                break;
            }
            tokio::time::sleep(self.settle).await;
        }
        tracing::info!("hotspot up on channel {channel}");
        rt.hostapd = Some(d);
        self.save_lan_journal(rt);
        Ok(())
    }

    fn wifi_down(&self, rt: &mut LanRt) {
        stop(&mut rt.hostapd);
        let _ = std::fs::remove_file(self.paths.run_dir.join("hostapd.conf"));
        if self.sys.iface_exists(AP_IF) {
            let _ = self.sh(&["ip", "link", "set", AP_IF, "down"]);
            // Deleting the access-point interface while the Wi-Fi is connected stalls the connection on some
            // drivers (rtw89: "timed out to flush queues"): then it stays, down. Without a connection it must
            // go, or scans fail with EBUSY.
            let connected = self.wifi_if().is_some_and(|sta| self.sta_freq(&sta).is_some());
            if !connected {
                let _ = self.sh(&["iw", "dev", AP_IF, "del"]);
            }
        }
    }

    /// Bring the LAN to what the sharing choices say. Idempotent: only what is missing is created. A port that
    /// cannot be shared does not keep the others down (`rt.port_errors`).
    async fn lan_up(&self, rt: &mut LanRt) -> Result<()> {
        let s = self.sharing();
        rt.port_errors.clear();
        if !s.on {
            return Ok(());
        }
        let (ip, prefix) = self.lan_cidr;
        if !self.sys.iface_exists(BRIDGE) {
            self.sh_ok(&["ip", "link", "add", "name", BRIDGE, "type", "bridge", "forward_delay", "0"])?;
            self.nm_managed(BRIDGE, false);
        }
        self.sh_ok(&["ip", "addr", "replace", &format!("{ip}/{prefix}"), "dev", BRIDGE])?;
        self.sh_ok(&["ip", "link", "set", BRIDGE, "up"])?;
        self.firewalld(true);
        if !alive(&mut rt.dnsmasq) {
            std::fs::create_dir_all(&self.paths.run_dir).map_err(|e| BackendError::os("run dir", &e))?;
            let args = lan::dnsmasq_args(BRIDGE, ip, prefix, &self.paths.leases.to_string_lossy()).map_err(other)?;
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            rt.dnsmasq = Some(cmd::spawn(&*self.runner, &argv, false)?);
            self.save_lan_journal(rt);
        }
        // ---- wired ports
        let uplinks: Vec<String> = self.sys.default_routes().into_iter().map(|r| r.ifname).collect();
        let phones = self.phone_ifs();
        let members = self.sys.bridge_members(BRIDGE);
        let mut wifi = None;
        for p in &s.ports {
            if self.sys.is_wifi(p) {
                wifi = Some(p.clone());
                continue;
            }
            if !self.sys.iface_exists(p) || members.contains(p) {
                continue; // adapter unplugged, or already in
            }
            if uplinks.contains(p) || phones.contains(p) {
                rt.port_errors.push(format!("{p} is where the internet comes from; it cannot be shared to."));
                continue;
            }
            self.nm_managed(p, false);
            if !rt.members.contains(p) {
                rt.members.push(p.clone());
                self.save_lan_journal(rt); // journal first, then change
            }
            let r = self.sh_ok(&["ip", "link", "set", p, "master", BRIDGE]).and_then(|_| self.sh_ok(&["ip", "link", "set", p, "up"]));
            if let Err(e) = r {
                rt.port_errors.push(format!("{p}: {e}"));
            }
        }
        // ---- Wi-Fi hotspot
        match wifi {
            Some(sta) if !alive(&mut rt.hostapd) => {
                stop(&mut rt.hostapd);
                if let Err(e) = self.wifi_up(rt, &s, &sta).await {
                    tracing::warn!("hotspot: {e}");
                    rt.port_errors.push(e.to_string());
                    self.wifi_down(rt);
                }
            }
            Some(_) => {}
            None if rt.hostapd.is_some() => self.wifi_down(rt),
            None => {}
        }
        Ok(())
    }

    /// Undo everything `lan_up` did (also what a crashed broker left: members are read from the bridge itself).
    fn lan_down(&self, rt: &mut LanRt) {
        self.wifi_down(rt);
        stop(&mut rt.dnsmasq);
        let mut members = std::mem::take(&mut rt.members);
        for m in self.sys.bridge_members(BRIDGE) {
            if m != AP_IF && !members.contains(&m) {
                members.push(m);
            }
        }
        for m in &members {
            if self.sys.iface_exists(m) {
                let _ = self.sh(&["ip", "link", "set", m, "nomaster"]);
                self.nm_managed(m, true);
            }
        }
        if self.sys.iface_exists(BRIDGE) {
            self.firewalld(false);
            let _ = self.sh(&["ip", "link", "del", BRIDGE]);
        }
        rt.port_errors.clear();
        let _ = std::fs::remove_file(self.journal("lan.journal"));
    }

    /// Docker sets the `FORWARD` policy to drop; `DOCKER-USER` is the chain it reserves for the machine's owner
    /// and never flushes. Only when that chain exists (Docker is installed).
    fn docker_rules(&self, cidr: &str) -> [Vec<String>; 2] {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        [
            v(&["-s", cidr, "-j", "ACCEPT"]),
            v(&["-d", cidr, "-m", "conntrack", "--ctstate", "RELATED,ESTABLISHED", "-j", "ACCEPT"]),
        ]
    }

    fn docker_remove(&self) {
        let Ok(text) = std::fs::read_to_string(self.journal("docker.journal")) else { return };
        for cidr in text.lines().filter(|l| !l.is_empty()) {
            for rule in self.docker_rules(cidr) {
                let mut argv = vec!["iptables", "-D", "DOCKER-USER"];
                argv.extend(rule.iter().map(String::as_str));
                let _ = self.sh(&argv);
            }
        }
        let _ = std::fs::remove_file(self.journal("docker.journal"));
    }

    fn docker_allow(&self, cidrs: &[String]) {
        let journaled = std::fs::read_to_string(self.journal("docker.journal")).unwrap_or_default();
        if journaled.lines().map(str::to_owned).collect::<Vec<_>>() != cidrs {
            self.docker_remove();
        }
        if !self.sh(&["iptables", "-S", "DOCKER-USER"]).is_ok_and(|o| o.ok()) {
            return;
        }
        if let Err(e) = self.write_journal("docker.journal", &cidrs.join("\n")) {
            tracing::warn!("docker journal: {e}");
            return;
        }
        for cidr in cidrs {
            for rule in self.docker_rules(cidr) {
                let rule: Vec<&str> = rule.iter().map(String::as_str).collect();
                let mut check = vec!["iptables", "-C", "DOCKER-USER"];
                check.extend(&rule);
                if !self.sh(&check).is_ok_and(|o| o.ok()) {
                    let mut ins = vec!["iptables", "-I", "DOCKER-USER", "1"];
                    ins.extend(&rule);
                    let _ = self.sh(&ins);
                }
            }
        }
    }

    fn route_argv<'a>(op: &'a str, ifname: &'a str, gw: &'a str) -> [&'a str; 10] {
        ["ip", "route", op, "default", "via", gw, "dev", ifname, "metric", UPLINK_METRIC]
    }

    fn drop_uplink_route(&self, ifname: &str, gw: Ipv4Addr) {
        if self.sys.iface_exists(ifname) {
            let _ = self.sh(&Self::route_argv("del", ifname, &gw.to_string()));
        }
    }

    /// Our route disappears with the interface on a USB blink: put it back once the interface is there again.
    fn heal_uplink(&self) {
        let Some((ifname, gw)) = lock(&self.uplink).clone() else { return };
        let ours: u32 = UPLINK_METRIC.parse().unwrap_or(0);
        if self.sys.iface_exists(&ifname) && !self.sys.default_routes().iter().any(|r| r.ifname == ifname && r.metric == ours) {
            match self.sh_ok(&Self::route_argv("replace", &ifname, &gw.to_string())) {
                Ok(_) => tracing::info!("uplink route out of {ifname} restored"),
                Err(e) => tracing::debug!("uplink route: {e}"),
            }
        }
    }

    fn inhibit(&self, what: &str, why: &str) -> Result<Box<dyn Daemon>> {
        // one argument, never a shell: only keep it readable
        let why: String = why.chars().filter(|c| c.is_ascii_alphanumeric() || *c == ' ').take(60).collect();
        cmd::spawn(&*self.runner, &["systemd-inhibit", &format!("--what={what}"), "--who=Lanloom", &format!("--why={why}"), "--mode=block", "cat"], true)
    }
}

fn write_private(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(content.as_bytes())
}

/// A helper left by a crashed broker: ended only if the pid still is that program.
fn kill_stale(sys: &Sys, name: &str, pid: u32) -> bool {
    let comm = std::fs::read_to_string(sys.path(&format!("proc/{pid}/comm"))).unwrap_or_default();
    if comm.trim() == name {
        cmd::terminate(pid);
        true
    } else {
        false
    }
}

impl PlatformBackend for LinuxBackend {
    type PhoneLink = InboxLink;
    type LinkEngine = NoEngine;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            creates_access_point: AccessPointMode::Owned,
            provides_dhcp: true,
            has_carrier: false,
            lid_closed_mode: true,
            privilege_model: PrivilegeModel::SystemdService,
            phone_link: PhoneLinkKind::InboxDriver,
        }
    }

    /// No daemon to subscribe to without a D-Bus or netlink dependency: a cheap poll of `/sys` and `/proc` (no
    /// process is started) turns changes into the same level-triggered hints.
    fn subscribe(&self) -> mpsc::Receiver<PlatformEvent> {
        let (tx, rx) = mpsc::channel(32);
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let snap = |i: &Inner| {
                let ifs: Vec<(String, Option<String>)> = i.sys.ifaces().into_iter().map(|n| (i.sys.operstate(&n), n)).map(|(o, n)| (n, o)).collect();
                let phones: Vec<(String, bool, Option<String>)> =
                    i.sys.usb_devices().into_iter().map(|d| (d.serial, d.tethering, d.ifname)).collect();
                ((ifs, i.sys.default_routes()), phones, i.sys.power())
            };
            let mut last = snap(&inner);
            let period = inner.poll * 2;
            let (mut mono, mut wall) = (std::time::Instant::now(), std::time::SystemTime::now());
            loop {
                tokio::time::sleep(period).await;
                let mut events = Vec::new();
                // the wall clock ran on while the monotonic one stood still: the machine was asleep
                let (m, w) = (std::time::Instant::now(), std::time::SystemTime::now());
                let slept = w.duration_since(wall).unwrap_or_default().saturating_sub(m.duration_since(mono));
                (mono, wall) = (m, w);
                if slept > Duration::from_secs(10) {
                    events.push(PlatformEvent::Power(PowerEvent::DidWake));
                }
                inner.heal_uplink();
                let now = snap(&inner);
                if now.0 != last.0 {
                    events.push(PlatformEvent::InterfacesChanged);
                }
                if now.1 != last.1 {
                    events.push(PlatformEvent::PhoneLinkChanged);
                }
                if now.2 != last.2
                    && let (Some(percent), on_ac) = now.2
                {
                    events.push(PlatformEvent::Power(PowerEvent::BatteryChanged { percent, on_ac }));
                }
                last = now;
                for e in events {
                    if tx.send(e).await.is_err() {
                        return;
                    }
                }
                if tx.is_closed() {
                    return;
                }
            }
        });
        rx
    }

    async fn bind_dns(&self, spec: &DnsSocketSpec) -> Result<BoundDns> {
        let attempt = |port: u16| -> std::io::Result<BoundDns> {
            let udp = std::net::UdpSocket::bind(SocketAddrV4::new(*spec.bind.ip(), port))?;
            let port = udp.local_addr()?.port();
            Ok(BoundDns { udp, tcp: std::net::TcpListener::bind(SocketAddrV4::new(*spec.bind.ip(), port))?, port })
        };
        attempt(spec.bind.port()).or_else(|_| attempt(spec.fallback_port)).map_err(|e| BackendError::os("bind dns", &e))
    }

    async fn set_ip_forwarding(&self, on: bool) -> Result<()> {
        let i = &self.inner;
        let j = i.journal("forwarding.journal");
        if on {
            if !j.exists() {
                let was = i.sys.ip_forward().unwrap_or(false);
                i.write_journal("forwarding.journal", if was { "1" } else { "0" })?;
            }
            i.sys.set_ip_forward(true).map_err(|e| BackendError::os("ip_forward", &e))
        } else {
            // back to what it was before us (Docker and libvirt need it on)
            if let Ok(was) = std::fs::read_to_string(&j) {
                if was.trim() == "0" {
                    i.sys.set_ip_forward(false).map_err(|e| BackendError::os("ip_forward", &e))?;
                }
                let _ = std::fs::remove_file(&j);
            }
            Ok(())
        }
    }

    async fn ip_forwarding_enabled(&self) -> Result<Option<bool>> {
        Ok(self.inner.sys.ip_forward())
    }

    async fn open_phone_link(&self, spec: &PhoneLinkSpec) -> Result<InboxLink> {
        let i = &self.inner;
        // Only a phone that is tethering right now has an interface to watch; until then there is no link
        // (the supervisor shows "absent" / "tethering off" from `usb_phones` and asks again).
        let ifname = i
            .sys
            .usb_devices()
            .into_iter()
            .find(|d| d.serial == spec.usb_serial && d.tethering)
            .and_then(|d| d.ifname)
            .filter(|n| cmd::valid_ifname(n))
            .ok_or_else(|| BackendError::NotFound("phone".into()))?;
        tracing::info!("phone {} is on {ifname} (kernel RNDIS driver)", spec.usb_serial);
        Ok(InboxLink::start(i.sys.clone(), Arc::clone(&i.runner), spec, ifname, i.poll))
    }

    async fn close_phone_link(&self, link: InboxLink) -> Result<()> {
        link.stop(); // the interface is the kernel's and the address the system's: nothing to undo
        Ok(())
    }

    /// The phone link becomes the machine's first choice: one more default route below the network manager's
    /// metrics. Its own route and the host's DNS (set from the phone's DHCP) are left alone.
    async fn install_uplink(&self, spec: &UplinkSpec) -> Result<UplinkToken> {
        let i = &self.inner;
        if !cmd::valid_ifname(&spec.ifname) {
            return Err(BackendError::Forbidden(format!("bad interface name {:?}", spec.ifname)));
        }
        let old = lock(&i.uplink).clone();
        if let Some((oif, ogw)) = old
            && (oif.as_str(), ogw) != (spec.ifname.as_str(), spec.gateway)
        {
            i.drop_uplink_route(&oif, ogw);
        }
        i.write_journal("uplink.journal", &format!("{} {}", spec.ifname, spec.gateway))?;
        if spec.make_primary {
            i.sh_ok(&Inner::route_argv("replace", &spec.ifname, &spec.gateway.to_string()))?;
        }
        *lock(&i.uplink) = Some((spec.ifname.clone(), spec.gateway));
        Ok(UplinkToken(i.next_token.fetch_add(1, Ordering::Relaxed)))
    }

    async fn remove_uplink(&self, _token: UplinkToken) -> Result<()> {
        let i = &self.inner;
        let cur = lock(&i.uplink).take();
        if let Some((ifname, gw)) = cur {
            i.drop_uplink_route(&ifname, gw);
        }
        let _ = std::fs::remove_file(i.journal("uplink.journal"));
        Ok(())
    }

    /// A tunnel interface holding a default route in the main table (OpenVPN, NetworkManager VPNs, PPP).
    async fn vpn_primary_active(&self) -> Result<bool> {
        Ok(self.inner.sys.default_routes().iter().any(|r| TUNNEL_PREFIXES.iter().any(|p| r.ifname.starts_with(p))))
    }

    async fn lan_status(&self, spec: &LanSpec) -> Result<LanStatus> {
        let i = &self.inner;
        let s = i.sharing();
        let mut rt = i.rt.lock().await;
        let absent_members: Vec<String> =
            spec.wired_members.iter().filter(|w| !i.sys.iface_exists(&w.ifname)).map(|w| w.ifname.clone()).collect();
        if !s.on {
            return Ok(LanStatus {
                bridge_present: false,
                bridge_addrs: Vec::new(),
                members: Vec::new(),
                ap_active: false,
                absent_members,
                clients: Vec::new(),
                upstream_carrier: CarrierHealth::Ok,
                faults: vec![LanFault::SharingOff],
            });
        }
        let bridge_present = i.sys.iface_exists(BRIDGE);
        let members = i.sys.bridge_members(BRIDGE);
        let wifi_wanted = s.ports.iter().any(|p| i.sys.is_wifi(p));
        let ap_active = wifi_wanted && alive(&mut rt.hostapd);
        let mut faults = Vec::new();
        if !bridge_present {
            faults.push(LanFault::MemberMissing(BRIDGE.into()));
        } else {
            if !alive(&mut rt.dnsmasq) {
                faults.push(LanFault::MemberMissing("dhcp".into()));
            }
            if wifi_wanted && !ap_active {
                faults.push(LanFault::MemberMissing("hotspot".into()));
            }
            for p in s.ports.iter().filter(|p| !i.sys.is_wifi(p) && i.sys.iface_exists(p)) {
                if !members.contains(p) {
                    faults.push(LanFault::MemberMissing(p.clone()));
                }
            }
        }
        Ok(LanStatus {
            bridge_present,
            bridge_addrs: i.addrs(Some(BRIDGE)).into_iter().map(|(_, a, p)| (a, p)).collect(),
            members,
            ap_active,
            absent_members,
            clients: self.bridge_clients(BRIDGE).unwrap_or_default(),
            upstream_carrier: CarrierHealth::Ok,
            faults,
        })
    }

    async fn repair_lan(&self, _spec: &LanSpec, action: RepairAction) -> Result<()> {
        match action {
            RepairAction::RestoreAlias => Ok(()),
            RepairAction::ReAddMember(_) | RepairAction::StartSharing => {
                let i = &self.inner;
                let mut rt = i.rt.lock().await;
                if rt.wanted { i.lan_up(&mut rt).await } else { Ok(()) }
            }
        }
    }

    /// There is no upstream placeholder on Linux. This is where the LAN comes up: it exists while routing runs.
    async fn ensure_carrier(&self, _spec: &CarrierSpec) -> Result<CarrierToken> {
        let i = &self.inner;
        let mut rt = i.rt.lock().await;
        let was = rt.wanted;
        rt.wanted = true;
        i.lan_up(&mut rt).await?;
        Ok(CarrierToken {
            service_id: BRIDGE.into(),
            outcome: if was { CarrierOutcome::AlreadyEnabled } else { CarrierOutcome::Enabled },
        })
    }

    async fn disable_carrier(&self, _spec: &CarrierSpec) -> Result<()> {
        let i = &self.inner;
        let mut rt = i.rt.lock().await;
        rt.wanted = false;
        i.lan_down(&mut rt);
        Ok(())
    }

    async fn delete_carrier(&self, spec: &CarrierSpec) -> Result<()> {
        self.disable_carrier(spec).await
    }

    /// "Own network" wired ports keep their own address and subnet: they only become LAN interfaces of the
    /// firewall (NAT, isolation). Nothing changes on the port itself.
    async fn attach_wired(&self, spec: &LanSpec) -> Result<()> {
        let names: Vec<String> = spec.wired_members.iter().map(|w| w.ifname.clone()).collect();
        if let Some(bad) = names.iter().find(|n| !cmd::valid_ifname(n)) {
            return Err(BackendError::Forbidden(format!("bad interface name {bad:?}")));
        }
        *lock(&self.inner.own_wired) = names;
        Ok(())
    }

    async fn restore_wired_standalone(&self, _spec: &LanSpec) -> Result<()> {
        lock(&self.inner.own_wired).clear();
        Ok(())
    }

    async fn apply_firewall(&self, plan: &FirewallPlan) -> Result<()> {
        let i = &self.inner;
        let wired: Vec<String> = lock(&i.own_wired).iter().filter(|w| i.sys.iface_exists(w)).cloned().collect();
        let text = crate::nft::generate(plan, &wired)?;
        i.write_journal("firewall.journal", "1")?;
        cmd::run_ok(&*i.runner, &["nft", "-f", "-"], Some(&text))?;
        let cidrs: Vec<String> =
            plan.nat.as_ref().map(|n| n.lan_cidrs.iter().map(|(a, p)| crate::nft::net(*a, *p)).collect()).unwrap_or_default();
        i.docker_allow(&cidrs);
        Ok(())
    }

    async fn firewall_intact(&self) -> Result<bool> {
        Ok(self.inner.sh(&["nft", "list", "table", "ip", NFT_TABLE]).is_ok_and(|o| o.ok() && o.stdout.contains("masquerade")))
    }

    async fn clear_firewall(&self) -> Result<()> {
        let i = &self.inner;
        let _ = i.sh(&["nft", "delete", "table", "ip", NFT_TABLE]); // already gone is fine
        i.docker_remove();
        let _ = std::fs::remove_file(i.journal("firewall.journal"));
        Ok(())
    }

    /// Lanloom never replaces a ruleset on Linux (its table hooks in by itself), so there is nothing to restore.
    async fn restore_stock_firewall(&self) -> Result<()> {
        Err(BackendError::Unsupported("restoring a stock firewall (not needed with nftables)"))
    }

    fn interface_bytes(&self, ifname: &str) -> Option<(u64, u64)> {
        self.inner.sys.bytes(ifname)
    }

    fn ethernet_ports(&self) -> Vec<EthernetPort> {
        let i = &self.inner;
        let s = i.sharing();
        let addrs = i.addrs(None);
        i.wired_ports()
            .into_iter()
            .map(|ifname| EthernetPort {
                service: ifname.clone(),
                hardware: i.sys.driver(&ifname).unwrap_or_else(|| "Ethernet".into()),
                present: true,
                ipv4: addrs.iter().find(|a| a.0 == ifname).map(|a| (a.1, a.2)),
                shared: s.ports.contains(&ifname),
                ifname,
            })
            .collect()
    }

    fn bridge_clients(&self, bridge: &str) -> Option<Vec<LanClient>> {
        let i = &self.inner;
        if bridge != BRIDGE || !i.sys.iface_exists(BRIDGE) {
            return None;
        }
        let o = i.sh(&["bridge", "-s", "fdb", "show", "br", BRIDGE]).ok().filter(cmd::Output::ok)?;
        Some(
            sysfs::parse_fdb(&o.stdout)
                .into_iter()
                // the core tells Wi-Fi from wired by the port name: Wi-Fi ports start with "ap"
                .map(|(mac, port, idle_secs)| LanClient { mac, via: if port == AP_IF { "ap0".into() } else { port }, idle_secs })
                .collect(),
        )
    }

    fn arp_table(&self) -> Vec<(String, Ipv4Addr, [u8; 6])> {
        self.inner.sys.arp()
    }

    fn interface_ipv4(&self, ifname: &str) -> Vec<(Ipv4Addr, u8)> {
        if !cmd::valid_ifname(ifname) {
            return Vec::new();
        }
        self.inner.addrs(Some(ifname)).into_iter().map(|(_, a, p)| (a, p)).collect()
    }

    fn lan_bridges(&self) -> Vec<(String, Ipv4Addr, u8)> {
        let i = &self.inner;
        if !i.sys.iface_exists(BRIDGE) {
            return Vec::new();
        }
        let (a, p) = i.addrs(Some(BRIDGE)).into_iter().map(|(_, a, p)| (a, p)).next().unwrap_or(i.lan_cidr);
        vec![(BRIDGE.into(), a, p)]
    }

    fn usb_phones(&self) -> Vec<UsbPhone> {
        // "Tethering" needs the kernel's interface as well: a phone offering RNDIS that no driver picked up (the
        // `rndis_host` module missing or blocked) cannot be used, and must not be retried as if it could.
        self.inner
            .sys
            .usb_devices()
            .into_iter()
            .map(|d| UsbPhone { serial: d.serial, name: d.name, tethering: d.tethering && d.ifname.is_some() })
            .collect()
    }

    async fn hotspot_settings(&self) -> Result<Option<HotspotSettings>> {
        let s = self.inner.sharing();
        Ok(Some(HotspotSettings { ssid: s.ssid, channel: s.channel, security: s.security, sharing_on: s.on }))
    }

    async fn set_hotspot_settings(&self, new: &HotspotSettings, password: Option<&str>) -> Result<HotspotApplied> {
        let i = &self.inner;
        if ![lan::SEC_WPA2, lan::SEC_MIXED, lan::SEC_WPA3].contains(&new.security.as_str()) {
            return Err(other(format!("Security “{}” is not offered.", new.security)));
        }
        if password.is_some_and(|p| !lan::password_ok(p)) {
            return Err(other("The password must be 8 to 63 characters from a standard keyboard."));
        }
        let mut rt = i.rt.lock().await;
        let s = {
            let mut s = lock(&i.sharing);
            s.ssid = new.ssid.clone();
            s.channel = new.channel;
            s.security = new.security.clone();
            if let Some(p) = password {
                s.password = Some(p.to_owned());
            }
            s.clone()
        };
        s.save(&i.journal("sharing.json")).map_err(|e| BackendError::os("saving the hotspot settings", &e))?;
        let wifi = s.ports.iter().find(|p| i.sys.is_wifi(p)).cloned();
        match wifi {
            Some(sta) if rt.wanted && s.on => {
                i.wifi_down(&mut rt);
                let r = i.wifi_up(&mut rt, &s, &sta).await;
                if r.is_err() {
                    i.wifi_down(&mut rt);
                }
                r.map(|()| HotspotApplied { restarted: true, back_up: true })
            }
            _ => Ok(HotspotApplied { restarted: false, back_up: false }),
        }
    }

    fn sharing_ports(&self) -> Vec<SharingPort> {
        let i = &self.inner;
        let s = i.sharing();
        let mut out = Vec::new();
        if let Some(w) = i.wifi_if() {
            out.push(SharingPort { shared: s.ports.contains(&w), ifname: w, name: "Wi-Fi".into(), wifi: true, present: true });
        }
        for p in i.wired_ports() {
            let name = i.sys.driver(&p).map_or_else(|| "Ethernet".to_owned(), |d| format!("Ethernet ({d})"));
            out.push(SharingPort { shared: s.ports.contains(&p), ifname: p, name, wifi: false, present: true });
        }
        // chosen earlier, unplugged now: still listed so it can be unticked
        for p in &s.ports {
            if !out.iter().any(|o| &o.ifname == p) {
                out.push(SharingPort { ifname: p.clone(), name: "Ethernet (unplugged)".into(), wifi: false, present: false, shared: true });
            }
        }
        out
    }

    async fn set_internet_sharing(&self, on: bool, ports: &[String]) -> Result<HotspotApplied> {
        let i = &self.inner;
        if let Some(bad) = ports.iter().find(|p| !cmd::valid_ifname(p)) {
            return Err(BackendError::Forbidden(format!("bad interface name {bad:?}")));
        }
        let mut rt = i.rt.lock().await;
        let s = {
            let mut s = lock(&i.sharing);
            if on && ports.iter().any(|p| i.sys.is_wifi(p)) && !s.password.as_deref().is_some_and(lan::password_ok) {
                return Err(other("Set the hotspot's name and password first (lanloomctl hotspot --ssid … --password …)."));
            }
            s.on = on;
            if on {
                s.ports = ports.to_vec();
            }
            s.clone()
        };
        s.save(&i.journal("sharing.json")).map_err(|e| BackendError::os("saving the sharing settings", &e))?;
        if !rt.wanted {
            return Ok(HotspotApplied { restarted: false, back_up: false }); // takes effect when routing starts
        }
        let was_up = i.sys.iface_exists(BRIDGE);
        i.lan_down(&mut rt);
        if !on {
            return Ok(HotspotApplied { restarted: was_up, back_up: false });
        }
        i.lan_up(&mut rt).await?;
        if let Some(e) = rt.port_errors.first() {
            return Err(other(e));
        }
        Ok(HotspotApplied { restarted: was_up, back_up: true })
    }

    fn internet_sharing_on(&self) -> Option<bool> {
        Some(lock(&self.inner.sharing).on)
    }

    /// The machine's own Wi-Fi connection (a default route on a Wi-Fi interface that is not our access point).
    fn wifi_uplink(&self) -> Option<WifiUplink> {
        let i = &self.inner;
        let r = i.sys.default_routes().into_iter().find(|r| r.ifname != AP_IF && i.sys.is_wifi(&r.ifname))?;
        let (ifname, addr, prefix) = i.addrs(Some(&r.ifname)).into_iter().next()?;
        Some(WifiUplink { ifname, addr, prefix })
    }

    /// Stay awake while routing: an idle lock that ends with the broker. A machine without systemd-logind simply
    /// has none (not a router fault).
    fn hold_awake(&self, reason: &str) -> Result<AwakeToken> {
        let i = &self.inner;
        let d = match i.inhibit("idle", reason) {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!("no idle lock ({e}): the machine may go to sleep while routing");
                None
            }
        };
        let t = i.next_token.fetch_add(1, Ordering::Relaxed);
        lock(&i.awake).insert(t, d);
        Ok(AwakeToken(t))
    }

    fn release_awake(&self, token: AwakeToken) -> Result<()> {
        if let Some(mut d) = lock(&self.inner.awake).remove(&token.0) {
            stop(&mut d);
        }
        Ok(())
    }

    fn ack_sleep(&self, _ack: SleepAckToken) -> Result<()> {
        Ok(())
    }

    /// Lid-closed mode: logind does not suspend on lid close while this lock is held. It ends with the broker
    /// (the helper's stdin is ours), so a crash cannot leave the machine awake in a bag.
    async fn enable_lid_mode(&self, _spec: &LidModeSpec) -> Result<()> {
        let i = &self.inner;
        let mut lid = lock(&i.lid);
        if !alive(&mut lid) {
            stop(&mut lid);
            *lid = Some(i.inhibit("handle-lid-switch", "lid closed mode")?);
        }
        Ok(())
    }

    async fn disable_lid_mode(&self) -> Result<()> {
        stop(&mut lock(&self.inner.lid));
        Ok(())
    }

    async fn recover_from_crash(&self, _resume: bool) -> Result<RecoveryReport> {
        let i = &self.inner;
        let mut rep = RecoveryReport::default();
        let mut rt = i.rt.lock().await;
        // helpers of a broker that died (ours die with us: only another process's are in the journal)
        if let Ok(text) = std::fs::read_to_string(i.journal("lan.journal"))
            && let Ok(j) = serde_json::from_str::<LanJournal>(&text)
        {
            for (name, pid) in &j.pids {
                if kill_stale(&i.sys, name, *pid) {
                    tracing::info!("ended a left-over {name} (pid {pid})");
                }
            }
            for m in j.members {
                if !rt.members.contains(&m) {
                    rt.members.push(m);
                }
            }
            rep.restored_wired_standalone = !rt.members.is_empty();
        }
        if !rt.wanted && (i.sys.iface_exists(BRIDGE) || i.sys.iface_exists(AP_IF)) {
            i.lan_down(&mut rt);
            rep.disabled_stale_carrier = true;
        }
        drop(rt);
        if i.journal("firewall.journal").exists() || i.journal("docker.journal").exists() {
            self.clear_firewall().await?;
            rep.removed_stale_anchor = true;
        }
        if let Ok(text) = std::fs::read_to_string(i.journal("uplink.journal")) {
            if let Some((ifname, gw)) = text.trim().split_once(' ')
                && cmd::valid_ifname(ifname)
                && let Ok(gw) = gw.parse()
            {
                i.drop_uplink_route(ifname, gw);
            }
            let _ = std::fs::remove_file(i.journal("uplink.journal"));
            rep.removed_stale_uplink = true;
        }
        if i.journal("forwarding.journal").exists() {
            self.set_ip_forwarding(false).await?;
        }
        Ok(rep)
    }
}
