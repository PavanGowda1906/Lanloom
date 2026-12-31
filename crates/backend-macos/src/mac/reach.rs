//! Can a server on the internet be reached over one interface? Opens a TCP connection and closes it: nothing is sent on
//! it, and nothing that comes back is read or parsed (this runs in the root broker).

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// A connection attempt bound to interface `index` (not the default route: a VPN or the Wi-Fi must not answer for it).
fn begin(index: u32, to: (Ipv4Addr, u16)) -> io::Result<OwnedFd> {
    // SAFETY: plain socket calls with valid pointers and lengths; the fd is owned from the start.
    unsafe {
        let fd = OwnedFd::from_raw_fd(check(libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0))?);
        let raw = fd.as_raw_fd();
        check(libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC))?;
        check(libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK))?;
        let len = |n: usize| n as libc::socklen_t;
        check(libc::setsockopt(raw, libc::IPPROTO_IP, libc::IP_BOUND_IF, (&raw const index).cast(), len(size_of::<u32>())))?;
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        sa.sin_len = size_of::<libc::sockaddr_in>() as u8;
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        sa.sin_port = to.1.to_be();
        sa.sin_addr.s_addr = u32::from(to.0).to_be();
        match check(libc::connect(raw, (&raw const sa).cast(), len(size_of::<libc::sockaddr_in>()))) {
            Err(e) if e.raw_os_error() != Some(libc::EINPROGRESS) => Err(e),
            _ => Ok(fd),
        }
    }
}

/// How a finished attempt ended. A refusal came from the other side too: the way there works.
fn answered(fd: &OwnedFd) -> bool {
    let (mut err, mut len) = (0i32, size_of::<i32>() as libc::socklen_t);
    // SAFETY: valid fd and out pointers.
    let r = unsafe { libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut err).cast(), &mut len) };
    r == 0 && (err == 0 || err == libc::ECONNREFUSED)
}

/// Does any of `servers` answer on any of `ports` over `ifname` within `timeout`? `None`: not one attempt could even
/// leave this Mac (no such interface, no route over it), which says nothing about the internet. Blocking.
pub fn any_answers(ifname: &str, servers: &[Ipv4Addr], ports: &[u16], timeout: Duration) -> Option<bool> {
    let name = std::ffi::CString::new(ifname).ok()?;
    // SAFETY: NUL-terminated name.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return None;
    }
    let until = Instant::now() + timeout;
    let mut open = Vec::new();
    for to in servers.iter().flat_map(|s| ports.iter().map(move |p| (*s, *p))) {
        match begin(index, to) {
            Ok(fd) => open.push(fd),
            Err(e) if e.raw_os_error() == Some(libc::ECONNREFUSED) => return Some(true),
            Err(_) => {} // no route: no answer
        }
    }
    if open.is_empty() {
        return None;
    }
    while !open.is_empty() {
        let left = until.saturating_duration_since(Instant::now()).as_millis() as i32;
        if left == 0 {
            break;
        }
        let mut p: Vec<libc::pollfd> = open.iter().map(|f| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLOUT, revents: 0 }).collect();
        // SAFETY: a valid array of `len` entries.
        if unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, left) } < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
        let ended: Vec<bool> = p.iter().map(|p| p.revents != 0).collect();
        if open.iter().zip(&ended).any(|(f, e)| *e && answered(f)) {
            return Some(true);
        }
        let mut e = ended.into_iter();
        open.retain(|_| !e.next().unwrap_or(false));
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_a_refusal_and_silence() {
        let s = Duration::from_secs;
        let lo = Ipv4Addr::LOCALHOST;
        let l = std::net::TcpListener::bind((lo, 0)).unwrap();
        let open = l.local_addr().unwrap().port();
        assert_eq!(any_answers("lo0", &[lo], &[open], s(2)), Some(true));
        drop(l);
        assert_eq!(any_answers("lo0", &[lo], &[open], s(2)), Some(true), "refused: somebody is there");
        // nobody has this address: the attempt leaves, and nothing comes back
        let t = Instant::now();
        assert_eq!(any_answers("lo0", &[Ipv4Addr::new(127, 0, 0, 77)], &[53, 443], Duration::from_millis(300)), Some(false));
        assert!(t.elapsed() >= Duration::from_millis(290) && t.elapsed() < s(1), "{:?}", t.elapsed());
        // no route over lo0 to an address outside (192.0.2.1 is reserved for documentation): not tried, not a miss
        assert_eq!(any_answers("lo0", &[Ipv4Addr::new(192, 0, 2, 1)], &[53, 443], s(2)), None);
        assert_eq!(any_answers("nosuchif9", &[lo], &[open], s(1)), None);
        assert_eq!(any_answers("lo0", &[], &[53], s(1)), None);
    }
}
