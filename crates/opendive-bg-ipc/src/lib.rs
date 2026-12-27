//! OpenDive Background Window Hook IPC & Host Controller.
//!
//! Provides:
//! - [`protocol`]: Lock-free `#[repr(C)]` [`SharedBgState`] layout and RAII [`SharedMapping`]
//!   wrapper over Win32 named file mappings (`Local\OpenDiveBgPid_<pid>`).
//! - [`controller`]: Safe host-side [`BgHookController`] handling architecture checks,
//!   `LoadLibraryW` injection, heartbeat maintenance, virtual input state updates, and clean teardown.

pub mod controller;
pub mod protocol;

pub use controller::{BgHookController, BgHookStatus};
pub use protocol::{
    decode_synthetic_raw_input, decode_synthetic_raw_mouse, mapping_name_for_pid,
    mapping_name_wide_for_pid, now_unix_ms, LlEventSlot, RawKeySlot, RawMouseSlot, SharedBgState,
    SharedMapping, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, DEFAULT_HEARTBEAT_MAX_AGE_MS,
    FLAGS_DEFAULT_ALL, FLAG_ACTIVE, FLAG_BLOCK_PHYS_MOUSE, FLAG_FAKE_ACTIVE, FLAG_LOCK_CURSOR,
    FLAG_LOCK_KEYS, FLAG_UNBIND_REQUESTED, HOOK_BIT_CLIP_CURSOR, HOOK_BIT_GET_ACTIVE_WINDOW,
    HOOK_BIT_GET_ASYNC_KEY_STATE, HOOK_BIT_GET_CLIP_CURSOR, HOOK_BIT_GET_CURSOR_POS,
    HOOK_BIT_GET_FOCUS, HOOK_BIT_GET_FOREGROUND_WINDOW, HOOK_BIT_GET_KEYBOARD_STATE,
    HOOK_BIT_GET_KEY_STATE, HOOK_BIT_GET_MESSAGE_POS, HOOK_BIT_GET_RAW_INPUT_DATA,
    HOOK_BIT_SET_CURSOR_POS, HOOK_BIT_SET_WINDOWS_HOOK_EX, HOOK_BIT_UNHOOK_WINDOWS_HOOK_EX,
    HOOK_BIT_WINDOW_FROM_POINT, HOOK_BIT_WNDPROC_SUBCLASS, HOOK_STATUS_ERROR, HOOK_STATUS_INIT,
    HOOK_STATUS_READY, HOOK_STATUS_UNLOADED, LL_EVENT_RING_LEN, LL_KIND_KEYBOARD, LL_KIND_MOUSE,
    MOUSE_MOVE_ABSOLUTE, MOUSE_MOVE_RELATIVE, RAW_KEY_RING_LEN, RAW_MOUSE_RING_LEN, RI_KEY_BREAK,
    RI_KEY_E0, RI_KEY_MAKE, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SHARED_BG_MAGIC, SHARED_BG_VERSION,
    SYNTHETIC_HRAWINPUT_MOUSE_TAG, SYNTHETIC_HRAWINPUT_TAG, WM_KEYDOWN_MSG, WM_KEYUP_MSG,
    WM_OPENDIVE_LL_DISPATCH,
};
