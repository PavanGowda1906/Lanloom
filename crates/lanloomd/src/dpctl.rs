//! Spawns and feeds `lanloom-dataplane` (PLAN.md §2.2): binds the DNS sockets as root, passes them (plus the phone-link
//! engine fds for `Dataplane` placement) over SCM_RIGHTS with the `Init` message, then forwards phone-DNS updates.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};

use router_core::config::Config;
use router_core::dp::{DnsInit, DpMsg, Init};
use router_core::ipc::encode;
use router_core::supervisor::{DataPlane, DpOutcome, LinkFds};

use crate::fdpass;

pub const CTL_FD: i32 = 3;

pub struct DataplaneProc {
    cfg: Config,
    binary: PathBuf,
    child: Option<Child>,
    ctl: Option<UnixStream>,
    phone_dns: Vec<Ipv4Addr>,
    dns_port: Option<u16>,
    /// The phone link to drive (set by the supervisor with the resolved phone).
    link_spec: Option<platform::PhoneLinkSpec>,
    /// Current local names (also given to a restarted data plane).
    local_names: Option<Vec<(String, Ipv4Addr)>>,
    /// LAN subnets allowed to query (live; also given to a restarted data plane).
    allowed: Option<Vec<(Ipv4Addr, u8)>>,
    /// Serve DNS (routing on); false: carry only the phone-link engine.
    dns_wanted: bool,
}

impl DataplaneProc {
    pub fn new(cfg: Config) -> Self {
        let binary = if cfg.dataplane.binary.is_empty() {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("lanloom-dataplane")))
                .unwrap_or_else(|| PathBuf::from("lanloom-dataplane"))
        } else {
            PathBuf::from(&cfg.dataplane.binary)
        };
        Self { cfg, binary, child: None, ctl: None, phone_dns: Vec::new(), dns_port: None, link_spec: None, local_names: None, allowed: None, dns_wanted: true }
    }

    /// DNS sockets on the wildcard address: bindable before Internet Sharing creates 192.168.2.1, so the data plane
    /// (and the phone-link engine inside it) never has to be restarted when Sharing comes up. Port 53 is normally
    /// mDNSResponder's (`*:53`), so the fallback port is used with an `rdr` from 192.168.2.1:53; the anchor only
    /// admits LAN clients to it.
    fn bind(&self) -> std::io::Result<(UdpSocket, TcpListener, u16)> {
        let ip = if self.cfg.dns.listen.is_loopback() { self.cfg.dns.listen } else { std::net::Ipv4Addr::UNSPECIFIED };
        let attempt = |port: u16| -> std::io::Result<(UdpSocket, TcpListener, u16)> {
            let udp = UdpSocket::bind(SocketAddrV4::new(ip, port))?;
            let port = udp.local_addr()?.port();
            Ok((udp, TcpListener::bind(SocketAddrV4::new(ip, port))?, port))
        };
        // Port 0 = ephemeral (tests): the UDP-chosen port can already be taken for TCP, so retry a few fresh ports
        // instead of silently landing on the fallback port.
        let first = |port: u16| -> std::io::Result<(UdpSocket, TcpListener, u16)> {
            let tries = if port == 0 { 8 } else { 1 };
            let mut last = None;
            for _ in 0..tries {
                match attempt(port) {
                    Ok(v) => return Ok(v),
                    Err(e) => last = Some(e),
                }
            }
            Err(last.unwrap_or_else(|| std::io::Error::other("bind")))
        };
        first(self.cfg.dns.port).or_else(|_| first(self.cfg.dns.fallback_port))
    }

    fn send(&mut self, m: &DpMsg) {
        if let (Some(s), Ok(b)) = (self.ctl.as_mut(), encode(m))
            && let Err(e) = s.write_all(&b)
        {
            tracing::warn!("dataplane ctl write: {e}");
        }
    }
}

impl DataplaneProc {
    /// The running data plane's pid (diagnostics).
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Spawn with optional DNS sockets and the link fds (both may be absent only in tests).
    fn spawn(&mut self, dns: Option<(UdpSocket, TcpListener)>, link_fds: Vec<OwnedFd>) -> Result<(), String> {
        let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
        let theirs_fd: OwnedFd = theirs.into();
        let raw = theirs_fd.as_raw_fd();
        let mut cmd = Command::new(&self.binary);
        cmd.env("LANLOOM_CTL_FD", CTL_FD.to_string());
        // SAFETY: only async-signal-safe dup2 between fork and exec; it places the socket at fd 3 (no CLOEXEC).
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(raw, CTL_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", self.binary.display()))?;
        drop(theirs_fd);
        let link = if link_fds.is_empty() { None } else { Some(self.link_spec.clone().unwrap_or_else(|| self.cfg.phone_link_spec())) };
        let init = DpMsg::Init(Init {
            dns: DnsInit {
                upstreams: self.cfg.dns.upstreams.clone(),
                phone_fallback: if self.cfg.dns.phone_dns_fallback { self.phone_dns.clone() } else { vec![] },
                local_domain: self.cfg.dns.local_domain.clone(),
                local_records: self
                    .local_names
                    .clone()
                    .unwrap_or_else(|| self.cfg.dns.local_records.iter().map(|r| (r.name.clone(), r.addr)).collect()),
                cache_entries: self.cfg.dns.cache_entries,
                allowed: self.allowed.clone().unwrap_or_else(|| self.cfg.nat_cidrs()),
            },
            dns_sockets: dns.is_some(),
            link,
            drop_privileges: self.cfg.dataplane.drop_privileges,
            sandbox: self.cfg.dataplane.sandbox,
        });
        let body = encode(&init).map_err(|e| e.to_string())?;
        let mut fds = Vec::new();
        if let Some((udp, tcp)) = &dns {
            fds.push(udp.as_raw_fd());
            fds.push(tcp.as_raw_fd());
        }
        fds.extend(link_fds.iter().map(fdpass::raw));
        if let Err(e) = fdpass::send_fds(ours.as_raw_fd(), &body, &fds) {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("send fds: {e}"));
        }
        self.child = Some(child);
        // The broker's loop writes to it: a data plane that stops reading (hung, or compromised) must not be able to
        // freeze the root broker. A write that cannot finish within a second fails instead (and is logged).
        let _ = ours.set_write_timeout(Some(std::time::Duration::from_secs(1)));
        self.ctl = Some(ours);
        self.dns_port = None;
        Ok(())
    }
}

