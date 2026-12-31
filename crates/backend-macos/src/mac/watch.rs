//! Native event sources (M6), all on one dedicated CFRunLoop thread feeding the broker's `mpsc`:
//!
//! * SCDynamicStore: `State:/Network/Interface`, `Global/IPv4|DNS`, and per-interface keys of `bridge*`, `feth*` and
//!   the wired members (`en11`).
//! * SCPreferences: the network preferences (TetherSource service) and `com.apple.nat.plist` (Internet Sharing).
//! * `IORegisterForSystemPower`: `CanSystemSleep` is allowed at once; `WillSleep` is forwarded and acknowledged
//!   (`IOAllowPowerChange`) as soon as the broker acks, or by this thread after 100 ms at the latest; `HasPoweredOn`
//!   → `DidWake`.
//! * IOPMrootDomain general interest: clamshell open/closed.
//! * `IOPSNotificationCreateRunLoopSource`: battery percent / AC changes.
//! * notify(3) `com.apple.system.thermalpressurelevel` on a small blocking thread (Darwin notify-center callbacks
//!   would need the main run loop, which the broker does not run).
//!
//! The mapping of keys/messages to events is pure and tested in `events.rs`; this file is the thin FFI shell.
//! Registration only observes: nothing here changes system state (sleep is never vetoed).

use std::ffi::{CString, c_char, c_void};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::runloop::{CFRunLoop, CFRunLoopRef, CFRunLoopSource, CFRunLoopSourceRef, kCFRunLoopCommonModes};
use core_foundation::string::{CFString, CFStringRef};
use platform::{PlatformEvent, PowerEvent, SleepAckToken};
use system_configuration::dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder, SCDynamicStoreCallBackContext};
use tokio::sync::mpsc;

use super::events::{self, PowerMsg};

type IoObject = u32;
type IoConnect = u32;
type NotificationPort = *mut c_void;
type InterestCallback = extern "C" fn(refcon: *mut c_void, service: IoObject, msg: u32, arg: *mut c_void);
type PsCallback = extern "C" fn(ctx: *mut c_void);
type PrefsCallback = extern "C" fn(prefs: *mut c_void, notification: u32, info: *mut c_void);

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(refcon: *mut c_void, port: *mut NotificationPort, cb: InterestCallback, notifier: *mut IoObject) -> IoConnect;
    fn IOAllowPowerChange(kernel_port: IoConnect, notification_id: isize) -> i32;
    fn IONotificationPortGetRunLoopSource(port: NotificationPort) -> CFRunLoopSourceRef;
    fn IONotificationPortCreate(main_port: u32) -> NotificationPort;
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> IoObject;
    fn IOServiceAddInterestNotification(
        port: NotificationPort,
        service: IoObject,
        interest: *const c_char,
        cb: InterestCallback,
        refcon: *mut c_void,
        notification: *mut IoObject,
    ) -> i32;
    fn IORegistryEntryCreateCFProperty(entry: IoObject, key: CFStringRef, allocator: *const c_void, options: u32) -> CFTypeRef;
    fn IOObjectRelease(o: IoObject) -> i32;
    fn IOPSNotificationCreateRunLoopSource(cb: PsCallback, ctx: *mut c_void) -> CFRunLoopSourceRef;
    fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
    fn IOPSCopyPowerSourcesList(blob: CFTypeRef) -> CFArrayRef;
    fn IOPSGetPowerSourceDescription(blob: CFTypeRef, ps: CFTypeRef) -> CFDictionaryRef;
}

#[repr(C)]
struct PrefsContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCPreferencesCreate(alloc: *const c_void, name: CFStringRef, prefs_id: CFStringRef) -> *mut c_void;
    fn SCPreferencesSetCallback(prefs: *mut c_void, cb: PrefsCallback, ctx: *mut PrefsContext) -> u8;
    fn SCPreferencesScheduleWithRunLoop(prefs: *mut c_void, rl: CFRunLoopRef, mode: CFStringRef) -> u8;
}

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, token: *mut i32) -> u32;
    fn notify_get_state(token: i32, state: *mut u64) -> u32;
    fn notify_register_file_descriptor(name: *const c_char, fd: *mut i32, flags: i32, token: *mut i32) -> u32;
}

