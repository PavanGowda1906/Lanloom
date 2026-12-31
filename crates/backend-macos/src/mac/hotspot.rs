//! Internet Sharing's Wi-Fi hotspot settings (macOS 27):
//!
//! * name / channel / security: `com.apple.airport.preferences.plist` → `InternetSharing` = { SSID (data),
//!   Channel (number), SecurityType (string) }, read and written through SCPreferences (configd owns the file);
//! * password: System keychain generic password, service `com.apple.network.wlan.swap.ssid.<wifi if>`, account
//!   `AirPort` ("Internet-sharing password"); its data is replaced in place so its access list is kept;
//! * applying: Internet Sharing reads these when it starts, so a change restarts it once by toggling
//!   `com.apple.nat.plist` → `NAT.Enabled` (what the Sharing switch does) and waits for the bridge to return.
//!
//! The old `com.apple.nat` `AirPort.NetworkName` is stale on this macOS and is not used.

use std::ffi::c_void;

use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::CFData;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef, CFMutableDictionary};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

pub const AIRPORT_PREFS: &str = "com.apple.airport.preferences.plist";
pub const NAT_PREFS: &str = "com.apple.nat.plist";
const KEYCHAIN: &str = "/Library/Keychains/System.keychain";

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCPreferencesCreate(alloc: *const c_void, name: CFStringRef, prefs_id: CFStringRef) -> *mut c_void;
    fn SCPreferencesLock(prefs: *mut c_void, wait: u8) -> u8;
    fn SCPreferencesUnlock(prefs: *mut c_void) -> u8;
    fn SCPreferencesGetValue(prefs: *mut c_void, key: CFStringRef) -> CFTypeRef;
    fn SCPreferencesSetValue(prefs: *mut c_void, key: CFStringRef, value: CFTypeRef) -> u8;
    fn SCPreferencesCommitChanges(prefs: *mut c_void) -> u8;
    fn SCPreferencesApplyChanges(prefs: *mut c_void) -> u8;
    fn SCError() -> i32;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainOpen(path: *const std::ffi::c_char, keychain: *mut *mut c_void) -> i32;
    fn SecKeychainFindGenericPassword(
        keychain: *mut c_void,
        service_len: u32,
        service: *const u8,
        account_len: u32,
        account: *const u8,
        password_len: *mut u32,
        password: *mut *mut c_void,
        item: *mut *mut c_void,
    ) -> i32;
    fn SecKeychainItemModifyAttributesAndData(item: *mut c_void, attrs: *const c_void, len: u32, data: *const u8) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFDictionaryCreateMutableCopy(alloc: *const c_void, capacity: isize, dict: CFDictionaryRef) -> CFDictionaryRef;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotspot {
    pub ssid: String,
    pub channel: u32,
    pub security: String,
}

/// An SCPreferences session, released on drop (and unlocked if it was locked).
struct Prefs {
    p: *mut c_void,
    locked: bool,
}

impl Prefs {
    fn open(id: &str) -> Result<Self, String> {
        let name = CFString::new("lanloom");
        let id = CFString::new(id);
        // SAFETY: valid CFStrings; the returned object is owned (create rule) and released in Drop.
        let p = unsafe { SCPreferencesCreate(std::ptr::null(), name.as_concrete_TypeRef(), id.as_concrete_TypeRef()) };
        if p.is_null() { Err(format!("open {id}: SCError {}", sc_error())) } else { Ok(Self { p, locked: false }) }
    }

    /// The network preferences (`preferences.plist`: services, sets).
    fn open_network() -> Result<Self, String> {
        let name = CFString::new("lanloom");
        // SAFETY: a null prefsID selects the default network preferences; owned, released in Drop.
        let p = unsafe { SCPreferencesCreate(std::ptr::null(), name.as_concrete_TypeRef(), std::ptr::null()) };
        if p.is_null() { Err(format!("open network preferences: SCError {}", sc_error())) } else { Ok(Self { p, locked: false }) }
    }

    fn get_str(&self, key: &str) -> Option<String> {
        let k = CFString::new(key);
        // SAFETY: get rule; checked as a string via its type id.
        let v = unsafe { SCPreferencesGetValue(self.p, k.as_concrete_TypeRef()) };
        if v.is_null() {
            return None;
        }
        // SAFETY: as above.
        unsafe { CFType::wrap_under_get_rule(v) }.downcast::<CFString>().map(|s| s.to_string())
    }

    fn lock(&mut self) -> Result<(), String> {
        // SAFETY: valid prefs session.
        if unsafe { SCPreferencesLock(self.p, 1) } == 0 {
            return Err(format!("lock preferences: SCError {}", sc_error()));
        }
        self.locked = true;
        Ok(())
    }

