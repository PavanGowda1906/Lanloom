//! 64-bit interface byte counters (sysctl NET_RT_IFLIST2 → if_msghdr2/if_data64; `getifaddrs`' if_data is 32-bit
//! and wraps at 4 GB). Read-only, no privileges needed.

use std::collections::HashMap;

/// interface name → (bytes in, bytes out), for every interface.
pub fn all() -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len: libc::size_t = 0;
    // SAFETY: size query with a null buffer.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 || len == 0 {
        return out;
    }
    let mut buf = vec![0u8; len + 4096];
    let mut len = buf.len();
    // SAFETY: buffer of `len` bytes; the kernel writes at most that much.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return out;
    }
    let hdr = std::mem::size_of::<libc::if_msghdr2>();
    let mut off = 0usize;
    while off + 4 <= len {
        // Every routing message starts with u16 msglen, u8 version, u8 type.
        let msglen = usize::from(u16::from_ne_bytes([buf[off], buf[off + 1]]));
        let typ = i32::from(buf[off + 3]);
        if msglen == 0 || off + msglen > len {
            break;
        }
        if typ == libc::RTM_IFINFO2 && msglen >= hdr {
            // SAFETY: a complete if_msghdr2 lies at `off` (checked length); read unaligned.
            let m: libc::if_msghdr2 = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast()) };
            let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
            // SAFETY: if_indextoname writes at most IF_NAMESIZE bytes including the NUL.
            if !unsafe { libc::if_indextoname(u32::from(m.ifm_index), name.as_mut_ptr()) }.is_null() {
                // SAFETY: NUL-terminated by if_indextoname.
                let n = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned();
                out.insert(n, (m.ifm_data.ifi_ibytes, m.ifm_data.ifi_obytes));
            }
        }
        off += msglen;
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn loopback_counters_are_read_and_grow() {
        let a = super::all();
        let (i0, o0) = *a.get("lo0").expect("lo0 present");
        // generate a little loopback traffic
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = s.local_addr().unwrap();
        for _ in 0..50 {
            s.send_to(&[0u8; 1000], addr).unwrap();
        }
        // (failed once in ~55 runs, with other test programs busy on lo0: give the counters a moment)
        let read = || *super::all().get("lo0").unwrap();
        let (mut i1, mut o1) = read();
        for _ in 0..20 {
            if i1 >= i0 + 50_000 && o1 >= o0 + 50_000 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            (i1, o1) = read();
        }
        assert!(i1 >= i0 + 50_000 && o1 >= o0 + 50_000, "{i0}->{i1} {o0}->{o1}");
    }
}

/// Every IPv4 address on the system: (interface, address, prefix length). Read-only (getifaddrs).
pub fn ipv4_addrs() -> Vec<(String, std::net::Ipv4Addr, u8)> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a list we walk read-only and free with freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut p = head;
        while !p.is_null() {
            let a = (*p).ifa_addr;
            let m = (*p).ifa_netmask;
            if !a.is_null() && i32::from((*a).sa_family) == libc::AF_INET {
                let sin = &*a.cast::<libc::sockaddr_in>();
                let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let prefix = if m.is_null() {
                    32
                } else {
                    u32::from_be((*m.cast::<libc::sockaddr_in>()).sin_addr.s_addr).leading_ones() as u8
                };
                let name = std::ffi::CStr::from_ptr((*p).ifa_name).to_string_lossy().into_owned();
                out.push((name, ip, prefix));
            }
            p = (*p).ifa_next;
        }
        libc::freeifaddrs(head);
    }
    out
}

/// An interface's flags (`IFF_*`), or `None` if there is no such interface. Read-only (getifaddrs).
pub fn if_flags(ifname: &str) -> Option<u32> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    let mut found = None;
    // SAFETY: getifaddrs allocates a list we walk read-only and free with freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return None;
        }
        let mut p = head;
        while !p.is_null() {
            if std::ffi::CStr::from_ptr((*p).ifa_name).to_bytes() == ifname.as_bytes() {
                found = Some((*p).ifa_flags);
                break;
            }
            p = (*p).ifa_next;
        }
        libc::freeifaddrs(head);
    }
    found
}

/// Internet Sharing's bridges (`bridge100`, `bridge101`, …) that have an IPv4 address, lowest first.
pub fn sharing_bridges() -> Vec<(String, std::net::Ipv4Addr, u8)> {
    let mut v: Vec<(String, std::net::Ipv4Addr, u8)> = ipv4_addrs()
        .into_iter()
        .filter(|(n, _, _)| n.strip_prefix("bridge").and_then(|d| d.parse::<u32>().ok()).is_some_and(|d| d >= 100))
        .collect();
    v.sort_by_key(|(n, _, _)| n.strip_prefix("bridge").and_then(|d| d.parse::<u32>().ok()).unwrap_or(u32::MAX));
    v
}

#[cfg(test)]
mod addr_tests {
    #[test]
    fn flags_of_loopback_and_a_missing_interface() {
        let f = super::if_flags("lo0").unwrap();
        assert!(f & libc::IFF_UP as u32 != 0 && f & libc::IFF_LOOPBACK as u32 != 0);
        assert_eq!(super::if_flags("nosuch9"), None);
    }

    #[test]
    fn loopback_address_is_listed_with_its_prefix() {
        let v = super::ipv4_addrs();
        assert!(v.iter().any(|(n, ip, p)| n == "lo0" && ip.is_loopback() && *p == 8), "{v:?}");
    }
}

