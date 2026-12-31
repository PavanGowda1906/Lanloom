//! Read-only discovery and serial pinning (PLAN.md O-R1, O-R2).
//!
//! Uses only `nusb::list_devices()`, which reads the IORegistry (serial number, interface classes) **without
//! opening any device**. A device becomes a candidate only if its serial matches the pin *and* it exposes an RNDIS
//! communications interface plus a CDC data interface. The adb interface (ff/42/01) can never be selected: the
//! classifier only ever returns RNDIS comm / CDC data interface numbers.
//!
//! The one exception to "without opening" is [`activate`]: a phone that macOS left unconfigured shows no interfaces at
//! all until someone selects its configuration.

use std::time::{Duration, Instant};

use nusb::MaybeFuture;

/// RNDIS communications interface class triples seen in the wild.
const RNDIS_COMM: [(u8, u8, u8); 3] = [(0xE0, 0x01, 0x03), (0x02, 0x02, 0xFF), (0xEF, 0x04, 0x01)];
const CDC_DATA_CLASS: u8 = 0x0A;
const ADB: (u8, u8, u8) = (0xFF, 0x42, 0x01);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub serial: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub location_id: u32,
    pub comm_interface: u8,
    pub data_interface: u8,
}

/// Why a USB device was not selected (for logs and the T-R2 evidence).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    NoRndis,
    SerialMismatch { serial: Option<String> },
    MissingDataInterface,
}

#[derive(Debug, Clone)]
pub struct Seen {
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    pub product: Option<String>,
    pub has_adb_interface: bool,
    /// IORegistry entry of the device (to ask who holds it; see `owner`).
    pub registry_entry_id: u64,
    pub verdict: Result<Candidate, Skip>,
}

/// Pure classifier over (interface number, class, subclass, protocol) tuples; unit-testable without hardware.
pub fn classify(
    pin: &str,
    serial: Option<&str>,
    ids: (u16, u16, u32),
    interfaces: &[(u8, u8, u8, u8)],
) -> Result<Candidate, Skip> {
    let comm = interfaces
        .iter()
        .find(|(_, c, s, p)| RNDIS_COMM.contains(&(*c, *s, *p)))
        .map(|i| i.0)
        .ok_or(Skip::NoRndis)?;
    if serial != Some(pin) {
        return Err(Skip::SerialMismatch { serial: serial.map(str::to_owned) });
    }
    // The CDC data interface that pairs with the comm interface: the lowest-numbered class-0x0A interface after it.
    let data = interfaces
        .iter()
        .filter(|(n, c, _, _)| *c == CDC_DATA_CLASS && *n > comm)
        .map(|i| i.0)
        .min()
        .ok_or(Skip::MissingDataInterface)?;
    Ok(Candidate {
        serial: pin.to_owned(),
        vendor_id: ids.0,
        product_id: ids.1,
        location_id: ids.2,
        comm_interface: comm,
        data_interface: data,
    })
}

/// Enumerate every USB device (read-only) and classify it against the pinned serial.
pub fn scan(pin: &str) -> Result<Vec<Seen>, nusb::Error> {
    let mut out = Vec::new();
    for d in nusb::list_devices().wait()? {
        let ifs: Vec<(u8, u8, u8, u8)> = d
            .interfaces()
            .map(|i| (i.interface_number(), i.class(), i.subclass(), i.protocol()))
            .collect();
        let has_adb = ifs.iter().any(|(_, c, s, p)| (*c, *s, *p) == ADB);
        let verdict = classify(pin, d.serial_number(), (d.vendor_id(), d.product_id(), d.location_id()), &ifs);
        out.push(Seen {
            vendor_id: d.vendor_id(),
            product_id: d.product_id(),
            serial: d.serial_number().map(str::to_owned),
            product: d.product_string().map(str::to_owned),
            has_adb_interface: has_adb,
            registry_entry_id: d.registry_entry_id(),
            verdict,
        });
    }
    Ok(out)
}

/// Phones on USB (Android: an adb or a tethering interface), for the Settings phone picker. Read-only: nothing is
/// opened or claimed. `tethering` = a tethering (RNDIS) interface is exposed right now.
pub fn phones() -> Vec<(String, String, bool)> {
    let Ok(list) = nusb::list_devices().wait() else { return Vec::new() };
    let mut out = Vec::new();
    for d in list {
        let ifs: Vec<(u8, u8, u8)> = d.interfaces().map(|i| (i.class(), i.subclass(), i.protocol())).collect();
        let adb = ifs.contains(&ADB);
        let tethering = ifs.iter().any(|c| RNDIS_COMM.contains(c));
        let Some(serial) = d.serial_number().map(str::to_owned) else { continue };
        if adb || tethering {
            let name = d.product_string().map(str::to_owned).unwrap_or_else(|| format!("USB {:04x}:{:04x}", d.vendor_id(), d.product_id()));
            out.push((serial, name, tethering));
        }
    }
    out
}