    fn get_dict(&self, key: &str) -> Option<CFDictionary<CFString, CFType>> {
        let k = CFString::new(key);
        // SAFETY: get rule: the value is owned by the session; retained by wrap_under_get_rule.
        let v = unsafe { SCPreferencesGetValue(self.p, k.as_concrete_TypeRef()) };
        if v.is_null() {
            return None;
        }
        // SAFETY: as above; checked as a dictionary via its type id.
        let t = unsafe { CFType::wrap_under_get_rule(v) };
        t.downcast::<CFDictionary>().map(|d| unsafe { CFDictionary::wrap_under_get_rule(d.as_concrete_TypeRef()) })
    }

    /// A mutable copy of `key`'s dictionary (empty if absent), so unknown keys are preserved.
    fn mutable_copy(&self, key: &str) -> CFMutableDictionary<CFString, CFType> {
        match self.get_dict(key) {
            // SAFETY: CFDictionaryCreateMutableCopy returns an owned mutable dictionary (create rule).
            Some(d) => unsafe {
                CFMutableDictionary::wrap_under_create_rule(
                    CFDictionaryCreateMutableCopy(std::ptr::null(), 0, d.as_concrete_TypeRef()).cast_mut(),
                )
            },
            None => CFMutableDictionary::new(),
        }
    }

    fn set_commit_apply(&self, key: &str, value: &CFMutableDictionary<CFString, CFType>) -> Result<(), String> {
        let k = CFString::new(key);
        // SAFETY: valid session, key and dictionary.
        unsafe {
            if SCPreferencesSetValue(self.p, k.as_concrete_TypeRef(), value.as_CFTypeRef()) == 0 {
                return Err(format!("set {key}: SCError {}", sc_error()));
            }
            if SCPreferencesCommitChanges(self.p) == 0 {
                return Err(format!("commit {key}: SCError {}", sc_error()));
            }
            if SCPreferencesApplyChanges(self.p) == 0 {
                return Err(format!("apply {key}: SCError {}", sc_error()));
            }
        }
        Ok(())
    }
}

impl Drop for Prefs {
    fn drop(&mut self) {
        // SAFETY: we own the session; unlock only if locked.
        unsafe {
            if self.locked {
                SCPreferencesUnlock(self.p);
            }
            CFRelease(self.p.cast_const());
        }
    }
}

/// The last SystemConfiguration error on this thread (diagnostics).
pub fn last_sc_error() -> i32 {
    sc_error()
}

fn sc_error() -> i32 {
    // SAFETY: thread-local last error, no preconditions.
    unsafe { SCError() }
}

/// A nested dictionary value, re-wrapped with CFString keys / CFType values.
fn dict_dict(d: &CFDictionary<CFString, CFType>, k: &str) -> Option<CFDictionary<CFString, CFType>> {
    let v = d.find(CFString::new(k))?.downcast::<CFDictionary>()?;
    // SAFETY: an untyped CFDictionary from the prefs; keys of these plists are strings, values any CFType.
    Some(unsafe { CFDictionary::wrap_under_get_rule(v.as_concrete_TypeRef()) })
}

fn dict_keys(d: &CFDictionary<CFString, CFType>) -> Vec<String> {
    let (keys, _) = d.get_keys_and_values();
    keys.into_iter()
        // SAFETY: keys of these dictionaries are CFStrings; checked via the type id.
        .filter_map(|k| unsafe { CFType::wrap_under_get_rule(k) }.downcast::<CFString>().map(|s| s.to_string()))
        .collect()
}

fn dict_str(d: &CFDictionary<CFString, CFType>, k: &str) -> Option<String> {
    d.find(CFString::new(k)).and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string())
}
fn dict_num(d: &CFDictionary<CFString, CFType>, k: &str) -> Option<i64> {
    d.find(CFString::new(k)).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_i64())
}
fn dict_data(d: &CFDictionary<CFString, CFType>, k: &str) -> Option<Vec<u8>> {
    d.find(CFString::new(k)).and_then(|v| v.downcast::<CFData>()).map(|x| x.bytes().to_vec())
}

/// Current hotspot settings (readable without root).
pub fn read() -> Option<Hotspot> {
    let p = Prefs::open(AIRPORT_PREFS).ok()?;
    let d = p.get_dict("InternetSharing")?;
    let ssid = dict_data(&d, "SSID").map(|b| String::from_utf8_lossy(&b).into_owned()).or_else(|| dict_str(&d, "SSID"))?;
    Some(Hotspot {
        ssid,
        channel: dict_num(&d, "Channel").and_then(|c| u32::try_from(c).ok()).unwrap_or(0),
        security: dict_str(&d, "SecurityType").unwrap_or_default(),
    })
}

