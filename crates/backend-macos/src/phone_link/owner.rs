//! Who holds the phone's tethering interface when ours cannot claim it (`kIOReturnExclusiveAccess`).
//!
//! Live 2026-12-12: a second tethering app (AndroidTether, a root LaunchDaemon in `--watch` mode) opened the phone at
//! boot and again right after Lanloom's link came up; Lanloom then retried the claim forever and the menu said only
//! "Waiting for the phone". IOKit records the holder on the device and on each claimed interface as
//! `UsbExclusiveOwner` = `"pid 526, android-tether"` (a user client) or a driver class name such as `"AppleUserECM"`.
//! Reading that property is read-only and needs no privileges; it lets the menu name the program to quit.
//!
//! Parsing and naming are pure (tested on every OS); the IORegistry read is a thin macOS-only shell.

/// `UsbExclusiveOwner` → `(pid, name)`. User clients read `"pid 526, android-tether"`; in-kernel and DriverKit
/// drivers are a bare class name (`"AppleUserECM"`), with no pid.
pub fn parse_owner(raw: &str) -> (Option<u32>, String) {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("pid ")
        && let Some((pid, name)) = rest.split_once(',')
        && let Ok(pid) = pid.trim().parse::<u32>()
    {
        return (Some(pid), name.trim().to_owned());
    }
    (None, raw.to_owned())
}