impl DataPlane for DataplaneProc {
    fn ensure(&mut self, link_fds: &mut LinkFds<'_>) -> DpOutcome {
        let running = self.alive();
        if !self.dns_wanted {
            // Routing off, the Mac online through the phone: the engine only, nothing listening on port 53.
            if running && self.dns_port.is_none() {
                return DpOutcome { running, dns_port: None, error: None };
            }
            self.stop();
            let fds = match link_fds() {
                Ok(f) => f,
                Err(e) => return DpOutcome { running: false, dns_port: None, error: Some(format!("link fds: {e}")) },
            };
            if fds.is_empty() {
                return DpOutcome { running: false, dns_port: None, error: None };
            }
            return match self.spawn(None, fds) {
                Ok(()) => DpOutcome { running: true, dns_port: None, error: None },
                Err(e) => DpOutcome { running: false, dns_port: None, error: Some(e) },
            };
        }
        if running && self.dns_port.is_some() {
            return DpOutcome { running, dns_port: self.dns_port, error: None };
        }
        let dns = self.bind().map_err(|e| format!("bind DNS on {}: {e}", self.cfg.dns.listen));
        if running && let Err(e) = dns {
            // Engine-only process stays up; DNS retried on a later pass (Internet Sharing still off).
            return DpOutcome { running, dns_port: None, error: Some(e) };
        }
        // (Re)spawn: first start, or DNS just became bindable (one ~0.5 s engine re-open, once).
        self.stop();
        let fds = match link_fds() {
            Ok(f) => f,
            Err(e) => return DpOutcome { running: false, dns_port: None, error: Some(format!("link fds: {e}")) },
        };
        let (sockets, port, dns_err) = match dns {
            Ok((u, t, p)) => (Some((u, t)), Some(p), None),
            Err(e) => (None, None, Some(e)),
        };
        if sockets.is_none() && fds.is_empty() {
            return DpOutcome { running: false, dns_port: None, error: dns_err };
        }
        match self.spawn(sockets, fds) {
            Ok(()) => {
                self.dns_port = port;
                DpOutcome { running: true, dns_port: port, error: dns_err }
            }
            Err(e) => DpOutcome { running: false, dns_port: None, error: Some(e) },
        }
    }

    fn alive(&mut self) -> bool {
        match self.child.as_mut().map(|c| c.try_wait()) {
            Some(Ok(None)) => true,
            Some(Ok(Some(st))) => {
                tracing::warn!("lanloom-dataplane exited: {st}");
                false
            }
            Some(Err(e)) => {
                tracing::warn!("lanloom-dataplane wait: {e}");
                false
            }
            None => false,
        }
    }

    fn stop(&mut self) {
        // Best effort: the process may already be gone (EPIPE is expected then).
        if let (Some(s), Ok(b)) = (self.ctl.as_mut(), encode(&DpMsg::Shutdown)) {
            let _ = s.write_all(&b);
        }
        self.ctl = None;
        self.dns_port = None;
        if let Some(mut c) = self.child.take() {
            // Give it a moment to exit on Shutdown/EOF (engine releases USB cleanly), then make sure.
            for _ in 0..20 {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn set_local_names(&mut self, records: Vec<(String, Ipv4Addr)>) {
        if self.local_names.as_ref() != Some(&records) {
            self.local_names = Some(records.clone());
            self.send(&DpMsg::SetLocalNames { records });
        }
    }

    fn set_link_spec(&mut self, spec: Option<platform::PhoneLinkSpec>) {
        self.link_spec = spec;
    }

    fn set_dns_wanted(&mut self, on: bool) {
        self.dns_wanted = on;
    }

    fn set_allowed(&mut self, nets: Vec<(Ipv4Addr, u8)>) {
        if self.allowed.as_ref() != Some(&nets) {
            self.allowed = Some(nets.clone());
            self.send(&DpMsg::SetAllowed { nets });
        }
    }

    fn set_dns(&mut self, upstreams: Vec<Ipv4Addr>, phone_fallback: bool) {
        if self.cfg.dns.upstreams == upstreams && self.cfg.dns.phone_dns_fallback == phone_fallback {
            return;
        }
        let was_fallback = self.cfg.dns.phone_dns_fallback;
        self.cfg.dns.upstreams = upstreams.clone();
        self.cfg.dns.phone_dns_fallback = phone_fallback;
        self.send(&DpMsg::SetUpstreams { servers: upstreams });
        if was_fallback != phone_fallback {
            let servers = if phone_fallback { self.phone_dns.clone() } else { Vec::new() };
            self.send(&DpMsg::SetPhoneDns { servers });
        }
    }

    fn set_phone_dns(&mut self, servers: Vec<Ipv4Addr>) {
        if servers != self.phone_dns {
            self.phone_dns = servers.clone();
            if self.cfg.dns.phone_dns_fallback {
                self.send(&DpMsg::SetPhoneDns { servers });
            }
        }
    }
}

impl Drop for DataplaneProc {
    fn drop(&mut self) {
        self.stop();
    }
}
