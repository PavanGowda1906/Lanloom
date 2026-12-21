//! Read-only: print the Internet Sharing hotspot settings and the phones on USB as Lanloom sees them. Opens and
//! changes nothing.
#[cfg(target_os = "macos")]
fn main() {
    use backend_macos::mac::hotspot;
    match hotspot::read() {
        Some(h) => println!("hotspot: name {:?}, channel {}, security {:?}", h.ssid, h.channel, h.security),
        None => println!("hotspot: no InternetSharing settings found"),
    }
    println!("Internet Sharing switched on: {}", hotspot::sharing_enabled());
    for (n, ip, p) in backend_macos::mac::counters::sharing_bridges() {
        println!("bridge with an address: {n} {ip}/{p}");
    }
    println!("Internet Sharing ports: {:?}", hotspot::sharing_devices());
    let carrier = hotspot::service_id("TetherSource", "lo0");
    let from = hotspot::sharing_primary_service();
    println!("Internet Sharing shares from: {from:?} (TetherSource is {carrier:?}; {})",
        if carrier.is_some() && carrier == from { "correct" } else { "WRONG: Lanloom re-points it" });
    use platform::PlatformBackend;
    let b = backend_macos::MacBackend::new("/tmp/lanloom-probe-unused");
    println!("hotspot bridge (as Lanloom picks it): {:?}", b.lan_bridges());
    for (serial, name, tethering) in backend_macos::phone_link::discover::phones() {
        println!("phone on USB: {name} ({serial}), USB tethering {}", if tethering { "on" } else { "off" });
    }
}
#[cfg(not(target_os = "macos"))]
fn main() {}
