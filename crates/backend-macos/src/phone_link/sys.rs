//! macOS syscalls for the phone link, no shell-outs (PLAN.md O-R4):
//! - `feth` pair: SIOCIFCREATE, SIOCSDRVSPEC(IF_FAKE_S_CMD_SET_PEER), SIOCSIFLLADDR, SIOCSIFFLAGS, SIOCIFDESTROY;
//! - addresses: SIOCAIFADDR / SIOCDIFADDR;
//! - ARP refresh: AF_ROUTE RTM_DELETE of the gateway's link-layer entry (scoped to the interface);
//! - BPF on the driver-side peer (`feth1`), as an async `HostRx`/`HostTx` pair.
//!
//! ABI notes cross-checked against TetherKitNext `darwin_abi.h` (MIT): `struct ifdrv` is 40 bytes,
//! SIOCSDRVSPEC = 0x8028697B, `if_fake_request` is 160 bytes with 32 reserved zero bytes. Every call here needs root;
//! none run in the unit tests (they only check layouts and ioctl numbers).

use std::ffi::CString;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use tokio::io::unix::AsyncFd;

use super::engine::{HostRx, HostTx};
use super::wire::Mac;

// ---------------------------------------------------------------- ioctl numbers (BSD <sys/ioccom.h>)

const IOCPARM_MASK: u64 = 0x1fff;
const IOC_OUT: u64 = 0x4000_0000;
const IOC_IN: u64 = 0x8000_0000;
const IOC_INOUT: u64 = IOC_IN | IOC_OUT;

const fn ioc(inout: u64, group: u8, num: u8, len: usize) -> u64 {
    inout | (((len as u64) & IOCPARM_MASK) << 16) | ((group as u64) << 8) | num as u64
}
const fn iow(g: u8, n: u8, len: usize) -> u64 {
    ioc(IOC_IN, g, n, len)
}
const fn iowr(g: u8, n: u8, len: usize) -> u64 {
    ioc(IOC_INOUT, g, n, len)
}

pub const IFNAMSIZ: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IfReq {
    pub name: [u8; IFNAMSIZ],
    pub data: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockaddrIn {
    pub len: u8,
    pub family: u8,
    pub port: u16,
    pub addr: [u8; 4],
    pub zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IfAliasReq {
    pub name: [u8; IFNAMSIZ],
    pub addr: SockaddrIn,
    pub broadaddr: SockaddrIn,
    pub mask: SockaddrIn,
}

#[repr(C)]
pub struct IfDrv {
    pub name: [u8; IFNAMSIZ],
    pub cmd: u64,
    pub len: usize,
    pub data: *mut libc::c_void,
}

#[repr(C)]
pub struct FakeRequest {
    pub reserved: [u64; 4],
    pub peer_name: [u8; 128],
}

pub const SIOCSIFFLAGS: u64 = iow(b'i', 16, size_of::<IfReq>());
pub const SIOCGIFFLAGS: u64 = iowr(b'i', 17, size_of::<IfReq>());
pub const SIOCDIFADDR: u64 = iow(b'i', 25, size_of::<IfReq>());
pub const SIOCAIFADDR: u64 = iow(b'i', 26, size_of::<IfAliasReq>());
pub const SIOCSIFLLADDR: u64 = iow(b'i', 60, size_of::<IfReq>());
pub const SIOCIFCREATE: u64 = iowr(b'i', 120, size_of::<IfReq>());
pub const SIOCIFDESTROY: u64 = iow(b'i', 121, size_of::<IfReq>());
pub const SIOCSDRVSPEC: u64 = iow(b'i', 123, size_of::<IfDrv>());
const IF_FAKE_S_CMD_SET_PEER: u64 = 1;

pub const BIOCSBLEN: u64 = iowr(b'B', 102, 4);
pub const BIOCGBLEN: u64 = ioc(IOC_OUT, b'B', 102, 4);
pub const BIOCSETIF: u64 = iow(b'B', 108, size_of::<IfReq>());
pub const BIOCSRTIMEOUT: u64 = iow(b'B', 109, 16);
pub const BIOCIMMEDIATE: u64 = iow(b'B', 112, 4);
pub const BIOCSHDRCMPLT: u64 = iow(b'B', 117, 4);
pub const BIOCSSEESENT: u64 = iow(b'B', 119, 4);
pub const BIOCSBATCHWRITE: u64 = iow(b'B', 143, 4);

const IFF_UP: u16 = 0x1;
const AF_LINK: u8 = 18;
const AF_INET: u8 = 2;

fn ifname(name: &str) -> io::Result<[u8; IFNAMSIZ]> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() >= IFNAMSIZ || b.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad interface name"));
    }
    let mut out = [0u8; IFNAMSIZ];
    out[..b.len()].copy_from_slice(b);
    Ok(out)
}

