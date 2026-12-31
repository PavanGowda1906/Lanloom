//! Hand test of the internet check: can the DNS servers be reached over this interface?   reach_probe IFNAME [SERVER…]
#[cfg(target_os = "macos")]
fn main() {
    let mut a = std::env::args().skip(1);
    let ifname = a.next().unwrap_or_else(|| "en0".into());
    let mut servers: Vec<std::net::Ipv4Addr> = a.filter_map(|s| s.parse().ok()).collect();
    if servers.is_empty() {
        servers = vec![[1, 1, 1, 1].into(), [9, 9, 9, 9].into()];
    }
    let t = std::time::Instant::now();
    let r = backend_macos::mac::reach::any_answers(&ifname, &servers, &[53, 443], std::time::Duration::from_secs(5));
    println!("{ifname} {servers:?}: {r:?} in {:?}", t.elapsed());
}
#[cfg(not(target_os = "macos"))]
fn main() {}