/// Bound on how long a `WillSleep` waits for the broker's ack before this thread acks itself.
pub const SLEEP_ACK_DEADLINE: Duration = Duration::from_millis(100);

/// Shared between the run-loop thread (sets `pending`) and the broker (`MacBackend::ack_sleep`).
#[derive(Default)]
pub struct SleepAck {
    pending: Mutex<Option<isize>>,
    cv: Condvar,
    root_port: AtomicU32,
}

impl SleepAck {
    /// Acknowledge a `WillSleep` (idempotent; a late ack after the 100 ms self-ack is a no-op).
    pub fn ack(&self, token: isize) {
        let mut p = match self.pending.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if *p == Some(token) {
            allow(self.root_port.load(Ordering::SeqCst), token);
            *p = None;
            self.cv.notify_all();
        }
    }
}

fn allow(root: IoConnect, token: isize) {
    if root != 0 {
        // SAFETY: plain IOKit call with the root-domain connection from IORegisterForSystemPower.
        let _ = unsafe { IOAllowPowerChange(root, token) };
    }
}

struct Ctx {
    tx: mpsc::Sender<PlatformEvent>,
    ack: Arc<SleepAck>,
    last_batt: Mutex<(Option<u8>, bool)>,
}

impl Ctx {
    fn send(&self, e: PlatformEvent) {
        // Never block a run-loop callback; the reconciler is level-triggered, so a dropped hint is harmless.
        let _ = self.tx.try_send(e);
    }
}

extern "C" fn on_power(refcon: *mut c_void, _service: IoObject, msg: u32, arg: *mut c_void) {
    // SAFETY: refcon is the leaked `Ctx` (lives for the process).
    let ctx = unsafe { &*refcon.cast::<Ctx>() };
    let token = arg as isize;
    match events::classify_power_message(msg, arg as usize) {
        PowerMsg::AllowNow => allow(ctx.ack.root_port.load(Ordering::SeqCst), token),
        PowerMsg::WillSleep => {
            let mut p = match ctx.ack.pending.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            *p = Some(token);
            ctx.send(PlatformEvent::Power(PowerEvent::WillSleep { ack: SleepAckToken(token) }));
            let (mut p, _) = match ctx.ack.cv.wait_timeout_while(p, SLEEP_ACK_DEADLINE, |p| p.is_some()) {
                Ok(v) => v,
                Err(e) => e.into_inner(),
            };
            if p.is_some() {
                allow(ctx.ack.root_port.load(Ordering::SeqCst), token);
                *p = None;
            }
        }
        PowerMsg::DidWake => ctx.send(PlatformEvent::Power(PowerEvent::DidWake)),
        PowerMsg::Clamshell { .. } | PowerMsg::Ignore => {}
    }
}

/// IOPMrootDomain general interest: clamshell only (it also carries sleep messages that belong to the
/// IORegisterForSystemPower channel above and must not be acknowledged twice).
extern "C" fn on_root_interest(refcon: *mut c_void, _service: IoObject, msg: u32, arg: *mut c_void) {
    // SAFETY: refcon is the leaked `Ctx`.
    let ctx = unsafe { &*refcon.cast::<Ctx>() };
    if let PowerMsg::Clamshell { closed } = events::classify_power_message(msg, arg as usize) {
        ctx.send(PlatformEvent::Power(PowerEvent::ClamshellChanged { closed }));
    }
}