fn sin(a: Ipv4Addr) -> SockaddrIn {
    SockaddrIn { len: 16, family: AF_INET, port: 0, addr: a.octets(), zero: [0; 8] }
}

/// AF_INET datagram socket used as the ioctl handle.
/// Take ownership of a fresh descriptor and mark it close-on-exec: the broker runs as root and spawns the data plane
/// (as `nobody`), which must not inherit raw sockets or the BPF device. macOS has no `SOCK_CLOEXEC`, so the flag is
/// set right after creation.
fn own_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, valid descriptor nobody else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: fcntl on a descriptor we own.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

struct IoctlSock(OwnedFd);

impl IoctlSock {
    fn new() -> io::Result<Self> {
        // SAFETY: plain socket(2); the fd is immediately owned.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        Ok(Self(own_cloexec(fd)?))
    }

    /// SAFETY contract: `arg` must point to a properly sized, initialised struct for `req`.
    unsafe fn ioctl<T>(&self, req: u64, arg: *mut T) -> io::Result<()> {
        // SAFETY: forwarded caller contract.
        let r = unsafe { libc::ioctl(self.0.as_raw_fd(), req as libc::c_ulong, arg) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn simple(&self, req: u64, name: &str) -> io::Result<()> {
        let mut r = IfReq { name: ifname(name)?, data: [0; 16] };
        // SAFETY: IfReq is the documented argument for these requests.
        unsafe { self.ioctl(req, &mut r) }
    }

    fn set_up(&self, name: &str) -> io::Result<()> {
        let mut r = IfReq { name: ifname(name)?, data: [0; 16] };
        // SAFETY: SIOCGIFFLAGS/SIOCSIFFLAGS take an ifreq; flags are the first short of the union.
        unsafe { self.ioctl(SIOCGIFFLAGS, &mut r)? };
        let flags = u16::from_ne_bytes([r.data[0], r.data[1]]) | IFF_UP;
        r.data[0..2].copy_from_slice(&flags.to_ne_bytes());
        // SAFETY: as above.
        unsafe { self.ioctl(SIOCSIFFLAGS, &mut r) }
    }
}

pub fn if_exists(name: &str) -> bool {
    CString::new(name).map(|c| {
        // SAFETY: valid NUL-terminated string.
        unsafe { libc::if_nametoindex(c.as_ptr()) != 0 }
    })
    .unwrap_or(false)
}

/// The link-layer (MAC) address of an interface, via getifaddrs/AF_LINK. `None` if absent.
pub fn if_lladdr(name: &str) -> Option<[u8; 6]> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a list we walk read-only and free with freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return None;
        }
        let mut out = None;
        let mut p = head;
        while !p.is_null() {
            let a = (*p).ifa_addr;
            if !a.is_null()
                && i32::from((*a).sa_family) == libc::AF_LINK
                && std::ffi::CStr::from_ptr((*p).ifa_name).to_bytes() == name.as_bytes()
            {
                let dl = a.cast::<libc::sockaddr_dl>();
                let (nlen, alen) = (usize::from((*dl).sdl_nlen), usize::from((*dl).sdl_alen));
                if alen == 6 {
                    let data = std::ptr::addr_of!((*dl).sdl_data).cast::<u8>();
                    let mut m = [0u8; 6];
                    std::ptr::copy_nonoverlapping(data.add(nlen), m.as_mut_ptr(), 6);
                    out = Some(m);
                }
                break;
            }
            p = (*p).ifa_next;
        }
        libc::freeifaddrs(head);
        out
    }
}