/// Write name / channel / security (root). Other keys in the dictionary are kept.
pub fn write(h: &Hotspot) -> Result<(), String> {
    let mut p = Prefs::open(AIRPORT_PREFS)?;
    p.lock()?;
    let mut d = p.mutable_copy("InternetSharing");
    d.set(CFString::new("SSID"), CFData::from_buffer(h.ssid.as_bytes()).as_CFType());
    d.set(CFString::new("Channel"), CFNumber::from(i64::from(h.channel)).as_CFType());
    d.set(CFString::new("SecurityType"), CFString::new(&h.security).as_CFType());
    p.set_commit_apply("InternetSharing", &d)
}

/// Is Internet Sharing switched on (`NAT.Enabled`)?
pub fn sharing_enabled() -> bool {
    Prefs::open(NAT_PREFS)
        .ok()
        .and_then(|p| p.get_dict("NAT"))
        .and_then(|d| d.find(CFString::new("Enabled")).map(|v| v.clone()))
        .is_some_and(|v| {
            v.downcast::<CFNumber>().and_then(|n| n.to_i64()).map(|n| n != 0).or_else(|| v.downcast::<CFBoolean>().map(bool::from)).unwrap_or(false)
        })
}

/// Interfaces Internet Sharing shares to ("To devices using"), e.g. `en0`, `en11`.
pub fn sharing_devices() -> Vec<String> {
    Prefs::open(NAT_PREFS)
        .ok()
        .and_then(|p| p.get_dict("NAT"))
        .and_then(|d| d.find(CFString::new("SharingDevices")).map(|v| v.clone()))
        .and_then(|v| v.downcast::<core_foundation::array::CFArray>())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    // SAFETY: elements of SharingDevices are CFStrings; checked via the type id.
                    unsafe { CFType::wrap_under_get_rule(*x) }.downcast::<CFString>().map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Select the ports in "To devices using" (`NAT.SharingDevices`), the way System Settings does (root). Internet
/// Sharing reads this when it starts.
pub fn set_sharing_devices(devices: &[String]) -> Result<(), String> {
    let mut p = Prefs::open(NAT_PREFS)?;
    p.lock()?;
    let mut d = p.mutable_copy("NAT");
    let items: Vec<CFString> = devices.iter().map(|s| CFString::new(s)).collect();
    let arr = core_foundation::array::CFArray::from_CFTypes(&items);
    d.set(CFString::new("SharingDevices"), arr.as_CFType());
    p.set_commit_apply("NAT", &d)
}

/// The interface Internet Sharing shares *from* (`NAT.PrimaryInterface.Device`; `lo0` = Lanloom's TetherSource).
pub fn sharing_source_device() -> Option<String> {
    Prefs::open(NAT_PREFS)
        .ok()
        .and_then(|p| p.get_dict("NAT"))
        .and_then(|d| d.find(CFString::new("PrimaryInterface")).map(|v| v.clone()))
        .and_then(|v| v.downcast::<CFDictionary>())
        .and_then(|d| {
            // SAFETY: an untyped CFDictionary from the prefs, re-wrapped with CFString keys / CFType values.
            let d: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(d.as_concrete_TypeRef()) };
            dict_str(&d, "Device")
        })
}

/// NAT-PMP (port mapping for hotspot devices) is off (`NAT.NatPortMapDisabled` = 1).
pub fn nat_port_map_disabled() -> bool {
    Prefs::open(NAT_PREFS).ok().and_then(|p| p.get_dict("NAT")).and_then(|d| dict_num(&d, "NatPortMapDisabled")) == Some(1)
}

/// The network service Internet Sharing shares *from* (`NAT.PrimaryService`, a service id).
pub fn sharing_primary_service() -> Option<String> {
    Prefs::open(NAT_PREFS).ok().and_then(|p| p.get_dict("NAT")).and_then(|d| dict_str(&d, "PrimaryService"))
}

/// The id of the network service called `name` on interface `device` (e.g. TetherSource on lo0). The id changes if
/// the service is ever recreated, so it is looked up each time. With duplicates, the one in the current set wins.
pub fn service_id(name: &str, device: &str) -> Option<String> {
    let p = Prefs::open_network().ok()?;
    let services = p.get_dict("NetworkServices")?;
    let matching: Vec<String> = dict_keys(&services)
        .into_iter()
        .filter(|id| {
            dict_dict(&services, id).is_some_and(|svc| {
                dict_str(&svc, "UserDefinedName").as_deref() == Some(name)
                    && dict_dict(&svc, "Interface").and_then(|i| dict_str(&i, "DeviceName")).as_deref() == Some(device)
            })
        })
        .collect();
    if matching.len() <= 1 {
        return matching.into_iter().next();
    }
    // "/Sets/<id>" → Sets.<id>.Network.Service.{service ids}
    let in_set: Vec<String> = p
        .get_str("CurrentSet")
        .and_then(|cur| cur.rsplit('/').next().map(str::to_owned))
        .and_then(|set| p.get_dict("Sets").and_then(|sets| dict_dict(&sets, &set)))
        .and_then(|set| dict_dict(&set, "Network"))
        .and_then(|n| dict_dict(&n, "Service"))
        .map(|s| dict_keys(&s))
        .unwrap_or_default();
    matching.iter().find(|id| in_set.contains(id)).or(matching.first()).cloned()
}

