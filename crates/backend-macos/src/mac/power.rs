//! IOKit power assertion (`PreventUserIdleSystemSleep`; the display may sleep), PLAN.md §2.4.

use core_foundation::base::TCFType;
use core_foundation::string::{CFString, CFStringRef};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

const LEVEL_ON: u32 = 255;

pub fn assert_awake(reason: &str) -> Result<u32, i32> {
    let kind = CFString::new("PreventUserIdleSystemSleep");
    let name = CFString::new(reason);
    let mut id = 0u32;
    // SAFETY: valid CFStrings for the duration of the call; `id` is a valid out pointer.
    let r = unsafe { IOPMAssertionCreateWithName(kind.as_concrete_TypeRef(), LEVEL_ON, name.as_concrete_TypeRef(), &mut id) };
    if r == 0 { Ok(id) } else { Err(r) }
}

pub fn release(id: u32) -> Result<(), i32> {
    // SAFETY: plain IOKit call with an id we created.
    let r = unsafe { IOPMAssertionRelease(id) };
    if r == 0 { Ok(()) } else { Err(r) }
}