pub fn if_index(name: &str) -> io::Result<u32> {
    let c = CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul"))?;
    // SAFETY: valid NUL-terminated string.
    let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if i == 0 { Err(io::Error::last_os_error()) } else { Ok(i) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FethPair {
    /// Host side: carries the address; the Mac's stack sees the phone here.
    pub host: String,
    /// Driver side: BPF is bound here.
    pub peer: String,
}

/// Create `fethN`/`fethN+1` (first free even N), peer them, set the fixed host MAC, bring both up.
pub fn create_feth_pair(host_mac: Mac) -> io::Result<FethPair> {
    let s = IoctlSock::new()?;
    let n = (0..64)
        .step_by(2)
        .find(|n| !if_exists(&format!("feth{n}")) && !if_exists(&format!("feth{}", n + 1)))
        .ok_or_else(|| io::Error::other("no free feth pair"))?;
    let pair = FethPair { host: format!("feth{n}"), peer: format!("feth{}", n + 1) };
    s.simple(SIOCIFCREATE, &pair.host)?;
    if let Err(e) = (|| {
        s.simple(SIOCIFCREATE, &pair.peer)?;
        let mut fr = FakeRequest { reserved: [0; 4], peer_name: [0; 128] };
        fr.peer_name[..pair.peer.len()].copy_from_slice(pair.peer.as_bytes());
        let mut drv = IfDrv {
            name: ifname(&pair.host)?,
            cmd: IF_FAKE_S_CMD_SET_PEER,
            len: size_of::<FakeRequest>(),
            data: (&mut fr as *mut FakeRequest).cast(),
        };
        // SAFETY: IfDrv points at a live FakeRequest of the advertised length for the duration of the call.
        unsafe { s.ioctl(SIOCSDRVSPEC, &mut drv)? };
        let mut r = IfReq { name: ifname(&pair.host)?, data: [0; 16] };
        r.data[0] = 6; // sa_len = ETHER_ADDR_LEN (as ifconfig does)
        r.data[1] = AF_LINK;
        r.data[2..8].copy_from_slice(&host_mac);
        // SAFETY: SIOCSIFLLADDR takes an ifreq with a sockaddr in the union.
        unsafe { s.ioctl(SIOCSIFLLADDR, &mut r)? };
        s.set_up(&pair.host)?;
        s.set_up(&pair.peer)
    })() {
        let _ = destroy_feth_pair(&pair);
        return Err(e);
    }
    Ok(pair)
}

/// Destroy only the given pair (O-R5). Missing interfaces are not an error.
pub fn destroy_feth_pair(pair: &FethPair) -> io::Result<()> {
    let s = IoctlSock::new()?;
    for name in [&pair.host, &pair.peer] {
        if if_exists(name) {
            s.simple(SIOCIFDESTROY, name)?;
        }
    }
    Ok(())
}

fn prefix_mask(prefix: u8) -> Ipv4Addr {
    Ipv4Addr::from(if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) })
}

pub fn add_address(ifname_: &str, addr: Ipv4Addr, prefix: u8) -> io::Result<()> {
    let mask = prefix_mask(prefix);
    let bcast = Ipv4Addr::from(u32::from(addr) | !u32::from(mask));
    let mut r = IfAliasReq { name: ifname(ifname_)?, addr: sin(addr), broadaddr: sin(bcast), mask: sin(mask) };
    let s = IoctlSock::new()?;
    // SAFETY: SIOCAIFADDR takes an ifaliasreq.
    unsafe { s.ioctl(SIOCAIFADDR, &mut r) }
}

pub fn remove_address(ifname_: &str, addr: Ipv4Addr) -> io::Result<()> {
    let mut r = IfReq { name: ifname(ifname_)?, data: [0; 16] };
    r.data[0] = 16; // sockaddr_in in the ifreq union
    r.data[1] = AF_INET;
    r.data[4..8].copy_from_slice(&addr.octets());
    let s = IoctlSock::new()?;
    // SAFETY: SIOCDIFADDR takes an ifreq with the address in the union.
    unsafe { s.ioctl(SIOCDIFADDR, &mut r) }
}

