//! lanloom-dataplane (PLAN.md §2.2): started by the broker with a socketpair at fd 3 (`LANLOOM_CTL_FD`). Receives `Init`
//! and fds (DNS udp/tcp, plus phone-link BPF and engine control) over SCM_RIGHTS, drops to `nobody`, optionally
//! applies `sandbox_init`, then serves DNS (and runs the phone-link engine for `Dataplane` placement). Exits when the
//! broker closes the socket or sends `Shutdown`.

#[cfg(unix)]
fn main() {
    use std::process::exit;
    let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).with_ansi(false).with_env_filter("info").try_init();
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime: {e}");
            exit(1);
        }
    };
    match rt.block_on(dataplane::run()) {
        Ok(()) => exit(0),
        Err(e) => {
            eprintln!("lanloom-dataplane: {e}");
            exit(1);
        }
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("lanloom-dataplane: Windows runs the data plane in-process (PLAN.md §2.4); not built for v1");
    std::process::exit(1);
}

#[cfg(unix)]
mod dataplane {
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::Arc;
    use std::time::Duration;

    use net_services::dns::{Forwarder, ForwarderConfig, serve_tcp, serve_udp};
    use router_core::dp::{DpMsg, Init, sandbox_profile};
    use router_core::ipc::Decoder;
    use tokio::io::AsyncReadExt;

    fn recv_init(ctl: &OwnedFd) -> io::Result<(Init, Vec<OwnedFd>)> {
        let mut buf = vec![0u8; 64 * 1024];
        let (n, fds) = recv_fds(ctl.as_raw_fd(), &mut buf)?;
        let mut d = Decoder::default();
        d.feed(&buf[..n]);
        match d.next_msg::<DpMsg>() {
            Ok(Some(DpMsg::Init(i))) => Ok((i, fds)),
            other => Err(io::Error::other(format!("expected Init, got {other:?}"))),
        }
    }

