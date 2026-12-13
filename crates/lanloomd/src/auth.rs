//! IPC peer authorization (PLAN.md §5.1): uid (getpeereid) + code signature of the peer process (LOCAL_PEERTOKEN
//! audit token → SecCodeCopyGuestWithAttributes → SecCodeCheckValidity against the configured requirement).

use std::os::fd::RawFd;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    pub uid: u32,
    pub signature_ok: bool,
}

pub trait Authorizer: Send + Sync {
    fn identify(&self, fd: RawFd) -> Option<Peer>;
    /// May this peer issue mutating requests?
    fn may_mutate(&self, p: &Peer) -> bool;
    /// May this peer read the full status (device names and addresses, hotspot name, phone serials, notices)?
    /// Others get only the router's state (see `Status::redacted`).
    fn may_read_all(&self, p: &Peer) -> bool {
        self.may_mutate(p)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn peer_uid(fd: RawFd) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid writes two integers through valid pointers.
    let r = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    (r == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
pub fn peer_uid(fd: RawFd) -> Option<u32> {
    // SAFETY: zeroed ucred is valid; getsockopt writes at most `len` bytes.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (r == 0).then_some(cred.uid)
}

/// uid of the user at the console: the active session on seat0, as logind publishes it. `None` on a machine
/// nobody is logged in to locally (a headless server): then only root controls the router.
#[cfg(target_os = "linux")]
pub fn console_uid() -> Option<u32> {
    backend_linux::sysfs::Sys::default().console_uid()
}

/// uid of the console (logged-in GUI) user = owner of /dev/console.
#[cfg(not(target_os = "linux"))]
pub fn console_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/dev/console").ok().map(|m| m.uid())
}

#[cfg(target_os = "macos")]
pub mod mac {
    use super::*;
    use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
    use core_foundation::data::CFData;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::{CFString, CFStringRef};
    use std::ffi::c_void;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecGuestAttributeAudit: CFStringRef;
        fn SecCodeCopyGuestWithAttributes(host: *const c_void, attrs: *const c_void, flags: u32, guest: *mut *const c_void) -> i32;
        fn SecRequirementCreateWithString(text: CFStringRef, flags: u32, req: *mut *const c_void) -> i32;
        fn SecCodeCheckValidity(code: *const c_void, flags: u32, req: *const c_void) -> i32;
    }

    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERTOKEN: libc::c_int = 6;

    pub fn audit_token(fd: RawFd) -> Option<[u8; 32]> {
        let mut tok = [0u8; 32];
        let mut len = tok.len() as libc::socklen_t;
        // SAFETY: getsockopt writes up to `len` bytes into `tok`.
        let r = unsafe { libc::getsockopt(fd, SOL_LOCAL, LOCAL_PEERTOKEN, tok.as_mut_ptr().cast(), &mut len) };
        (r == 0 && len as usize == tok.len()).then_some(tok)
    }

    pub fn check_signature(token: &[u8; 32], requirement: &str) -> bool {
        // SAFETY: Security framework calls with valid CF objects; every created object is released.
        unsafe {
            let data = CFData::from_buffer(token);
            let key = CFString::wrap_under_get_rule(kSecGuestAttributeAudit);
            let attrs = CFDictionary::from_CFType_pairs(&[(key, data.as_CFType())]);
            let mut code: *const c_void = std::ptr::null();
            if SecCodeCopyGuestWithAttributes(std::ptr::null(), attrs.as_concrete_TypeRef().cast(), 0, &mut code) != 0 || code.is_null() {
                return false;
            }
            let req_s = CFString::new(requirement);
            let mut req: *const c_void = std::ptr::null();
            let ok = SecRequirementCreateWithString(req_s.as_concrete_TypeRef(), 0, &mut req) == 0
                && !req.is_null()
                && SecCodeCheckValidity(code, 0, req) == 0;
            if !req.is_null() {
                CFRelease(req as CFTypeRef);
            }
            CFRelease(code as CFTypeRef);
            ok
        }
    }

    pub struct MacAuthorizer {
        pub requirement: String,
        pub require_signature: bool,
    }

    impl Authorizer for MacAuthorizer {
        fn identify(&self, fd: RawFd) -> Option<Peer> {
            let uid = peer_uid(fd)?;
            let signature_ok = audit_token(fd).is_some_and(|t| check_signature(&t, &self.requirement));
            Some(Peer { uid, signature_ok })
        }
        fn may_mutate(&self, p: &Peer) -> bool {
            let user_ok = p.uid == 0 || Some(p.uid) == console_uid();
            user_ok && (p.signature_ok || !self.require_signature)
        }
        fn may_read_all(&self, p: &Peer) -> bool {
            p.uid == 0 || Some(p.uid) == console_uid()
        }
    }
}

/// Linux: root and the user at the console may control the router (what polkit calls the active local user).
/// There is no code signature to check; any program that user runs can ask, as it can with NetworkManager.
#[cfg(target_os = "linux")]
pub struct ConsoleAuthorizer;

#[cfg(target_os = "linux")]
impl Authorizer for ConsoleAuthorizer {
    fn identify(&self, fd: RawFd) -> Option<Peer> {
        peer_uid(fd).map(|uid| Peer { uid, signature_ok: false })
    }
    fn may_mutate(&self, p: &Peer) -> bool {
        p.uid == 0 || Some(p.uid) == console_uid()
    }
}

/// Tests / development: trusts a fixed uid.
pub struct UidAuthorizer {
    pub allowed_uid: u32,
}

impl Authorizer for UidAuthorizer {
    fn identify(&self, fd: RawFd) -> Option<Peer> {
        peer_uid(fd).map(|uid| Peer { uid, signature_ok: false })
    }
    fn may_mutate(&self, p: &Peer) -> bool {
        p.uid == self.allowed_uid
    }
}