/// Some phones (Samsung J6 on Android 11) give the whole *device* the wireless-controller class (e0) while tethering.
/// macOS then selects no USB configuration, so the phone is on USB with no interfaces and tethering looks off.
/// Exactly e0/00/00: Bluetooth dongles are e0/01/01 and must never be opened.
pub fn needs_activation(d: &nusb::DeviceInfo) -> bool {
    unconfigured_phone((d.class(), d.subclass(), d.protocol()), d.interfaces().count())
}

fn unconfigured_phone(device_class: (u8, u8, u8), interfaces: usize) -> bool {
    device_class == (0xE0, 0, 0) && interfaces == 0
}

/// The configuration that carries RNDIS tethering, from (configuration, class, subclass, protocol) descriptors.
fn rndis_configuration(descriptors: impl IntoIterator<Item = (u8, u8, u8, u8)>) -> Option<u8> {
    descriptors.into_iter().find(|(_, c, s, p)| RNDIS_COMM.contains(&(*c, *s, *p))).map(|d| d.0)
}

/// Attempts so far per plug-in (registry entry; a new plug-in is a new one): (entry, attempts, last one).
type Tries = Vec<(u64, u32, Instant)>;

/// May this plug-in be tried now? Quickly at first (a phone that still enumerates refuses for a moment), then every 30 s
/// for as long as it stays like this. Records the attempt.
fn may_try(tries: &mut Tries, entry: u64, now: Instant) -> bool {
    const PAUSES_MS: [u64; 4] = [500, 1000, 2000, 4000];
    if let Some((_, n, last)) = tries.iter_mut().find(|(id, _, _)| *id == entry) {
        let pause = Duration::from_millis(PAUSES_MS.get(*n as usize - 1).copied().unwrap_or(30_000));
        if now.saturating_duration_since(*last) < pause {
            return false;
        }
        (*n, *last) = (n.saturating_add(1), now);
        return true;
    }
    if tries.len() >= 16 {
        tries.remove(0); // the longest unplugged one, most likely
    }
    tries.push((entry, 1, now));
    true
}

/// Select the tethering configuration of a phone that macOS left unconfigured. Blocking. `true` = selected now, and
/// its interfaces register within moments. Any other device is left alone and not opened.
pub fn activate(d: &nusb::DeviceInfo) -> bool {
    static TRIED: std::sync::Mutex<Tries> = std::sync::Mutex::new(Vec::new());
    if !needs_activation(d) {
        return false;
    }
    if !may_try(&mut TRIED.lock().unwrap_or_else(|e| e.into_inner()), d.registry_entry_id(), Instant::now()) {
        return false;
    }
    let name = d.product_string().unwrap_or("phone");
    let result = d.open().wait().map_err(|e| e.to_string()).and_then(|dev| {
        let all: Vec<_> = dev
            .configurations()
            .flat_map(|c| {
                let v = c.configuration_value();
                c.interface_alt_settings().map(move |i| (v, i.class(), i.subclass(), i.protocol())).collect::<Vec<_>>()
            })
            .collect();
        let v = rndis_configuration(all).ok_or("no USB tethering in its descriptors")?;
        dev.set_configuration(v).wait().map_err(|e| e.to_string())
    });
    match &result {
        Ok(()) => tracing::info!("{name}: macOS left its USB configuration off; switched it on for tethering"),
        Err(e) => tracing::warn!("{name}: could not switch on its USB configuration: {e}"),
    }
    result.is_ok()
}