extern "C" fn on_prefs(_prefs: *mut c_void, _notification: u32, info: *mut c_void) {
    // SAFETY: info is the leaked `Ctx`.
    let ctx = unsafe { &*info.cast::<Ctx>() };
    ctx.send(events::classify_prefs_change());
}

extern "C" fn on_power_source(c: *mut c_void) {
    // SAFETY: c is the leaked `Ctx`.
    let ctx = unsafe { &*c.cast::<Ctx>() };
    let now = battery();
    let mut last = match ctx.last_batt.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if *last != now {
        *last = now;
        if let Some(percent) = now.0 {
            ctx.send(PlatformEvent::Power(PowerEvent::BatteryChanged { percent, on_ac: now.1 }));
        }
    }
}

fn on_store(_store: SCDynamicStore, changed: CFArray<CFString>, info: &mut (mpsc::Sender<PlatformEvent>, Vec<String>, String)) {
    let mut sent: Vec<PlatformEvent> = Vec::new();
    for key in changed.iter() {
        if let Some(e) = events::classify_store_key(&key.to_string(), &info.1, &info.2)
            && !sent.contains(&e)
        {
            let _ = info.0.try_send(e.clone());
            sent.push(e);
        }
    }
}

/// Battery percent (`None` without a battery) and AC, from IOPS (no subprocess).
pub fn battery() -> (Option<u8>, bool) {
    // SAFETY: IOPS copy/get functions; the blob and list follow the create rule, descriptions the get rule.
    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return (None, true);
        }
        let blob = CFType::wrap_under_create_rule(blob);
        let list = IOPSCopyPowerSourcesList(blob.as_CFTypeRef());
        if list.is_null() {
            return (None, true);
        }
        let list: CFArray<CFType> = CFArray::wrap_under_create_rule(list);
        for ps in list.iter() {
            let d = IOPSGetPowerSourceDescription(blob.as_CFTypeRef(), ps.as_CFTypeRef());
            if d.is_null() {
                continue;
            }
            let d: CFDictionary<CFString, CFType> = CFDictionary::wrap_under_get_rule(d);
            let num = |k: &str| d.find(CFString::new(k)).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_i64());
            let st = d.find(CFString::new("Power Source State")).and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string());
            let typ = d.find(CFString::new("Type")).and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string());
            if typ.as_deref() == Some("InternalBattery") {
                return events::battery(num("Current Capacity"), num("Max Capacity"), st.as_deref());
            }
        }
        (None, true)
    }
}

/// Current thermal pressure level (0 nominal … 4 sleeping); 0 if unavailable.
pub fn thermal_level() -> u64 {
    // One registration for the life of the process: notifyd limits them per process, and past that limit this would
    // read 0 (cool) for ever. Only a working one is kept.
    static TOKEN: Mutex<Option<i32>> = Mutex::new(None);
    let mut token = TOKEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tok = match *token {
        Some(t) => t,
        None => {
            let Ok(name) = CString::new(events::THERMAL_NOTIFY_NAME) else { return 0 };
            let mut t = 0i32;
            // SAFETY: valid C string and out pointer.
            if unsafe { notify_register_check(name.as_ptr(), &mut t) } != 0 {
                return 0;
            }
            *token.insert(t)
        }
    };
    let mut state = 0u64;
    // SAFETY: a token from a successful registration, and a valid out pointer.
    if unsafe { notify_get_state(tok, &mut state) } != 0 {
        *token = None; // register again next time
        return 0;
    }
    state
}

/// One property of the first IOService of `class` (create rule; `None` if absent).
fn io_property(class: &std::ffi::CStr, key: &str) -> Option<CFType> {
    // SAFETY: matching dictionary consumed by IOServiceGetMatchingService; the service object is released.
    unsafe {
        let m = IOServiceMatching(class.as_ptr());
        let svc = IOServiceGetMatchingService(0, m);
        if svc == 0 {
            return None;
        }
        let key = CFString::new(key);
        let v = IORegistryEntryCreateCFProperty(svc, key.as_concrete_TypeRef(), std::ptr::null(), 0);
        IOObjectRelease(svc);
        if v.is_null() { None } else { Some(CFType::wrap_under_create_rule(v)) }
    }
}

