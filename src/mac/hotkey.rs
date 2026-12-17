//! Global Ctrl+Option+B with Carbon's RegisterEventHotKey, which needs no Accessibility permission.

use std::{cell::RefCell, ffi::c_void, ptr};

use crate::util::log;

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: Handler,
        num_types: u32,
        list: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut *mut c_void,
    ) -> i32;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: *mut c_void,
        options: u32,
        out_ref: *mut *mut c_void,
    ) -> i32;
}

const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const CONTROL_KEY: u32 = 1 << 12;
const OPTION_KEY: u32 = 1 << 11;
const KVK_ANSI_B: u32 = 0x0B;

thread_local! {
    static ON_PRESS: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

extern "C" fn on_hotkey(_next: *mut c_void, _event: *mut c_void, _user: *mut c_void) -> i32 {
    ON_PRESS.with_borrow(|f| {
        if let Some(f) = f {
            f();
        }
    });
    0
}

pub fn register(f: impl Fn() + 'static) {
    ON_PRESS.with_borrow_mut(|slot| *slot = Some(Box::new(f)));
    let spec = EventTypeSpec { event_class: K_EVENT_CLASS_KEYBOARD, event_kind: K_EVENT_HOT_KEY_PRESSED };
    unsafe {
        let target = GetApplicationEventTarget();
        let status = InstallEventHandler(target, on_hotkey, 1, &spec, ptr::null_mut(), ptr::null_mut());
        if status != 0 {
            log(format!("hotkey handler unavailable: {status}"));
            return;
        }
        let id = EventHotKeyId { signature: u32::from_be_bytes(*b"wing"), id: 1 };
        let mut hk = ptr::null_mut();
        let status = RegisterEventHotKey(KVK_ANSI_B, CONTROL_KEY | OPTION_KEY, id, target, 0, &mut hk);
        if status != 0 {
            log(format!("hotkey Ctrl+Option+B unavailable: {status}"));
        }
    }
}
