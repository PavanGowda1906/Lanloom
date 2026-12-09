//! Who is still on the hotspot: a unicast ARP request to each known client on the LAN bridge, replies collected for
//! a moment. Phones' Wi-Fi chips answer ARP even while the phone sleeps (ARP offload), and a device that left the
//! Wi-Fi does not — unlike the bridge's address cache, which forgets a device only after 20 minutes. Unicast (to the
//! client's MAC) so other phones are not woken; the BPF socket is filtered to ARP so hotspot traffic is not copied.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crate::phone_link::sys;
use crate::phone_link::wire::{self, Arp, Mac};

#[repr(C)]
struct BpfInsn {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct BpfProgram {
    len: u32,
    insns: *const BpfInsn,
}

/// _IOW('B', 103, struct bpf_program)
const BIOCSETF: u64 = 0x8000_0000 | ((std::mem::size_of::<BpfProgram>() as u64 & 0x1fff) << 16) | (0x42 << 8) | 103;

/// Accept only ARP frames: `ldh [12]; jeq #0x806, 0, 1; ret #-1; ret #0`.
fn arp_only(fd: i32) -> io::Result<()> {
    let prog = [
        BpfInsn { code: 0x28, jt: 0, jf: 0, k: 12 },
        BpfInsn { code: 0x15, jt: 0, jf: 1, k: 0x0806 },
        BpfInsn { code: 0x06, jt: 0, jf: 0, k: 0xffff_ffff },
        BpfInsn { code: 0x06, jt: 0, jf: 0, k: 0 },
    ];
    let p = BpfProgram { len: prog.len() as u32, insns: prog.as_ptr() };
    // SAFETY: BIOCSETF copies the program; `prog` outlives the call.
    if unsafe { libc::ioctl(fd, BIOCSETF as libc::c_ulong, &p) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Per probe round: ARP requests per device and their spacing (≈ 2.4 s; the broker probes every 10 s).
pub const TRIES: u32 = 3;
pub const SPACING: Duration = Duration::from_millis(800);

/// Probe `targets` (ip, mac) on `bridge` from `src_ip`: up to `tries` unicast ARP requests per device, `spacing`
/// apart, each round only to devices that have not answered yet (a phone in Wi-Fi power save may miss one frame);
/// returns the MACs that answered. Blocking, ≈ `tries × spacing`.
pub fn arp_probe(bridge: &str, src_ip: Ipv4Addr, targets: &[(Ipv4Addr, Mac)], tries: u32, spacing: Duration) -> io::Result<Vec<Mac>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let my_mac = sys::if_lladdr(bridge).ok_or_else(|| io::Error::other(format!("{bridge} has no MAC")))?;
    let fd = sys::open_bpf(bridge)?;
    arp_only(fd.as_raw_fd())?;
    let buflen = sys::bpf_buflen(&fd)?;
    let wanted: Vec<Mac> = targets.iter().map(|(_, m)| *m).collect();
    let mut seen: Vec<Mac> = Vec::new();
    let mut buf = vec![0u8; buflen];
    for _ in 0..tries.max(1) {
        for (ip, mac) in targets.iter().filter(|(_, m)| !seen.contains(m)) {
            let f = wire::build_arp(*mac, &Arp { op: 1, sender_mac: my_mac, sender_ip: src_ip, target_mac: [0; 6], target_ip: *ip });
            // SAFETY: writing one complete Ethernet frame to our BPF fd.
            let _ = unsafe { libc::write(fd.as_raw_fd(), f.as_ptr().cast(), f.len()) };
        }
        let deadline = Instant::now() + spacing;
        while seen.len() < wanted.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().clamp(1, 1000) as i32) };
            if r <= 0 {
                continue;
            }
            // SAFETY: reading into our buffer of the BPF buffer size.
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                continue;
            }
            for f in sys::bpf_records(&buf[..n as usize]) {
                if let Some(a) = wire::parse_arp(&f)
                    && a.op == 2
                    && a.target_ip == src_ip
                    && wanted.contains(&a.sender_mac)
                    && !seen.contains(&a.sender_mac)
                {
                    seen.push(a.sender_mac);
                }
            }
        }
        if seen.len() == wanted.len() {
            break;
        }
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    #[test]
    fn biocsetf_matches_the_sdk_value() {
        // <net/bpf.h>: #define BIOCSETF _IOW('B', 103, struct bpf_program) → 0x80104267 on LP64
        assert_eq!(super::BIOCSETF, 0x8010_4267);
    }
}
