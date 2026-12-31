//! Hand test: switch on the USB configuration of phones macOS left unconfigured (what the broker does), then list phones.
#[cfg(target_os = "macos")]
fn main() {
    tracing_subscriber::fmt().init();
    backend_macos::phone_link::discover::activate_all(&std::env::args().skip(1).collect::<Vec<_>>()); // arguments: serials never to open
    for (serial, name, tethering) in backend_macos::phone_link::discover::phones() {
        println!("{name} ({serial}): USB tethering {}", if tethering { "on" } else { "off" });
    }
}
#[cfg(not(target_os = "macos"))]
fn main() {}