/// Clamshell closed now (`AppleClamshellState`); `None` on Macs without a lid.
pub fn clamshell_closed() -> Option<bool> {
    io_property(c"IOPMrootDomain", "AppleClamshellState")?.downcast::<CFBoolean>().map(bool::from)
}

/// Closing the lid puts the Mac to sleep now (`AppleClamshellCausesSleep`): false with an external display in use
/// (closed-display mode) or while sleep is disabled.
pub fn clamshell_causes_sleep() -> Option<bool> {
    io_property(c"IOPMrootDomain", "AppleClamshellCausesSleep")?.downcast::<CFBoolean>().map(bool::from)
}

/// Time since the last keyboard / mouse / trackpad input (`HIDIdleTime`).
pub fn user_idle() -> Option<std::time::Duration> {
    let v = io_property(c"IOHIDSystem", "HIDIdleTime")?;
    let ns = v.downcast::<core_foundation::number::CFNumber>().and_then(|n| n.to_i64())?;
    u64::try_from(ns).ok().map(std::time::Duration::from_nanos)
}

/// Start every watcher. Returns the sleep-ack handle (for `ack_sleep`). The threads live for the process; if the
/// receiver is dropped, callbacks keep running but their sends fail (harmless).
pub fn start(tx: mpsc::Sender<PlatformEvent>, wired: Vec<String>, wifi: String) -> Arc<SleepAck> {
    let ack = Arc::new(SleepAck::default());
    let ack2 = Arc::clone(&ack);
    let tx_thermal = tx.clone();
    let spawned = std::thread::Builder::new().name("lanloom-watch".into()).spawn(move || run_loop_thread(tx, wired, wifi, ack2));
    if let Err(e) = spawned {
        tracing::error!("watcher thread: {e}");
    }
    if let Err(e) = std::thread::Builder::new().name("lanloom-thermal".into()).spawn(move || thermal_thread(tx_thermal)) {
        tracing::error!("thermal thread: {e}");
    }
    ack
}

