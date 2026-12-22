//! Global keyboard shortcuts through Carbon hot keys. GPUI has no API for
//! these. Carbon hot keys need no Accessibility or Input Monitoring
//! permission: the app only ever sees the registered combinations.

use crate::engine::{Command, EngineHandle};
use std::ffi::c_void;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub command: Command,
    /// Position on an ANSI keyboard, so the active layout does not matter.
    key_code: u32,
    /// What the menu shows, always with ⌃⌥.
    pub key: &'static str,
}

/// Not ⌃⌥Space: macOS uses that for the next input source, and it is on as soon
/// as there are two keyboard layouts.
pub const CALL: Shortcut = Shortcut {
    command: Command::ToggleCall,
    key_code: 9, // kVK_ANSI_V
    key: "v",
};
pub const MUTE: Shortcut = Shortcut {
    command: Command::ToggleMute,
    key_code: 46, // kVK_ANSI_M
    key: "m",
};
const ALL: [Shortcut; 2] = [CALL, MUTE];

type OsStatus = i32;
type Ref = *mut c_void;
type Handler = extern "C" fn(Ref, Ref, *mut c_void) -> OsStatus;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    class: u32,
    kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HotKeyId {
    signature: u32,
    id: u32,
}

const NO_ERR: OsStatus = 0;
const EVENT_NOT_HANDLED: OsStatus = -9874;
const CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const HOT_KEY_PRESSED: u32 = 5;
const PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const CONTROL_OPTION: u32 = 0x1000 | 0x0800;
/// Registration fails when the combination is taken. Without it, two running
/// copies of the app would both start a (paid) call on one key press.
const EXCLUSIVE: u32 = 1;
const SIGNATURE: u32 = u32::from_be_bytes(*b"T3Vc");

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> Ref;
    fn InstallEventHandler(
        target: Ref,
        handler: Handler,
        type_count: usize,
        types: *const EventTypeSpec,
        user_data: *mut c_void,
        out: *mut Ref,
    ) -> OsStatus;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: HotKeyId,
        target: Ref,
        options: u32,
        out: *mut Ref,
    ) -> OsStatus;
    fn GetEventParameter(
        event: Ref,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> OsStatus;
    fn CreateEvent(
        allocator: *const c_void,
        class: u32,
        kind: u32,
        time: f64,
        attributes: u32,
        out: *mut Ref,
    ) -> OsStatus;
    fn SetEventParameter(
        event: Ref,
        name: u32,
        kind: u32,
        size: usize,
        data: *const c_void,
    ) -> OsStatus;
    fn SendEventToEventTarget(event: Ref, target: Ref) -> OsStatus;
    fn ReleaseEvent(event: Ref);
}

/// Registers the shortcuts for the rest of the process; macOS releases them when
/// it exits. Call once, on the main thread. Returns those that work: another app
/// may already own a combination.
pub fn register(engine: EngineHandle) -> Vec<Shortcut> {
    let types = [EventTypeSpec {
        class: CLASS_KEYBOARD,
        kind: HOT_KEY_PRESSED,
    }];
    let engine: &'static EngineHandle = Box::leak(Box::new(engine));
    // SAFETY: `types` outlives the call, and the handler's user data is never freed.
    let status = unsafe {
        InstallEventHandler(
            GetApplicationEventTarget(),
            on_hot_key,
            types.len(),
            types.as_ptr(),
            std::ptr::from_ref(engine).cast_mut().cast(),
            std::ptr::null_mut(),
        )
    };
    if status != NO_ERR {
        t3voice_core::logln!("shortcuts unavailable: status={status}");
        return Vec::new();
    }
    ALL.into_iter()
        .enumerate()
        .filter(|(index, shortcut)| {
            let mut hot_key = std::ptr::null_mut();
            // SAFETY: plain values; the reference is deliberately never released.
            let status = unsafe {
                RegisterEventHotKey(
                    shortcut.key_code,
                    CONTROL_OPTION,
                    hot_key_id(*index),
                    GetApplicationEventTarget(),
                    EXCLUSIVE,
                    &mut hot_key,
                )
            };
            if status != NO_ERR {
                t3voice_core::logln!("shortcut {:?} taken: status={status}", shortcut.command);
            }
            status == NO_ERR
        })
        .map(|(_, shortcut)| shortcut)
        .collect()
}

fn hot_key_id(index: usize) -> HotKeyId {
    HotKeyId {
        signature: SIGNATURE,
        id: index as u32,
    }
}

/// One event per press: holding the keys does not repeat it.
extern "C" fn on_hot_key(_: Ref, event: Ref, engine: *mut c_void) -> OsStatus {
    let mut id = HotKeyId::default();
    // SAFETY: the buffer has the size of the requested type.
    let status = unsafe {
        GetEventParameter(
            event,
            PARAM_DIRECT_OBJECT,
            TYPE_HOT_KEY_ID,
            std::ptr::null_mut(),
            size_of::<HotKeyId>(),
            std::ptr::null_mut(),
            std::ptr::from_mut(&mut id).cast(),
        )
    };
    match ALL.get(id.id as usize) {
        Some(shortcut) if status == NO_ERR && id.signature == SIGNATURE => {
            // SAFETY: `register` leaked this handle.
            unsafe { &*engine.cast::<EngineHandle>() }.send(shortcut.command.clone());
            NO_ERR
        }
        _ => EVENT_NOT_HANDLED,
    }
}

/// Delivers the event macOS sends for a pressed hot key to this process only,
/// for `--menubar-check`. No keyboard event reaches the system.
pub fn simulate(shortcut: Shortcut) -> bool {
    let Some(index) = ALL.iter().position(|known| *known == shortcut) else {
        return false;
    };
    let id = hot_key_id(index);
    let mut event = std::ptr::null_mut();
    // SAFETY: the event is used only after it was created, and released once.
    unsafe {
        if CreateEvent(
            std::ptr::null(),
            CLASS_KEYBOARD,
            HOT_KEY_PRESSED,
            0.,
            0,
            &mut event,
        ) != NO_ERR
        {
            return false;
        }
        let sent = SetEventParameter(
            event,
            PARAM_DIRECT_OBJECT,
            TYPE_HOT_KEY_ID,
            size_of::<HotKeyId>(),
            std::ptr::from_ref(&id).cast(),
        ) == NO_ERR
            && SendEventToEventTarget(event, GetApplicationEventTarget()) == NO_ERR;
        ReleaseEvent(event);
        sent
    }
}