// ---------------------------------------------------------------- AF_ROUTE: drop a stale ARP entry

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RtMetrics {
    pub locks: u32,
    pub mtu: u32,
    pub hopcount: u32,
    pub expire: i32,
    pub recvpipe: u32,
    pub sendpipe: u32,
    pub ssthresh: u32,
    pub rtt: u32,
    pub rttvar: u32,
    pub pksent: u32,
    pub state: u32,
    pub filler: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RtMsgHdr {
    pub msglen: u16,
    pub version: u8,
    pub typ: u8,
    pub index: u16,
    pub flags: i32,
    pub addrs: i32,
    pub pid: i32,
    pub seq: i32,
    pub errno: i32,
    pub use_: i32,
    pub inits: u32,
    pub rmx: RtMetrics,
}

const RTM_VERSION: u8 = 5;
const RTM_ADD: u8 = 0x1;
const RTM_DELETE: u8 = 0x2;
const RTA_DST: i32 = 0x1;
const RTA_GATEWAY: i32 = 0x2;
const RTA_NETMASK: i32 = 0x4;
const RTF_UP: i32 = 0x1;
const RTF_GATEWAY: i32 = 0x2;
const RTF_STATIC: i32 = 0x800;
const RTF_HOST: i32 = 0x4;
const RTF_LLINFO: i32 = 0x400;
const RTF_IFSCOPE: i32 = 0x0100_0000;

/// The RTM_DELETE message for `ip`'s link-layer entry scoped to `ifindex` (what `arp -d -i` sends).
pub fn arp_delete_msg(ip: Ipv4Addr, ifindex: u16, seq: i32) -> Vec<u8> {
    let len = size_of::<RtMsgHdr>() + size_of::<SockaddrIn>();
    let h = RtMsgHdr {
        msglen: len as u16,
        version: RTM_VERSION,
        typ: RTM_DELETE,
        index: ifindex,
        flags: RTF_HOST | RTF_LLINFO | RTF_IFSCOPE,
        addrs: RTA_DST,
        seq,
        ..Default::default()
    };
    let mut v = Vec::with_capacity(len);
    // SAFETY: RtMsgHdr/SockaddrIn are repr(C) plain data; we copy their bytes.
    unsafe {
        v.extend_from_slice(std::slice::from_raw_parts((&h as *const RtMsgHdr).cast::<u8>(), size_of::<RtMsgHdr>()));
        let s = sin(ip);
        v.extend_from_slice(std::slice::from_raw_parts((&s as *const SockaddrIn).cast::<u8>(), size_of::<SockaddrIn>()));
    }
    v
}

/// RTM_ADD / RTM_DELETE of a default route **scoped to `ifindex`** (RTF_IFSCOPE). It is used only by traffic bound to
/// the interface (IP_BOUND_IF, `curl --interface`, `ping -b`, pf `route-to`); the global default route is untouched
/// (O-R6). This is what macOS's own DHCP client installs for a non-primary service (T0.16 relied on it).
pub fn scoped_default_msg(add: bool, gateway: Ipv4Addr, ifindex: u16, seq: i32) -> Vec<u8> {
    let len = size_of::<RtMsgHdr>() + 3 * size_of::<SockaddrIn>();
    let h = RtMsgHdr {
        msglen: len as u16,
        version: RTM_VERSION,
        typ: if add { RTM_ADD } else { RTM_DELETE },
        index: ifindex,
        flags: RTF_UP | RTF_GATEWAY | RTF_STATIC | RTF_IFSCOPE,
        addrs: RTA_DST | RTA_GATEWAY | RTA_NETMASK,
        seq,
        ..Default::default()
    };
    let mut v = Vec::with_capacity(len);
    // SAFETY: repr(C) plain data copied as bytes.
    unsafe {
        v.extend_from_slice(std::slice::from_raw_parts((&h as *const RtMsgHdr).cast::<u8>(), size_of::<RtMsgHdr>()));
        for a in [Ipv4Addr::UNSPECIFIED, gateway, Ipv4Addr::UNSPECIFIED] {
            let s = sin(a);
            v.extend_from_slice(std::slice::from_raw_parts((&s as *const SockaddrIn).cast::<u8>(), size_of::<SockaddrIn>()));
        }
    }
    v
}

fn route_socket_write(msg: &[u8]) -> io::Result<()> {
    // SAFETY: socket(2).
    let fd = own_cloexec(unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0) })?;
    // SAFETY: writing an initialised buffer to our fd.
    let n = unsafe { libc::write(fd.as_raw_fd(), msg.as_ptr().cast(), msg.len()) };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Install (or remove) the interface-scoped default route. EEXIST on add / ESRCH on delete are success.