fn run_loop_thread(tx: mpsc::Sender<PlatformEvent>, wired: Vec<String>, wifi: String, ack: Arc<SleepAck>) {
    let rl = CFRunLoop::get_current();
    // SAFETY: the mode constant is a static CFString.
    let mode = unsafe { kCFRunLoopCommonModes };

    // 1. dynamic store
    let patterns = events::store_patterns(&wired, &wifi);
    let store = SCDynamicStoreBuilder::new("lanloom-watch")
        .callback_context(SCDynamicStoreCallBackContext { callout: on_store, info: (tx.clone(), wired, wifi) })
        .build();
    let keys: Vec<CFString> = events::STORE_KEYS.iter().map(|k| CFString::new(k)).collect();
    let pats: Vec<CFString> = patterns.iter().map(|p| CFString::new(p)).collect();
    if store.set_notification_keys(&CFArray::from_CFTypes(&keys), &CFArray::from_CFTypes(&pats)) {
        rl.add_source(&store.create_run_loop_source(), mode);
    } else {
        tracing::warn!("SCDynamicStore notifications unavailable; safety tick only");
    }

    // Leaked for the process lifetime: callbacks receive it as a raw pointer.
    let ctx: &'static Ctx = Box::leak(Box::new(Ctx { tx, ack: Arc::clone(&ack), last_batt: Mutex::new(battery()) }));
    let ctx_ptr = (ctx as *const Ctx).cast_mut().cast::<c_void>();

    // 2. SCPreferences (TetherSource service, Internet Sharing)
    for prefs_id in [None, Some("com.apple.nat.plist")] {
        let name = CFString::new("lanloom-watch");
        let id = prefs_id.map(CFString::new);
        // SAFETY: valid CFStrings; the prefs object is intentionally kept (scheduled for the process lifetime).
        unsafe {
            let p = SCPreferencesCreate(
                std::ptr::null(),
                name.as_concrete_TypeRef(),
                id.as_ref().map_or(std::ptr::null(), |s| s.as_concrete_TypeRef()),
            );
            if p.is_null() {
                tracing::warn!("SCPreferencesCreate({prefs_id:?}) failed");
                continue;
            }
            let mut c = PrefsContext {
                version: 0,
                info: ctx_ptr,
                retain: std::ptr::null(),
                release: std::ptr::null(),
                copy_description: std::ptr::null(),
            };
            if SCPreferencesSetCallback(p, on_prefs, &mut c) == 0
                || SCPreferencesScheduleWithRunLoop(p, rl.as_concrete_TypeRef(), mode) == 0
            {
                tracing::warn!("SCPreferences notifications for {prefs_id:?} unavailable");
            }
        }
    }

    // 3. system power (sleep/wake) and 4. clamshell, on one IONotificationPort each
    // SAFETY: IOKit registration with the leaked ctx as refcon; ports and notifiers live for the process.
    unsafe {
        let mut port: NotificationPort = std::ptr::null_mut();
        let mut notifier: IoObject = 0;
        let root = IORegisterForSystemPower(ctx_ptr, &mut port, on_power, &mut notifier);
        if root == 0 || port.is_null() {
            tracing::warn!("IORegisterForSystemPower failed: no sleep/wake events (wake is still caught by the safety tick)");
        } else {
            ack.root_port.store(root, Ordering::SeqCst);
            rl.add_source(&CFRunLoopSource::wrap_under_get_rule(IONotificationPortGetRunLoopSource(port)), mode);
        }

        let cport = IONotificationPortCreate(0);
        let svc = IOServiceGetMatchingService(0, IOServiceMatching(c"IOPMrootDomain".as_ptr()));
        let mut note: IoObject = 0;
        if !cport.is_null()
            && svc != 0
            && IOServiceAddInterestNotification(cport, svc, c"IOGeneralInterest".as_ptr(), on_root_interest, ctx_ptr, &mut note) == 0
        {
            rl.add_source(&CFRunLoopSource::wrap_under_get_rule(IONotificationPortGetRunLoopSource(cport)), mode);
        } else {
            tracing::warn!("clamshell notifications unavailable");
        }

        // 5. battery / AC
        let ps = IOPSNotificationCreateRunLoopSource(on_power_source, ctx_ptr);
        if ps.is_null() {
            tracing::warn!("IOPS notifications unavailable");
        } else {
            rl.add_source(&CFRunLoopSource::wrap_under_create_rule(ps), mode);
        }
    }
    tracing::info!("native watchers running (dynamic store, preferences, power, clamshell, battery)");
    CFRunLoop::run_current();
    tracing::warn!("watcher run loop exited");
}

fn thermal_thread(tx: mpsc::Sender<PlatformEvent>) {
    let Ok(name) = CString::new(events::THERMAL_NOTIFY_NAME) else { return };
    let mut fd = -1i32;
    let mut tok = 0i32;
    // SAFETY: valid C string and out pointers.
    if unsafe { notify_register_file_descriptor(name.as_ptr(), &mut fd, 0, &mut tok) } != 0 || fd < 0 {
        tracing::warn!("thermal notifications unavailable");
        return;
    }
    let mut serious = events::thermal_serious(thermal_level());
    loop {
        let mut b = [0u8; 4];
        // SAFETY: reading into a local buffer from the notify fd we own.
        let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) };
        if n <= 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        let now = events::thermal_serious(thermal_level());
        if now != serious {
            serious = now;
            if tx.blocking_send(PlatformEvent::Power(PowerEvent::Thermal { critical: now })).is_err() {
                return;
            }
        }
    }
}