/// [`activate`] every phone that needs it, except the never-use ones (never opened, whatever they need). Blocking;
/// opens nothing when none does.
pub fn activate_all(never_use: &[String]) {
    let Ok(list) = nusb::list_devices().wait() else { return };
    let mut any = false;
    for d in list {
        if d.serial_number().is_some_and(|s| never_use.iter().any(|n| n == s)) {
            continue;
        }
        any |= activate(&d);
    }
    if any {
        std::thread::sleep(Duration::from_millis(100)); // the interfaces register just after
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Samsung J6 (Android 11), 04e8:6864, from its descriptors on 2026-12-23: device class e0, one configuration.
    #[test]
    fn unconfigured_samsung_is_activated_and_others_are_left_alone() {
        assert!(unconfigured_phone((0xE0, 0, 0), 0));
        assert!(!unconfigured_phone((0xE0, 0, 0), 3), "already configured");
        assert!(!unconfigured_phone((0xE0, 1, 1), 0), "Bluetooth dongle");
        assert!(!unconfigured_phone((0, 0, 0), 0), "composite device still registering: macOS configures it");
        assert!(!unconfigured_phone((9, 0, 0), 0), "hub");
        let j6 = [(1, 0xE0, 1, 3), (1, 0x0A, 0, 0), (1, 0xFF, 0x42, 1)];
        assert_eq!(rndis_configuration(j6), Some(1));
        assert_eq!(rndis_configuration([(1, 0xE0, 1, 1)]), None, "Bluetooth");
    }

    #[test]
    fn activation_is_paced_per_plug_in_and_never_given_up() {
        let (mut t, t0) = (Tries::new(), Instant::now());
        let mut tried = Vec::new();
        for ms in (0..70_000).step_by(100) {
            if may_try(&mut t, 7, t0 + Duration::from_millis(ms)) {
                tried.push(ms);
            }
        }
        assert_eq!(tried, [0, 500, 1500, 3500, 7500, 37_500, 67_500]);
        assert!(may_try(&mut t, 8, t0), "another phone, or the same one plugged in again, has its own count");
        assert!(!may_try(&mut t, 7, t0 + Duration::from_millis(70_000)), "and does not reset this one");
        for id in 100..200 {
            may_try(&mut t, id, t0);
        }
        assert!(t.len() <= 16);
    }

    const PIN: &str = "PHONESERIAL01";
    // V2437 in rndis,adb as seen in ioreg on 2026-12-06: RNDIS comm 0 (e0/01/03), CDC data 1 (0a), adb 2 (ff/42/01).
    const V2437_RNDIS: [(u8, u8, u8, u8); 3] = [(0, 0xE0, 1, 3), (1, 0x0A, 0, 0), (2, 0xFF, 0x42, 1)];

    #[test]
    fn pins_v2437_and_never_returns_adb() {
        let c = classify(PIN, Some(PIN), (0x2d95, 0x600b, 0x0014_2000), &V2437_RNDIS).unwrap();
        assert_eq!((c.comm_interface, c.data_interface), (0, 1));
        assert_ne!(c.comm_interface, 2);
        assert_ne!(c.data_interface, 2);
    }

    #[test]
    fn other_serial_is_skipped() {
        // e.g. the V2503 in tethering mode
        let r = classify(PIN, Some("PHONESERIAL02"), (0x2d95, 0x600b, 1), &V2437_RNDIS);
        assert_eq!(r, Err(Skip::SerialMismatch { serial: Some("PHONESERIAL02".into()) }));
    }

    #[test]
    fn no_rndis_is_skipped_even_with_matching_serial() {
        // V2437 with tethering off (mtp,adb / charging,adb) or NCM (02/0d): not a candidate
        let mtp_adb = [(0, 0x06, 1, 1), (1, 0xFF, 0x42, 1)];
        assert_eq!(classify(PIN, Some(PIN), (0x2d95, 0x600b, 1), &mtp_adb), Err(Skip::NoRndis));
        let ncm = [(0, 0x02, 0x0D, 0), (1, 0x0A, 0, 1), (2, 0xFF, 0x42, 1)];
        assert_eq!(classify(PIN, Some(PIN), (0x0e8d, 0x206a, 1), &ncm), Err(Skip::NoRndis));
    }

    #[test]
    fn rndis_without_data_interface_is_rejected() {
        let broken = [(0, 0xE0, 1, 3), (2, 0xFF, 0x42, 1)];
        assert_eq!(classify(PIN, Some(PIN), (0x2d95, 0x600b, 1), &broken), Err(Skip::MissingDataInterface));
    }

    /// Any device at all may be plugged in: whatever it says about itself, only the chosen phone's tethering interfaces are
    /// ever taken, never its adb interface, and nothing else is opened to be switched on.
    #[test]
    fn only_the_chosen_phones_tethering_interfaces_whatever_is_plugged_in() {
        let mut seed = 11u64;
        let mut r = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let (mut taken, mut activated) = (0, 0);
        for _ in 0..200_000 {
            let ifs: Vec<(u8, u8, u8, u8)> = (0..r(7))
                .map(|_| {
                    let known = [(0xE0, 1, 3), (2, 2, 0xFF), (0xEF, 4, 1), (0x0A, 0, 0), ADB, (6, 1, 1), (0xE0, 1, 1), (8, 6, 0x50)];
                    let (c, s, p) = if r(8) == 0 { (r(256) as u8, r(256) as u8, r(256) as u8) } else { known[r(8) as usize] };
                    (if r(10) == 0 { 255 } else { r(8) as u8 }, c, s, p)
                })
                .collect();
            let serial = [Some(PIN), Some(PIN), Some("OTHER"), Some(""), None][r(5) as usize];
            match classify(PIN, serial, (1, 2, 3), &ifs) {
                Ok(c) => {
                    taken += 1;
                    assert_eq!(serial, Some(PIN), "{ifs:?}");
                    assert!(c.data_interface > c.comm_interface, "{ifs:?}: {c:?}");
                    assert!(ifs.iter().any(|i| i.0 == c.comm_interface && RNDIS_COMM.contains(&(i.1, i.2, i.3))), "{ifs:?}: {c:?}");
                    assert!(ifs.iter().any(|i| i.0 == c.data_interface && i.1 == CDC_DATA_CLASS), "{ifs:?}: {c:?}");
                }
                Err(Skip::SerialMismatch { serial: s }) => assert!(s.as_deref() != Some(PIN)),
                Err(_) => {}
            }
            let class = (r(256) as u8, r(3) as u8, r(3) as u8);
            if unconfigured_phone(class, ifs.len()) {
                activated += 1;
                assert!(class == (0xE0, 0, 0) && ifs.is_empty());
            }
        }
        assert!(taken > 1_000 && activated > 0, "{taken} {activated}: the test reaches nothing");
    }
}