pub fn scoped_default(add: bool, ifname_: &str, gateway: Ipv4Addr) -> io::Result<()> {
    let idx = u16::try_from(if_index(ifname_)?).map_err(|_| io::Error::other("ifindex"))?;
    match route_socket_write(&scoped_default_msg(add, gateway, idx, 2)) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) || e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        r => r,
    }
}

/// Delete the gateway's ARP entry on `ifname_` so the kernel re-resolves it (the phone's MAC changes every USB
/// session, T0.16). ESRCH (no entry) is success.
pub fn arp_delete(ifname_: &str, ip: Ipv4Addr) -> io::Result<()> {
    let idx = u16::try_from(if_index(ifname_)?).map_err(|_| io::Error::other("ifindex"))?;
    // SAFETY: socket(2).
    let fd = own_cloexec(unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0) })?;
    let msg = arp_delete_msg(ip, idx, 1);
    // SAFETY: writing an initialised buffer to our fd.
    let n = unsafe { libc::write(fd.as_raw_fd(), msg.as_ptr().cast(), msg.len()) };
    if n < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(e);
    }
    Ok(())
}

// ---------------------------------------------------------------- BPF on the driver-side peer

pub const BPF_BUFFER: u32 = 512 * 1024;

/// Open `/dev/bpf*`, configure it per TetherKitNext's order (BLEN before SETIF, HDRCMPLT mandatory on feth),
/// bind to `peer`, non-blocking. Returns the fd (transferable to the data plane).
pub fn open_bpf(peer: &str) -> io::Result<OwnedFd> {
    let mut fd: RawFd = -1;
    for i in 0..256 {
        let path = CString::new(format!("/dev/bpf{i}")).map_err(|_| io::Error::other("path"))?;
        // SAFETY: open(2) with a valid path.
        fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd >= 0 {
            break;
        }
    }
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh fd we own.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let raw = fd.as_raw_fd();
    let set = |req: u64, mut v: u32| -> io::Result<()> {
        // SAFETY: these BPF ioctls take a u_int.
        let r = unsafe { libc::ioctl(raw, req as libc::c_ulong, &mut v) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    };
    set(BIOCSBLEN, BPF_BUFFER)?; // the kernel may clamp silently: readers size from BIOCGBLEN
    set(BIOCSHDRCMPLT, 1)?;
    let mut r = IfReq { name: ifname(peer)?, data: [0; 16] };
    // SAFETY: BIOCSETIF takes an ifreq.
    if unsafe { libc::ioctl(raw, BIOCSETIF as libc::c_ulong, &mut r) } < 0 {
        return Err(io::Error::last_os_error());
    }
    set(BIOCIMMEDIATE, 1)?;
    set(BIOCSSEESENT, 0)?; // only frames the host stack sent; never our own injections
    // NOT BIOCSBATCHWRITE: in batch mode every write(2) must start with a bpf_hdr, and our writes are bare Ethernet
    // frames → EINVAL on every write (live T-R3, 2026-12-07). One frame per write(2) instead.
    // SAFETY: fcntl on our fd.
    unsafe {
        let fl = libc::fcntl(raw, libc::F_GETFL);
        if fl < 0 || libc::fcntl(raw, libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fd)
}

/// Split one BPF read buffer into captured frames (`struct bpf_hdr`: caplen @8, hdrlen @16, 4-byte aligned records).
pub fn bpf_records(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 18 <= buf.len() {
        let caplen = u32::from_ne_bytes([buf[off + 8], buf[off + 9], buf[off + 10], buf[off + 11]]) as usize;
        let hdrlen = usize::from(u16::from_ne_bytes([buf[off + 16], buf[off + 17]]));
        if hdrlen < 18 {
            break;
        }
        let Some(frame) = buf.get(off + hdrlen..off + hdrlen + caplen) else { break };
        if !frame.is_empty() {
            out.push(frame.to_vec());
        }
        off += (hdrlen + caplen + 3) & !3;
    }
    out
}

/// The buffer length the kernel actually granted (reads must use exactly this size).
pub fn bpf_buflen(fd: &OwnedFd) -> io::Result<usize> {
    let mut v: u32 = 0;
    // SAFETY: BIOCGBLEN writes one u_int.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), BIOCGBLEN as libc::c_ulong, &mut v) };
    if r < 0 || v == 0 { Err(io::Error::last_os_error()) } else { Ok(v as usize) }
}

pub struct BpfRx {
    fd: AsyncFd<OwnedFd>,
    buf: Vec<u8>,
}

impl BpfRx {
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        let len = bpf_buflen(&fd)?;
        // SAFETY: `OwnedFd` owns a valid BPF descriptor; it is never replaced or closed while owned by `AsyncFd`.
        let fd = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self { fd, buf: vec![0u8; len] })
    }
}

