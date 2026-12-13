//! Read-only discovery and serial pinning (PLAN.md O-R1, O-R2).
//!
//! Uses only `nusb::list_devices()`, which reads the IORegistry (serial number, interface classes) **without
//! opening any device**. A device becomes a candidate only if its serial matches the pin *and* it exposes an RNDIS
//! communications interface plus a CDC data interface. The adb interface (ff/42/01) can never be selected: the
//! classifier only ever returns RNDIS comm / CDC data interface numbers.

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