    /// SCM_RIGHTS receive (same wire format as lanloomd's fdpass).
    fn recv_fds(sock: i32, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        const MAX: usize = 8;
        // SAFETY: pure size computation.
        let space = unsafe { libc::CMSG_SPACE((MAX * size_of::<i32>()) as u32) } as usize;
        let mut cbuf = vec![0u8; space];
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        // SAFETY: zeroed msghdr is valid; buffers outlive the call.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: as above.
        let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fds = Vec::new();
        // SAFETY: walk the control messages the kernel wrote.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / size_of::<i32>();
                    let data = libc::CMSG_DATA(c).cast::<i32>();
                    for i in 0..count {
                        fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i))));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        Ok((n as usize, fds))
    }

    fn drop_to_nobody() -> io::Result<()> {
        // SAFETY: plain credential syscalls; order gid → groups → uid.
        unsafe {
            if libc::geteuid() != 0 {
                return Ok(()); // already unprivileged (dev)
            }
            let pw = libc::getpwnam(c"nobody".as_ptr());
            if pw.is_null() {
                return Err(io::Error::other("no user nobody"));
            }
            let (uid, gid) = ((*pw).pw_uid, (*pw).pw_gid);
            if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setuid(0) == 0 {
                return Err(io::Error::other("privileges not dropped"));
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn apply_sandbox(profile: &str) -> io::Result<()> {
        unsafe extern "C" {
            fn sandbox_init(profile: *const libc::c_char, flags: u64, err: *mut *mut libc::c_char) -> libc::c_int;
            fn sandbox_free_error(err: *mut libc::c_char);
        }
        let p = std::ffi::CString::new(profile).map_err(io::Error::other)?;
        let mut err: *mut libc::c_char = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated profile; error string freed with the matching API.
        let r = unsafe { sandbox_init(p.as_ptr(), 0, &mut err) };
        if r != 0 {
            let msg = if err.is_null() {
                "sandbox_init failed".to_owned()
            } else {
                // SAFETY: err is a C string owned by the sandbox library.
                let s = unsafe { std::ffi::CStr::from_ptr(err) }.to_string_lossy().into_owned();
                unsafe { sandbox_free_error(err) };
                s
            };
            return Err(io::Error::other(msg));
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn apply_sandbox(_profile: &str) -> io::Result<()> {
        Ok(())
    }

    /// Serve DNS over UDP; if the socket keeps failing every receive (seen live: EINVAL on all receives of some
    /// launches), re-create it on the same address (the fallback port needs no privileges). If that fails 3 times
    /// the process exits, and the broker restarts the data plane.
    async fn udp_self_healing(first: Arc<tokio::net::UdpSocket>, addr: SocketAddr, fwd: Arc<Forwarder>) {
        let mut sock = Some(first);
        let mut failed_binds = 0u32;
        loop {
            if let Some(s) = sock.take() {
                match serve_udp(s, Arc::clone(&fwd)).await {
                    Ok(()) => return,
                    Err(e) => tracing::warn!("dns udp socket broken: {e}; re-creating it on {addr}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            match tokio::net::UdpSocket::bind(addr).await {
                Ok(s) => {
                    tracing::info!("dns udp socket re-created on {addr}");
                    sock = Some(Arc::new(s));
                    failed_binds = 0;
                }
                Err(e) => {
                    failed_binds += 1;
                    tracing::error!("re-binding dns udp on {addr}: {e} (attempt {failed_binds})");
                    if failed_binds >= 3 {
                        tracing::error!("dns cannot be served; exiting so the broker restarts the data plane");
                        std::process::exit(3);
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    fn sockaddrs(v: &[Ipv4Addr]) -> Vec<SocketAddr> {
        v.iter().map(|a| SocketAddr::new((*a).into(), 53)).collect()
    }

    /// launchd starts daemons with 256 open files; many slow DNS lookups at once need more (one socket per server).
    fn raise_file_limit() {
        let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: valid out and in pointers.
        unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < 4096 {
                l.rlim_cur = l.rlim_max.min(4096);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &l) != 0 {
                    tracing::warn!("raising the open-file limit: {}", io::Error::last_os_error());
                } else {
                    tracing::info!("open-file limit raised to {}", l.rlim_cur);
                }
            }
        }
    }

    pub async fn run() -> io::Result<()> {
        raise_file_limit();
        let fd: i32 = std::env::var("LANLOOM_CTL_FD").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
        // SAFETY: the broker placed our end of the socketpair at this fd for us to own.
        let ctl = unsafe { OwnedFd::from_raw_fd(fd) };
        let (init, mut fds) = recv_init(&ctl)?;
        let n_dns = if init.dns_sockets { 2 } else { 0 };
        if fds.len() < n_dns {
            return Err(io::Error::other("missing DNS sockets"));
        }
        let link_fds: Vec<OwnedFd> = fds.drain(n_dns..).collect();
        let dns_fds = if init.dns_sockets {
            let tcp_fd = fds.pop().ok_or_else(|| io::Error::other("tcp fd"))?;
            let udp_fd = fds.pop().ok_or_else(|| io::Error::other("udp fd"))?;
            Some((udp_fd, tcp_fd))
        } else {
            None
        };
        if init.drop_privileges {
            drop_to_nobody()?;
        }
        if init.sandbox
            && let Err(e) = apply_sandbox(&sandbox_profile(init.link.is_some()))
        {
            tracing::warn!("sandbox_init (best-effort): {e}");
        }
        let fwd = Forwarder::new(ForwarderConfig {
            upstreams: sockaddrs(&init.dns.upstreams),
            local_domain: init.dns.local_domain.clone(),
            local_records: init.dns.local_records.clone(),
            cache_entries: init.dns.cache_entries,
            upstream_timeout: Duration::from_secs(2),
            allowed: init.dns.allowed.clone(),
        });
        fwd.set_fallback(sockaddrs(&init.dns.phone_fallback));
        if let Some((udp_fd, tcp_fd)) = dns_fds {
            let udp = std::net::UdpSocket::from(udp_fd);
            udp.set_nonblocking(true)?;
            let tcp = std::net::TcpListener::from(tcp_fd);
            tcp.set_nonblocking(true)?;
            let addr = udp.local_addr()?;
            let first = Arc::new(tokio::net::UdpSocket::from_std(udp)?);
            tokio::spawn(udp_self_healing(first, addr, Arc::clone(&fwd)));
            tokio::spawn(serve_tcp(tokio::net::TcpListener::from_std(tcp)?, Arc::clone(&fwd)));
        }
        tracing::info!("dns serving: {}; link engine here: {}", init.dns_sockets, init.link.is_some());

        // The engine ending is fatal for this process: exiting lets the broker see it (try_wait) and restart us with
        // fresh fds, instead of a live process with a dead link.
        let (engine_done_tx, mut engine_done) = tokio::sync::oneshot::channel::<()>();
        #[cfg(target_os = "macos")]
        if let Some(spec) = init.link.clone() {
            use platform::{LinkEngine, PlatformBackend};
            type Engine = <backend_macos::MacBackend as PlatformBackend>::LinkEngine;
            let mut link_fds = link_fds;
            let control = link_fds.pop().ok_or_else(|| io::Error::other("link control fd"))?;
            tokio::spawn(async move {
                if let Err(e) = Engine::run(spec, link_fds, control).await {
                    tracing::error!("link engine: {e}");
                }
                let _ = engine_done_tx.send(());
            });
        } else {
            drop(engine_done_tx);
        }
        #[cfg(not(target_os = "macos"))]
        {
            drop(link_fds);
            drop(engine_done_tx);
        }
        let engine_here = init.link.is_some();

        // Control messages until EOF / Shutdown.
        let std_ctl = std::os::unix::net::UnixStream::from(ctl);
        std_ctl.set_nonblocking(true)?;
        let mut ctl = tokio::net::UnixStream::from_std(std_ctl)?;
        let mut d = Decoder::default();
        let mut buf = vec![0u8; 4096];
        loop {
            let n = tokio::select! {
                n = ctl.read(&mut buf) => n?,
                _ = &mut engine_done, if engine_here => return Err(io::Error::other("phone-link engine ended")),
            };
            if n == 0 {
                return Ok(());
            }
            d.feed(&buf[..n]);
            while let Some(m) = d.next_msg::<DpMsg>().map_err(io::Error::other)? {
                match m {
                    DpMsg::SetPhoneDns { servers } => fwd.set_fallback(sockaddrs(&servers)),
                    DpMsg::SetUpstreams { servers } => fwd.set_upstreams(sockaddrs(&servers)),
                    DpMsg::SetLocalNames { records } => fwd.set_local_names(&records),
                    DpMsg::SetAllowed { nets } => fwd.set_allowed(nets),
                    DpMsg::Shutdown => return Ok(()),
                    DpMsg::Init(_) => {}
                }
            }
        }
    }
}
