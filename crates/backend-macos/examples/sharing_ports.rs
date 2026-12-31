//! Read-only: the ports Lanloom offers in "To devices using" on this Mac now.
#[cfg(target_os = "macos")]
fn main() {
    use platform::PlatformBackend;
    let b = backend_macos::mac::backend::MacBackend::new(std::env::temp_dir().to_string_lossy());
    for p in b.sharing_ports() {
        let refused = b.leads_to_router(&p.ifname);
        println!("{:8} shared={:5} present={:5} wifi={:5} refused={refused:5} {}", p.ifname, p.shared, p.present, p.wifi, p.name);
    }
    println!("bridges: {:?}", b.lan_bridges());
    println!("routers: {:?}", backend_macos::mac::sc::routers());
}
#[cfg(not(target_os = "macos"))]
fn main() {}