/// Point Internet Sharing's "Share your connection from" at a service (and keep NAT-PMP off) (`NAT.PrimaryService` and
/// `NAT.PrimaryInterface`, written the way System Settings writes them for TetherSource), root. Ok(true) if it
/// changed anything; a no-op otherwise (the preferences watcher fires on every commit, so never write the same).
pub fn point_sharing_at(service_id: &str, device: &str, name: &str) -> Result<bool, String> {
    let mut p = Prefs::open(NAT_PREFS)?;
    let cur = p.get_dict("NAT");
    let cur_iface = cur.as_ref().and_then(|d| dict_dict(d, "PrimaryInterface"));
    let same = cur.as_ref().and_then(|d| dict_str(d, "PrimaryService")).as_deref() == Some(service_id)
        && cur_iface.as_ref().and_then(|i| dict_str(i, "Device")).as_deref() == Some(device)
        && cur_iface.as_ref().and_then(|i| dict_str(i, "PrimaryUserReadable")).as_deref() == Some(name)
        && cur.as_ref().and_then(|d| dict_num(d, "NatPortMapDisabled")) == Some(1);
    if same {
        return Ok(false);
    }
    p.lock()?;
    let mut d = p.mutable_copy("NAT");
    let iface = CFDictionary::from_CFType_pairs(&[
        (CFString::new("Device"), CFString::new(device).as_CFType()),
        (CFString::new("Enabled"), CFNumber::from(0i32).as_CFType()),
        (CFString::new("HardwareKey"), CFString::new("").as_CFType()),
        (CFString::new("PrimaryUserReadable"), CFString::new(name).as_CFType()),
    ]);
    d.set(CFString::new("PrimaryInterface"), iface.as_CFType());
    d.set(CFString::new("PrimaryService"), CFString::new(service_id).as_CFType());
    // No NAT-PMP / port mapping: hotspot devices may not ask the Mac to open ports (Lanloom's own NAT carries
    // their traffic anyway).
    d.set(CFString::new("NatPortMapDisabled"), CFNumber::from(1i32).as_CFType());
    p.set_commit_apply("NAT", &d)?;
    Ok(true)
}

/// Switch Internet Sharing on/off the way the Sharing toggle does (root).
pub fn set_sharing(on: bool) -> Result<(), String> {
    let mut p = Prefs::open(NAT_PREFS)?;
    p.lock()?;
    let mut d = p.mutable_copy("NAT");
    d.set(CFString::new("Enabled"), CFNumber::from(i32::from(on)).as_CFType());
    p.set_commit_apply("NAT", &d)
}

/// Replace the hotspot password in the System keychain (root). The existing item is modified in place so its
/// access list (the system Wi-Fi services) is kept; if it does not exist yet, macOS has never set up the hotspot
/// password and the user sets it once in System Settings.
pub fn set_password(wifi_if: &str, password: &str) -> Result<(), String> {
    let service = format!("com.apple.network.wlan.swap.ssid.{wifi_if}");
    let account = "AirPort";
    let path = std::ffi::CString::new(KEYCHAIN).map_err(|e| e.to_string())?;
    let mut kc: *mut c_void = std::ptr::null_mut();
    let mut item: *mut c_void = std::ptr::null_mut();
    // SAFETY: legacy SecKeychain API with valid buffers; every object we get is released below.
    unsafe {
        let r = SecKeychainOpen(path.as_ptr(), &mut kc);
        if r != 0 || kc.is_null() {
            return Err(format!("open System keychain: OSStatus {r}"));
        }
        let r = SecKeychainFindGenericPassword(
            kc,
            service.len() as u32,
            service.as_ptr(),
            account.len() as u32,
            account.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut item,
        );
        if r != 0 || item.is_null() {
            CFRelease(kc.cast_const());
            return Err(format!(
                "the hotspot password item ({service}) was not found (OSStatus {r}); set the password once in System Settings › Sharing"
            ));
        }
        let r = SecKeychainItemModifyAttributesAndData(item, std::ptr::null(), password.len() as u32, password.as_ptr());
        CFRelease(item.cast_const());
        CFRelease(kc.cast_const());
        if r != 0 {
            return Err(format!("update the hotspot password in the System keychain: OSStatus {r}"));
        }
    }
    Ok(())
}