impl HostRx for BpfRx {
    async fn read(&mut self) -> io::Result<Vec<Vec<u8>>> {
        loop {
            let mut g = self.fd.readable().await?;
            let buf = &mut self.buf;
            let res = g.try_io(|fd| {
                // SAFETY: reading into our own buffer of the stated length.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
            });
            match res {
                Ok(Ok(n)) => return Ok(bpf_records(&self.buf[..n])),
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    }
}

pub struct BpfTx {
    fd: OwnedFd,
}

impl BpfTx {
    pub fn new(fd: OwnedFd) -> Self {
        Self { fd }
    }
}

impl HostTx for BpfTx {
    fn write(&mut self, frames: &[&[u8]]) -> io::Result<()> {
        // One frame per write(2) (no batch mode). A failing frame does not drop the rest of the batch.
        let mut first_err = None;
        for f in frames {
            // SAFETY: write(2) of an initialised slice to our fd. Frames written to feth1 are delivered to the
            // host stack as input on feth0 (TetherKitNext DESIGN §3).
            let n = unsafe { libc::write(self.fd.as_raw_fd(), f.as_ptr().cast(), f.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::WouldBlock && first_err.is_none() {
                    first_err = Some(io::Error::new(e.kind(), format!("{e} (frame {} bytes)", f.len())));
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

pub fn dup_fd(fd: &OwnedFd) -> io::Result<OwnedFd> {
    fd.try_clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_layouts() {
        assert_eq!(size_of::<IfReq>(), 32);
        assert_eq!(size_of::<SockaddrIn>(), 16);
        assert_eq!(size_of::<IfAliasReq>(), 64);
        assert_eq!(size_of::<IfDrv>(), 40, "TetherKitNext static_assert");
        assert_eq!(size_of::<FakeRequest>(), 160, "if_fake_request");
        assert_eq!(size_of::<RtMsgHdr>(), 92, "darwin rt_msghdr");
    }

    #[test]
    fn ioctl_numbers_match_measured_and_libc() {
        assert_eq!(SIOCSDRVSPEC, 0x8028_697B, "measured by TetherKitNext");
        assert_eq!(BIOCSBATCHWRITE, 0x8004_428F, "measured by TetherKitNext");
        assert_eq!(BIOCSETIF, 0x8020_426C);
        assert_eq!(BIOCSBLEN, 0xC004_4266);
        assert_eq!(BIOCGBLEN, 0x4004_4266);
        assert_eq!(BIOCIMMEDIATE, 0x8004_4270);
        assert_eq!(BIOCSHDRCMPLT, 0x8004_4275);
        assert_eq!(BIOCSSEESENT, 0x8004_4277);
        assert_eq!(BIOCSRTIMEOUT, 0x8010_426D);
        assert_eq!(SIOCAIFADDR, 0x8040_691A);
        assert_eq!(SIOCIFCREATE, 0xC020_6978);
        assert_eq!(SIOCIFDESTROY, 0x8020_6979);
        assert_eq!(SIOCSIFLLADDR, 0x8020_693C);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(BIOCSETIF as libc::c_ulong, libc::BIOCSETIF);
            assert_eq!(BIOCSBLEN as libc::c_ulong, libc::BIOCSBLEN);
            assert_eq!(BIOCGBLEN as libc::c_ulong, libc::BIOCGBLEN);
            assert_eq!(BIOCIMMEDIATE as libc::c_ulong, libc::BIOCIMMEDIATE);
            assert_eq!(BIOCSHDRCMPLT as libc::c_ulong, libc::BIOCSHDRCMPLT);
            assert_eq!(BIOCSSEESENT as libc::c_ulong, libc::BIOCSSEESENT);
        }
    }

    #[test]
    fn arp_delete_message() {
        let m = arp_delete_msg(Ipv4Addr::new(10, 136, 188, 61), 30, 7);
        assert_eq!(m.len(), 108);
        assert_eq!(u16::from_ne_bytes([m[0], m[1]]), 108);
        assert_eq!((m[2], m[3]), (5, 2));
        assert_eq!(u16::from_ne_bytes([m[4], m[5]]), 30);
        assert_eq!(&m[92 + 4..92 + 8], &[10, 136, 188, 61]);
    }

    #[test]
    fn scoped_default_route_message() {
        let m = scoped_default_msg(true, Ipv4Addr::new(10, 136, 188, 61), 30, 2);
        assert_eq!(m.len(), 92 + 48);
        assert_eq!((m[2], m[3]), (5, 1), "RTM_VERSION 5, RTM_ADD");
        let flags = i32::from_ne_bytes([m[8], m[9], m[10], m[11]]);
        assert_eq!(flags & RTF_IFSCOPE, RTF_IFSCOPE, "scoped: never the global default");
        assert_eq!(i32::from_ne_bytes([m[12], m[13], m[14], m[15]]), RTA_DST | RTA_GATEWAY | RTA_NETMASK);
        assert_eq!(&m[92 + 16 + 4..92 + 16 + 8], &[10, 136, 188, 61], "gateway sockaddr");
        assert_eq!(scoped_default_msg(false, Ipv4Addr::new(1, 2, 3, 4), 1, 1)[3], 2, "RTM_DELETE");
    }

    #[test]
    fn bpf_record_parsing() {
        let mut buf = Vec::new();
        for (i, len) in [(1u8, 60usize), (2, 1514), (3, 61)] {
            let mut h = [0u8; 20];
            h[8..12].copy_from_slice(&(len as u32).to_ne_bytes());
            h[12..16].copy_from_slice(&(len as u32).to_ne_bytes());
            h[16..18].copy_from_slice(&18u16.to_ne_bytes());
            buf.extend_from_slice(&h[..18]);
            buf.extend(std::iter::repeat_n(i, len));
            while buf.len() % 4 != 0 {
                buf.push(0);
            }
        }
        let f = bpf_records(&buf);
        assert_eq!(f.iter().map(Vec::len).collect::<Vec<_>>(), vec![60, 1514, 61]);
        assert!(f[2].iter().all(|b| *b == 3));
        assert!(bpf_records(&buf[..30]).is_empty());
        assert!(bpf_records(&[0xff; 7]).is_empty());
    }

    #[test]
    fn names_and_masks() {
        assert!(ifname("feth0").is_ok());
        assert!(ifname("").is_err());
        assert!(ifname("a-very-long-interface-name").is_err());
        assert_eq!(prefix_mask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(prefix_mask(0), Ipv4Addr::UNSPECIFIED);
    }

    #[test]
    fn raw_sockets_are_not_inherited_by_the_data_plane() {
        let s = IoctlSock::new().unwrap();
        // SAFETY: F_GETFD on our own descriptor.
        let flags = unsafe { libc::fcntl(s.0.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "close-on-exec set");
    }

    #[test]
    fn lladdr_matches_ifconfig() {
        assert_eq!(if_lladdr("lo0"), None, "no 6-byte link address");
        assert_eq!(if_lladdr("nonexistent9"), None);
        let Ok(o) = std::process::Command::new("ifconfig").arg("en0").output() else { return };
        let text = String::from_utf8_lossy(&o.stdout);
        let Some(ether) = text.lines().find_map(|l| l.trim().strip_prefix("ether ")) else { return };
        let want: Vec<u8> = ether.trim().split(':').filter_map(|h| u8::from_str_radix(h, 16).ok()).collect();
        assert_eq!(if_lladdr("en0").map(|m| m.to_vec()), Some(want));
    }
}