/// A name a person recognises: the app bundle (`/Applications/AndroidTether.app/Contents/MacOS/android-tether` →
/// `AndroidTether`), else the executable's file name.
pub fn display_name(exe_path: &str) -> Option<String> {
    if let Some(i) = exe_path.find(".app/") {
        let bundle = &exe_path[..i];
        let name = bundle.rsplit('/').next().unwrap_or(bundle);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    exe_path.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The user-facing description: `"AndroidTether (pid 526)"`, or `"AppleUserECM (a macOS driver)"`.
pub fn describe(raw: &str, exe_path: Option<&str>) -> String {
    match parse_owner(raw) {
        (Some(pid), name) => {
            let shown = exe_path.and_then(display_name).unwrap_or(name);
            format!("{shown} (pid {pid})")
        }
        (None, name) if name.is_empty() => "another program".to_owned(),
        (None, name) => format!("{name} (a macOS driver)"),
    }
}

/// Who holds the interface: its pid (none for a driver) and the description shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: Option<u32>,
    pub shown: String,
}

impl Holder {
    /// The holder is this very process (a handle from our previous session not released yet), not another program.
    pub fn is_self(&self) -> bool {
        self.pid == Some(std::process::id())
    }
}

/// Best effort: who holds the comm interface (else the device) of the USB device with this registry entry id.
#[cfg(target_os = "macos")]
pub fn exclusive_owner(registry_entry_id: u64, comm_interface: u8) -> Option<Holder> {
    let raw = mac::read_owner(registry_entry_id, comm_interface)?;
    let pid = parse_owner(&raw).0;
    let path = pid.and_then(mac::pid_path);
    Some(Holder { pid, shown: describe(&raw, path.as_deref()) })
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_char, c_void};

    use core_foundation::base::{CFType, CFTypeRef, TCFType};
    use core_foundation::number::CFNumber;
    use core_foundation::string::{CFString, CFStringRef};

    type IoObject = u32;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IORegistryEntryIDMatching(entry_id: u64) -> *mut c_void;
        fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> IoObject;
        fn IORegistryEntryGetChildIterator(entry: IoObject, plane: *const c_char, iterator: *mut IoObject) -> i32;
        fn IOIteratorNext(iterator: IoObject) -> IoObject;
        fn IORegistryEntryCreateCFProperty(entry: IoObject, key: CFStringRef, allocator: *const c_void, options: u32) -> CFTypeRef;
        fn IOObjectRelease(o: IoObject) -> i32;
    }

    /// Releases an io_object_t on drop (0 = none).
    struct Obj(IoObject);
    impl Drop for Obj {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { IOObjectRelease(self.0) };
            }
        }
    }

    fn property(entry: IoObject, key: &str) -> Option<CFType> {
        let k = CFString::new(key);
        let v = unsafe { IORegistryEntryCreateCFProperty(entry, k.as_concrete_TypeRef(), std::ptr::null(), 0) };
        (!v.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(v) })
    }

    fn string(entry: IoObject, key: &str) -> Option<String> {
        property(entry, key)?.downcast::<CFString>().map(|s| s.to_string())
    }

    fn number(entry: IoObject, key: &str) -> Option<i64> {
        property(entry, key)?.downcast::<CFNumber>().and_then(|n| n.to_i64())
    }

    pub fn read_owner(registry_entry_id: u64, comm_interface: u8) -> Option<String> {
        // IOServiceGetMatchingService consumes the matching dictionary.
        let matching = unsafe { IORegistryEntryIDMatching(registry_entry_id) };
        if matching.is_null() {
            return None;
        }
        let device = Obj(unsafe { IOServiceGetMatchingService(0, matching) });
        if device.0 == 0 {
            return None;
        }
        let mut it: IoObject = 0;
        let plane = c"IOService";
        let mut fallback = None;
        if unsafe { IORegistryEntryGetChildIterator(device.0, plane.as_ptr(), &mut it) } == 0 {
            let it = Obj(it);
            loop {
                let child = Obj(unsafe { IOIteratorNext(it.0) });
                if child.0 == 0 {
                    break;
                }
                let Some(owner) = string(child.0, "UsbExclusiveOwner") else { continue };
                if number(child.0, "bInterfaceNumber") == Some(i64::from(comm_interface)) {
                    return Some(owner);
                }
                fallback.get_or_insert(owner);
            }
        }
        fallback.or_else(|| string(device.0, "UsbExclusiveOwner"))
    }

    /// The executable of a running process (works for other users' processes; `None` if it already exited).
    pub fn pid_path(pid: u32) -> Option<String> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        String::from_utf8(buf).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_client_and_driver_owners() {
        // verbatim from ioreg on 2026-12-12 (V2437 held by AndroidTether; a USB Ethernet dongle held by Apple's driver)
        assert_eq!(parse_owner("pid 526, android-tether"), (Some(526), "android-tether".to_owned()));
        assert_eq!(parse_owner("AppleUserECM"), (None, "AppleUserECM".to_owned()));
        assert_eq!(parse_owner("pid x, odd"), (None, "pid x, odd".to_owned()));
    }

    #[test]
    fn names_the_app_bundle_when_there_is_one() {
        assert_eq!(
            display_name("/Applications/AndroidTether.app/Contents/MacOS/android-tether").as_deref(),
            Some("AndroidTether")
        );
        assert_eq!(display_name("/usr/local/bin/horndis-helper").as_deref(), Some("horndis-helper"));
        assert_eq!(display_name("").as_deref(), None);
    }

    #[test]
    fn our_own_handle_is_not_another_program() {
        let me = Holder { pid: Some(std::process::id()), shown: "lanloomd".into() };
        assert!(me.is_self());
        assert!(!Holder { pid: Some(std::process::id().wrapping_add(1)), shown: "x".into() }.is_self());
        assert!(!Holder { pid: None, shown: "AppleUserECM (a macOS driver)".into() }.is_self());
    }

    #[test]
    fn describes_for_the_menu() {
        let exe = "/Applications/AndroidTether.app/Contents/MacOS/android-tether";
        assert_eq!(describe("pid 526, android-tether", Some(exe)), "AndroidTether (pid 526)");
        assert_eq!(describe("pid 526, android-tether", None), "android-tether (pid 526)");
        assert_eq!(describe("AppleUserECM", None), "AppleUserECM (a macOS driver)");
        assert_eq!(describe("", None), "another program");
    }
}
