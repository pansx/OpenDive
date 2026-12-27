//! MinHook inline detours for focus spoofing, cursor lock, and virtual key/mouse queries.

use std::ffi::{c_void, CStr};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use minhook::MinHook;
use opendive_bg_ipc::{
    decode_synthetic_raw_input, decode_synthetic_raw_mouse, SharedBgState, FLAG_BLOCK_PHYS_MOUSE,
    FLAG_FAKE_ACTIVE, FLAG_LOCK_CURSOR, FLAG_LOCK_KEYS, HOOK_BIT_CLIP_CURSOR,
    HOOK_BIT_GET_ACTIVE_WINDOW, HOOK_BIT_GET_ASYNC_KEY_STATE, HOOK_BIT_GET_CLIP_CURSOR,
    HOOK_BIT_GET_CURSOR_POS, HOOK_BIT_GET_FOCUS, HOOK_BIT_GET_FOREGROUND_WINDOW,
    HOOK_BIT_GET_KEYBOARD_STATE, HOOK_BIT_GET_KEY_STATE, HOOK_BIT_GET_MESSAGE_POS,
    HOOK_BIT_GET_RAW_INPUT_DATA, HOOK_BIT_SET_CURSOR_POS, HOOK_BIT_SET_WINDOWS_HOOK_EX,
    HOOK_BIT_UNHOOK_WINDOWS_HOOK_EX, HOOK_BIT_WINDOW_FROM_POINT, LL_KIND_KEYBOARD, LL_KIND_MOUSE,
};
use windows_sys::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CAPITAL, VK_NUMLOCK, VK_SCROLL};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetClientRect, IsWindow, HHOOK,
};

use crate::{active_state_for, InFlightGuard};

type FnGetForegroundWindow = unsafe extern "system" fn() -> HWND;
type FnGetActiveWindow = unsafe extern "system" fn() -> HWND;
type FnGetFocus = unsafe extern "system" fn() -> HWND;
type FnGetCursorPos = unsafe extern "system" fn(*mut POINT) -> BOOL;
type FnSetCursorPos = unsafe extern "system" fn(i32, i32) -> BOOL;
type FnClipCursor = unsafe extern "system" fn(*const RECT) -> BOOL;
type FnGetClipCursor = unsafe extern "system" fn(*mut RECT) -> BOOL;
type FnGetMessagePos = unsafe extern "system" fn() -> u32;
type FnGetAsyncKeyState = unsafe extern "system" fn(i32) -> i16;
type FnGetKeyState = unsafe extern "system" fn(i32) -> i16;
type FnGetKeyboardState = unsafe extern "system" fn(*mut u8) -> BOOL;
type FnGetRawInputData = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut u32, u32) -> u32;
type FnWindowFromPoint = unsafe extern "system" fn(POINT) -> HWND;
type FnHookProc = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;
type FnSetWindowsHookExW = unsafe extern "system" fn(i32, *mut c_void, HINSTANCE, u32) -> HHOOK;
type FnUnhookWindowsHookEx = unsafe extern "system" fn(HHOOK) -> BOOL;

const RID_INPUT: u32 = 0x1000_0003;
const RID_HEADER: u32 = 0x1000_0005;
const RIM_TYPEMOUSE: u32 = 0;
const RIM_TYPEKEYBOARD: u32 = 1;
const RAWINPUT_HEADER_SIZE_X64: u32 = 24;
const RAWINPUT_KEYBOARD_SIZE_X64: u32 = 40;
const RAWINPUT_MOUSE_SIZE_X64: u32 = 48;

const WH_KEYBOARD_LL: i32 = 13;
const WH_MOUSE_LL: i32 = 14;
const HC_ACTION: i32 = 0;
const MAX_CAPTURED_LL_HOOKS: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputHeaderAbi {
    dw_type: u32,
    dw_size: u32,
    h_device: usize,
    w_param: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawKeyboardAbi {
    make_code: u16,
    flags: u16,
    reserved: u16,
    vkey: u16,
    message: u32,
    extra_information: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputKeyboardAbi {
    header: RawInputHeaderAbi,
    keyboard: RawKeyboardAbi,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawMouseAbi {
    us_flags: u16,
    _pad: u16,
    us_button_flags: u16,
    us_button_data: u16,
    ul_raw_buttons: u32,
    last_x: i32,
    last_y: i32,
    ul_extra_information: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputMouseAbi {
    header: RawInputHeaderAbi,
    mouse: RawMouseAbi,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MsLlHookStructAbi {
    pt: POINT,
    mouse_data: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KbdLlHookStructAbi {
    vk_code: u32,
    scan_code: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

struct CapturedLlHookSlot {
    hhook: AtomicPtr<c_void>,
    id_hook: AtomicI32,
    orig_proc: AtomicPtr<c_void>,
    hmod: AtomicPtr<c_void>,
}

impl CapturedLlHookSlot {
    const fn empty() -> Self {
        Self {
            hhook: AtomicPtr::new(null_mut()),
            id_hook: AtomicI32::new(0),
            orig_proc: AtomicPtr::new(null_mut()),
            hmod: AtomicPtr::new(null_mut()),
        }
    }
}

static CAPTURED_LL_HOOKS: [CapturedLlHookSlot; MAX_CAPTURED_LL_HOOKS] = [
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
    CapturedLlHookSlot::empty(),
];

static ORIG_GET_FOREGROUND_WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_ACTIVE_WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_FOCUS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_CURSOR_POS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_SET_CURSOR_POS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_CLIP_CURSOR: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_CLIP_CURSOR: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_MESSAGE_POS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_ASYNC_KEY_STATE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_KEY_STATE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_KEYBOARD_STATE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_GET_RAW_INPUT_DATA: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_WINDOW_FROM_POINT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_SET_WINDOWS_HOOK_EX_W: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_UNHOOK_WINDOWS_HOOK_EX: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// Tracks all installed MinHook target addresses for clean teardown.
pub(crate) struct InstalledHooks {
    targets: Vec<*mut c_void>,
}

impl InstalledHooks {
    pub(crate) fn uninstall(self) {
        // Before unloading the DLL, safely unhook any low-level proxy hooks we installed so the
        // OS never invokes a dangling callback into unmapped DLL pages.
        let orig_unhook = ORIG_UNHOOK_WINDOWS_HOOK_EX.load(Ordering::Acquire);
        for slot in &CAPTURED_LL_HOOKS {
            let hh = slot.hhook.swap(null_mut(), Ordering::AcqRel);
            slot.orig_proc.store(null_mut(), Ordering::Release);
            slot.id_hook.store(0, Ordering::Release);
            slot.hmod.store(null_mut(), Ordering::Release);
            if !hh.is_null() && !orig_unhook.is_null() {
                unsafe {
                    let f: FnUnhookWindowsHookEx = std::mem::transmute(orig_unhook);
                    let _ = f(hh as HHOOK);
                }
            }
        }
        if self.targets.is_empty() {
            return;
        }
        unsafe {
            let _ = MinHook::disable_all_hooks();
            for target in &self.targets {
                let _ = MinHook::remove_hook(*target);
            }
        }
        MinHook::uninitialize();
    }
}

/// Installs and enables all user32.dll background hooks.
///
/// Returns `(InstalledHooks, active_hooks_mask)`.
pub(crate) fn install_all() -> (InstalledHooks, u32) {
    let user32_w: Vec<u16> = "user32.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let h_user32 = unsafe { GetModuleHandleW(user32_w.as_ptr()) };
    if h_user32.is_null() {
        return (InstalledHooks { targets: Vec::new() }, 0);
    }

    let specs: &[(&CStr, *mut c_void, &AtomicPtr<c_void>, u32)] = &[
        (
            c"GetForegroundWindow",
            detour_get_foreground_window as *const () as *mut c_void,
            &ORIG_GET_FOREGROUND_WINDOW,
            HOOK_BIT_GET_FOREGROUND_WINDOW,
        ),
        (
            c"GetActiveWindow",
            detour_get_active_window as *const () as *mut c_void,
            &ORIG_GET_ACTIVE_WINDOW,
            HOOK_BIT_GET_ACTIVE_WINDOW,
        ),
        (
            c"GetFocus",
            detour_get_focus as *const () as *mut c_void,
            &ORIG_GET_FOCUS,
            HOOK_BIT_GET_FOCUS,
        ),
        (
            c"GetCursorPos",
            detour_get_cursor_pos as *const () as *mut c_void,
            &ORIG_GET_CURSOR_POS,
            HOOK_BIT_GET_CURSOR_POS,
        ),
        (
            c"SetCursorPos",
            detour_set_cursor_pos as *const () as *mut c_void,
            &ORIG_SET_CURSOR_POS,
            HOOK_BIT_SET_CURSOR_POS,
        ),
        (
            c"ClipCursor",
            detour_clip_cursor as *const () as *mut c_void,
            &ORIG_CLIP_CURSOR,
            HOOK_BIT_CLIP_CURSOR,
        ),
        (
            c"GetClipCursor",
            detour_get_clip_cursor as *const () as *mut c_void,
            &ORIG_GET_CLIP_CURSOR,
            HOOK_BIT_GET_CLIP_CURSOR,
        ),
        (
            c"GetMessagePos",
            detour_get_message_pos as *const () as *mut c_void,
            &ORIG_GET_MESSAGE_POS,
            HOOK_BIT_GET_MESSAGE_POS,
        ),
        (
            c"GetAsyncKeyState",
            detour_get_async_key_state as *const () as *mut c_void,
            &ORIG_GET_ASYNC_KEY_STATE,
            HOOK_BIT_GET_ASYNC_KEY_STATE,
        ),
        (
            c"GetKeyState",
            detour_get_key_state as *const () as *mut c_void,
            &ORIG_GET_KEY_STATE,
            HOOK_BIT_GET_KEY_STATE,
        ),
        (
            c"GetKeyboardState",
            detour_get_keyboard_state as *const () as *mut c_void,
            &ORIG_GET_KEYBOARD_STATE,
            HOOK_BIT_GET_KEYBOARD_STATE,
        ),
        (
            c"GetRawInputData",
            detour_get_raw_input_data as *const () as *mut c_void,
            &ORIG_GET_RAW_INPUT_DATA,
            HOOK_BIT_GET_RAW_INPUT_DATA,
        ),
        (
            c"WindowFromPoint",
            detour_window_from_point as *const () as *mut c_void,
            &ORIG_WINDOW_FROM_POINT,
            HOOK_BIT_WINDOW_FROM_POINT,
        ),
        (
            c"SetWindowsHookExW",
            detour_set_windows_hook_ex_w as *const () as *mut c_void,
            &ORIG_SET_WINDOWS_HOOK_EX_W,
            HOOK_BIT_SET_WINDOWS_HOOK_EX,
        ),
        (
            c"UnhookWindowsHookEx",
            detour_unhook_windows_hook_ex as *const () as *mut c_void,
            &ORIG_UNHOOK_WINDOWS_HOOK_EX,
            HOOK_BIT_UNHOOK_WINDOWS_HOOK_EX,
        ),
    ];

    let mut targets = Vec::with_capacity(specs.len());
    let mut mask = 0u32;

    for &(proc_name, detour, orig_slot, bit) in specs {
        let proc = unsafe { GetProcAddress(h_user32, proc_name.as_ptr() as *const u8) };
        let Some(func_ptr) = proc else {
            continue;
        };
        let target = func_ptr as *mut c_void;
        match unsafe { MinHook::create_hook(target, detour) } {
            Ok(trampoline) => {
                orig_slot.store(trampoline, Ordering::Release);
                targets.push(target);
                mask |= bit;
            }
            Err(_) => {
                // Skip individual hook failures gracefully; active_hooks_mask reflects reality.
            }
        }
    }

    if targets.is_empty() {
        return (InstalledHooks { targets }, 0);
    }

    if unsafe { MinHook::enable_all_hooks() }.is_err() {
        let installed = InstalledHooks { targets };
        installed.uninstall();
        return (InstalledHooks { targets: Vec::new() }, 0);
    }

    (InstalledHooks { targets }, mask)
}

#[inline]
fn virtual_screen_point(state: &SharedBgState) -> Option<POINT> {
    let hwnd = state.bound_hwnd.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return None;
    }
    let (vx, vy) = state.cursor();
    let mut pt = POINT { x: vx, y: vy };
    if unsafe { ClientToScreen(hwnd, &mut pt) } != 0 {
        Some(pt)
    } else {
        None
    }
}

/// Packs signed screen `(x, y)` into the Win32 `DWORD` format returned by `GetMessagePos()`.
#[inline]
pub(crate) fn pack_point_to_dword(x: i32, y: i32) -> u32 {
    let lx = (x as i16 as u16) as u32;
    let ly = (y as i16 as u16) as u32;
    lx | (ly << 16)
}

/// Computes the spoofed `GetAsyncKeyState` return value for a virtual key.
#[inline]
pub(crate) fn virtual_async_key_state(state: &SharedBgState, v_key: i32) -> i16 {
    if (0..256).contains(&v_key) && state.is_vk_down(v_key as u16) {
        0x8001u16 as i16
    } else {
        0
    }
}

/// Computes the spoofed `GetKeyState` return value for a virtual key, optionally preserving
/// the low toggle bit for lock keys (`VK_CAPITAL`, `VK_NUMLOCK`, `VK_SCROLL`).
#[inline]
pub(crate) fn virtual_key_state(state: &SharedBgState, v_key: i32, orig_toggle_bit: u16) -> i16 {
    if !(0..256).contains(&v_key) {
        return 0;
    }
    let down_bit: u16 = if state.is_vk_down(v_key as u16) {
        0x8000
    } else {
        0
    };
    let toggle_bit = if is_toggle_vk(v_key as u16) {
        orig_toggle_bit & 0x0001
    } else {
        0
    };
    (down_bit | toggle_bit) as i16
}

#[inline]
fn is_toggle_vk(vk: u16) -> bool {
    vk == VK_CAPITAL || vk == VK_NUMLOCK || vk == VK_SCROLL
}

// ============================================================================
// Focus spoofing detours (FLAG_FAKE_ACTIVE)
// ============================================================================

unsafe extern "system" fn detour_get_foreground_window() -> HWND {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_FAKE_ACTIVE) {
        let hwnd = state.bound_hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            return hwnd;
        }
    }
    let orig = ORIG_GET_FOREGROUND_WINDOW.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetForegroundWindow = std::mem::transmute(orig);
        f()
    } else {
        null_mut()
    }
}

unsafe extern "system" fn detour_get_active_window() -> HWND {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_FAKE_ACTIVE) {
        let hwnd = state.bound_hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            return hwnd;
        }
    }
    let orig = ORIG_GET_ACTIVE_WINDOW.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetActiveWindow = std::mem::transmute(orig);
        f()
    } else {
        null_mut()
    }
}

unsafe extern "system" fn detour_get_focus() -> HWND {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_FAKE_ACTIVE) {
        let ch = state.focused_child() as HWND;
        if !ch.is_null() && IsWindow(ch) != 0 {
            return ch;
        }
        let hwnd = state.bound_hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            return hwnd;
        }
    }
    let orig = ORIG_GET_FOCUS.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetFocus = std::mem::transmute(orig);
        f()
    } else {
        null_mut()
    }
}

// ============================================================================
// Cursor position & clip lock detours (FLAG_LOCK_CURSOR)
// ============================================================================

unsafe extern "system" fn detour_get_cursor_pos(lp_point: *mut POINT) -> BOOL {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_CURSOR) {
        if lp_point.is_null() {
            return 0;
        }
        if let Some(pt) = virtual_screen_point(state) {
            *lp_point = pt;
            return 1;
        }
    }
    let orig = ORIG_GET_CURSOR_POS.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetCursorPos = std::mem::transmute(orig);
        f(lp_point)
    } else {
        0
    }
}

unsafe extern "system" fn detour_set_cursor_pos(x: i32, y: i32) -> BOOL {
    let _guard = InFlightGuard::enter();
    if active_state_for(FLAG_LOCK_CURSOR).is_some() {
        return 1;
    }
    let orig = ORIG_SET_CURSOR_POS.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnSetCursorPos = std::mem::transmute(orig);
        f(x, y)
    } else {
        0
    }
}

unsafe extern "system" fn detour_clip_cursor(lp_rect: *const RECT) -> BOOL {
    let _guard = InFlightGuard::enter();
    if active_state_for(FLAG_LOCK_CURSOR).is_some() {
        return 1;
    }
    let orig = ORIG_CLIP_CURSOR.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnClipCursor = std::mem::transmute(orig);
        f(lp_rect)
    } else {
        0
    }
}

unsafe extern "system" fn detour_get_clip_cursor(lp_rect: *mut RECT) -> BOOL {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_CURSOR) {
        if lp_rect.is_null() {
            return 0;
        }
        let hwnd = state.bound_hwnd.load(Ordering::Acquire) as HWND;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if !hwnd.is_null() && GetClientRect(hwnd, &mut rc) != 0 {
            let mut tl = POINT {
                x: rc.left,
                y: rc.top,
            };
            let mut br = POINT {
                x: rc.right,
                y: rc.bottom,
            };
            if ClientToScreen(hwnd, &mut tl) != 0 && ClientToScreen(hwnd, &mut br) != 0 {
                *lp_rect = RECT {
                    left: tl.x,
                    top: tl.y,
                    right: br.x,
                    bottom: br.y,
                };
                return 1;
            }
        }
    }
    let orig = ORIG_GET_CLIP_CURSOR.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetClipCursor = std::mem::transmute(orig);
        f(lp_rect)
    } else {
        0
    }
}

unsafe extern "system" fn detour_get_message_pos() -> u32 {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_CURSOR) {
        if let Some(pt) = virtual_screen_point(state) {
            return pack_point_to_dword(pt.x, pt.y);
        }
    }
    let orig = ORIG_GET_MESSAGE_POS.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetMessagePos = std::mem::transmute(orig);
        f()
    } else {
        0
    }
}

// ============================================================================
// Key & mouse state query detours (FLAG_LOCK_KEYS)
// ============================================================================

unsafe extern "system" fn detour_get_async_key_state(v_key: i32) -> i16 {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_KEYS) {
        return virtual_async_key_state(state, v_key);
    }
    let orig = ORIG_GET_ASYNC_KEY_STATE.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetAsyncKeyState = std::mem::transmute(orig);
        f(v_key)
    } else {
        0
    }
}

unsafe extern "system" fn detour_get_key_state(v_key: i32) -> i16 {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_KEYS) {
        let orig_toggle = if (0..256).contains(&v_key) && is_toggle_vk(v_key as u16) {
            let orig = ORIG_GET_KEY_STATE.load(Ordering::Acquire);
            if !orig.is_null() {
                let f: FnGetKeyState = std::mem::transmute(orig);
                (f(v_key) as u16) & 0x0001
            } else {
                0
            }
        } else {
            0
        };
        return virtual_key_state(state, v_key, orig_toggle);
    }
    let orig = ORIG_GET_KEY_STATE.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetKeyState = std::mem::transmute(orig);
        f(v_key)
    } else {
        0
    }
}

unsafe extern "system" fn detour_get_keyboard_state(lp_key_state: *mut u8) -> BOOL {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_KEYS) {
        if lp_key_state.is_null() {
            return 0;
        }
        std::ptr::write_bytes(lp_key_state, 0, 256);
        for vk in 0u16..256 {
            if state.is_vk_down(vk) {
                *lp_key_state.add(vk as usize) = 0x80;
            }
        }
        return 1;
    }
    let orig = ORIG_GET_KEYBOARD_STATE.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetKeyboardState = std::mem::transmute(orig);
        f(lp_key_state)
    } else {
        0
    }
}

unsafe extern "system" fn detour_get_raw_input_data(
    h_raw_input: *mut c_void,
    ui_command: u32,
    p_data: *mut c_void,
    pcb_size: *mut u32,
    cb_size_header: u32,
) -> u32 {
    let _guard = InFlightGuard::enter();
    if let Some(slot_idx) = decode_synthetic_raw_input(h_raw_input as isize) {
        if let Some(state) = active_state_for(FLAG_LOCK_KEYS) {
            if pcb_size.is_null() || cb_size_header != RAWINPUT_HEADER_SIZE_X64 {
                return u32::MAX;
            }
            let Some((vkey, make_code, flags, message)) = state.read_raw_key(slot_idx) else {
                return u32::MAX;
            };
            let needed = match ui_command {
                RID_HEADER => RAWINPUT_HEADER_SIZE_X64,
                RID_INPUT => RAWINPUT_KEYBOARD_SIZE_X64,
                _ => return u32::MAX,
            };
            if p_data.is_null() {
                *pcb_size = needed;
                return 0;
            }
            let cap = *pcb_size;
            if cap < needed {
                *pcb_size = needed;
                return u32::MAX;
            }
            let header = RawInputHeaderAbi {
                dw_type: RIM_TYPEKEYBOARD,
                dw_size: RAWINPUT_KEYBOARD_SIZE_X64,
                h_device: 0x0001_0001usize,
                w_param: 0, // RIM_INPUT
            };
            if ui_command == RID_HEADER {
                std::ptr::write_unaligned(p_data as *mut RawInputHeaderAbi, header);
                *pcb_size = RAWINPUT_HEADER_SIZE_X64;
                return RAWINPUT_HEADER_SIZE_X64;
            }
            let packet = RawInputKeyboardAbi {
                header,
                keyboard: RawKeyboardAbi {
                    make_code,
                    flags,
                    reserved: 0,
                    vkey,
                    message,
                    extra_information: 0,
                },
            };
            std::ptr::write_unaligned(p_data as *mut RawInputKeyboardAbi, packet);
            if cap > RAWINPUT_KEYBOARD_SIZE_X64 {
                let extra = (cap - RAWINPUT_KEYBOARD_SIZE_X64).min(16) as usize;
                std::ptr::write_bytes((p_data as *mut u8).add(RAWINPUT_KEYBOARD_SIZE_X64 as usize), 0, extra);
            }
            *pcb_size = RAWINPUT_KEYBOARD_SIZE_X64;
            return RAWINPUT_KEYBOARD_SIZE_X64;
        }
        return u32::MAX;
    }

    if let Some(slot_idx) = decode_synthetic_raw_mouse(h_raw_input as isize) {
        if let Some(state) = active_state_for(FLAG_LOCK_CURSOR) {
            if pcb_size.is_null() || cb_size_header != RAWINPUT_HEADER_SIZE_X64 {
                return u32::MAX;
            }
            let Some((us_flags, us_button_flags, us_button_data, last_x, last_y)) =
                state.read_raw_mouse(slot_idx)
            else {
                return u32::MAX;
            };
            let needed = match ui_command {
                RID_HEADER => RAWINPUT_HEADER_SIZE_X64,
                RID_INPUT => RAWINPUT_MOUSE_SIZE_X64,
                _ => return u32::MAX,
            };
            if p_data.is_null() {
                *pcb_size = needed;
                return 0;
            }
            let cap = *pcb_size;
            if cap < needed {
                *pcb_size = needed;
                return u32::MAX;
            }
            let header = RawInputHeaderAbi {
                dw_type: RIM_TYPEMOUSE,
                dw_size: RAWINPUT_MOUSE_SIZE_X64,
                h_device: 0x0001_0002usize,
                w_param: 0, // RIM_INPUT
            };
            if ui_command == RID_HEADER {
                std::ptr::write_unaligned(p_data as *mut RawInputHeaderAbi, header);
                *pcb_size = RAWINPUT_HEADER_SIZE_X64;
                return RAWINPUT_HEADER_SIZE_X64;
            }
            let packet = RawInputMouseAbi {
                header,
                mouse: RawMouseAbi {
                    us_flags,
                    _pad: 0,
                    us_button_flags,
                    us_button_data,
                    ul_raw_buttons: 0,
                    last_x,
                    last_y,
                    ul_extra_information: 0,
                },
            };
            std::ptr::write_unaligned(p_data as *mut RawInputMouseAbi, packet);
            *pcb_size = RAWINPUT_MOUSE_SIZE_X64;
            return RAWINPUT_MOUSE_SIZE_X64;
        }
        return u32::MAX;
    }

    let orig = ORIG_GET_RAW_INPUT_DATA.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnGetRawInputData = std::mem::transmute(orig);
        f(h_raw_input, ui_command, p_data, pcb_size, cb_size_header)
    } else {
        u32::MAX
    }
}

// ============================================================================
// WindowFromPoint spoof (defeats background occlusion checks in Qt5 / remote viewers)
// ============================================================================

unsafe extern "system" fn detour_window_from_point(pt: POINT) -> HWND {
    let _guard = InFlightGuard::enter();
    if let Some(state) = active_state_for(FLAG_LOCK_CURSOR) {
        let bound = state.bound_hwnd.load(Ordering::Acquire) as HWND;
        if !bound.is_null() && IsWindow(bound) != 0 {
            let mut client_pt = pt;
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if ScreenToClient(bound, &mut client_pt) != 0
                && GetClientRect(bound, &mut rc) != 0
                && client_pt.x >= rc.left
                && client_pt.x < rc.right
                && client_pt.y >= rc.top
                && client_pt.y < rc.bottom
            {
                let ch = state.focused_child() as HWND;
                if !ch.is_null() && IsWindow(ch) != 0 {
                    return ch;
                }
                return bound;
            }
        }
    }
    let orig = ORIG_WINDOW_FROM_POINT.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnWindowFromPoint = std::mem::transmute(orig);
        f(pt)
    } else {
        null_mut()
    }
}

// ============================================================================
// Low-level Windows Hook (WH_MOUSE_LL / WH_KEYBOARD_LL) interception & synthetic dispatch
// ============================================================================

unsafe extern "system" fn ll_mouse_proxy(n_code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _guard = InFlightGuard::enter();
    // While actively locked, isolate physical mouse events from reaching the background target.
    if active_state_for(FLAG_BLOCK_PHYS_MOUSE).is_some() {
        return CallNextHookEx(null_mut(), n_code, wparam, lparam);
    }
    let mut called = false;
    let mut last_res: LRESULT = 0;
    for slot in &CAPTURED_LL_HOOKS {
        if slot.id_hook.load(Ordering::Acquire) == WH_MOUSE_LL {
            let proc = slot.orig_proc.load(Ordering::Acquire);
            if !proc.is_null() {
                called = true;
                let f: FnHookProc = std::mem::transmute(proc);
                last_res = f(n_code, wparam, lparam);
                if last_res != 0 {
                    return last_res;
                }
            }
        }
    }
    if called {
        last_res
    } else {
        CallNextHookEx(null_mut(), n_code, wparam, lparam)
    }
}

unsafe extern "system" fn ll_keyboard_proxy(n_code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _guard = InFlightGuard::enter();
    if active_state_for(FLAG_LOCK_KEYS).is_some() {
        return CallNextHookEx(null_mut(), n_code, wparam, lparam);
    }
    let mut called = false;
    let mut last_res: LRESULT = 0;
    for slot in &CAPTURED_LL_HOOKS {
        if slot.id_hook.load(Ordering::Acquire) == WH_KEYBOARD_LL {
            let proc = slot.orig_proc.load(Ordering::Acquire);
            if !proc.is_null() {
                called = true;
                let f: FnHookProc = std::mem::transmute(proc);
                last_res = f(n_code, wparam, lparam);
                if last_res != 0 {
                    return last_res;
                }
            }
        }
    }
    if called {
        last_res
    } else {
        CallNextHookEx(null_mut(), n_code, wparam, lparam)
    }
}

unsafe extern "system" fn detour_set_windows_hook_ex_w(
    id_hook: i32,
    lpfn: *mut c_void,
    hmod: HINSTANCE,
    dw_thread_id: u32,
) -> HHOOK {
    let _guard = InFlightGuard::enter();
    let orig = ORIG_SET_WINDOWS_HOOK_EX_W.load(Ordering::Acquire);
    if orig.is_null() {
        return null_mut();
    }
    let f: FnSetWindowsHookExW = std::mem::transmute(orig);

    if (id_hook == WH_MOUSE_LL || id_hook == WH_KEYBOARD_LL) && !lpfn.is_null() {
        let proxy = if id_hook == WH_MOUSE_LL {
            ll_mouse_proxy as *const () as *mut c_void
        } else {
            ll_keyboard_proxy as *const () as *mut c_void
        };
        let hh = f(id_hook, proxy, hmod, dw_thread_id);
        if !hh.is_null() {
            for slot in &CAPTURED_LL_HOOKS {
                if slot
                    .hhook
                    .compare_exchange(null_mut(), hh as *mut c_void, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    slot.orig_proc.store(lpfn, Ordering::Release);
                    slot.hmod.store(hmod as *mut c_void, Ordering::Release);
                    slot.id_hook.store(id_hook, Ordering::Release);
                    break;
                }
            }
        }
        return hh;
    }

    f(id_hook, lpfn, hmod, dw_thread_id)
}

unsafe extern "system" fn detour_unhook_windows_hook_ex(hhk: HHOOK) -> BOOL {
    let _guard = InFlightGuard::enter();
    if !hhk.is_null() {
        for slot in &CAPTURED_LL_HOOKS {
            if slot
                .hhook
                .compare_exchange(hhk as *mut c_void, null_mut(), Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                slot.orig_proc.store(null_mut(), Ordering::Release);
                slot.id_hook.store(0, Ordering::Release);
                slot.hmod.store(null_mut(), Ordering::Release);
                break;
            }
        }
    }
    let orig = ORIG_UNHOOK_WINDOWS_HOOK_EX.load(Ordering::Acquire);
    if !orig.is_null() {
        let f: FnUnhookWindowsHookEx = std::mem::transmute(orig);
        f(hhk)
    } else {
        0
    }
}

/// Invoked on the target window's UI thread when `WM_OPENDIVE_LL_DISPATCH` arrives.
/// Replays synthetic mouse/keyboard events into any captured `WH_MOUSE_LL` / `WH_KEYBOARD_LL`
/// callbacks registered by the target process.
pub(crate) unsafe fn dispatch_ll_event(state: &SharedBgState, slot_idx: usize) {
    let Some((kind, wparam, x, y, mouse_data, vk, scan_code, flags)) =
        state.read_ll_event(slot_idx)
    else {
        return;
    };
    if kind == LL_KIND_MOUSE {
        let mut info = MsLlHookStructAbi {
            pt: POINT { x, y },
            mouse_data,
            flags,
            time: 0,
            extra_info: 0,
        };
        let lp = (&mut info as *mut MsLlHookStructAbi) as LPARAM;
        for slot in &CAPTURED_LL_HOOKS {
            if slot.id_hook.load(Ordering::Acquire) == WH_MOUSE_LL {
                let proc = slot.orig_proc.load(Ordering::Acquire);
                if !proc.is_null() {
                    let f: FnHookProc = std::mem::transmute(proc);
                    let _ = f(HC_ACTION, wparam as WPARAM, lp);
                }
            }
        }
    } else if kind == LL_KIND_KEYBOARD {
        let mut info = KbdLlHookStructAbi {
            vk_code: vk,
            scan_code,
            flags,
            time: 0,
            extra_info: 0,
        };
        let lp = (&mut info as *mut KbdLlHookStructAbi) as LPARAM;
        for slot in &CAPTURED_LL_HOOKS {
            if slot.id_hook.load(Ordering::Acquire) == WH_KEYBOARD_LL {
                let proc = slot.orig_proc.load(Ordering::Acquire);
                if !proc.is_null() {
                    let f: FnHookProc = std::mem::transmute(proc);
                    let _ = f(HC_ACTION, wparam as WPARAM, lp);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendive_bg_ipc::{SharedMapping, BTN_LEFT, FLAG_ACTIVE, FLAG_LOCK_KEYS};

    #[test]
    fn raw_input_abi_sizes_match_win32_x64() {
        assert_eq!(std::mem::size_of::<RawInputHeaderAbi>(), RAWINPUT_HEADER_SIZE_X64 as usize);
        assert_eq!(std::mem::size_of::<RawInputKeyboardAbi>(), RAWINPUT_KEYBOARD_SIZE_X64 as usize);
        assert_eq!(std::mem::size_of::<RawMouseAbi>(), 24);
        assert_eq!(std::mem::size_of::<RawInputMouseAbi>(), RAWINPUT_MOUSE_SIZE_X64 as usize);
        assert_eq!(std::mem::size_of::<MsLlHookStructAbi>(), 32);
        assert_eq!(std::mem::size_of::<KbdLlHookStructAbi>(), 24);
    }

    #[test]
    fn pack_point_preserves_signed_coordinates() {
        let packed = pack_point_to_dword(640, 360);
        assert_eq!((packed & 0xFFFF) as u16 as i16, 640);
        assert_eq!(((packed >> 16) & 0xFFFF) as u16 as i16, 360);

        let neg = pack_point_to_dword(-120, -45);
        assert_eq!((neg & 0xFFFF) as u16 as i16, -120);
        assert_eq!(((neg >> 16) & 0xFFFF) as u16 as i16, -45);
    }

    #[test]
    fn virtual_key_query_helpers() {
        let name = format!("Local\\OpenDiveHookTest_Keys_{}", std::process::id());
        let mut mapping = SharedMapping::create_named(&name).expect("create_named");
        mapping
            .state_mut()
            .init(1, 1, 1280, 720, FLAG_ACTIVE | FLAG_LOCK_KEYS);
        let state = mapping.state();

        state.set_mouse_btn(BTN_LEFT, true);
        state.set_key(0x57, true); // 'W'

        assert_eq!(virtual_async_key_state(state, 0x01), 0x8001u16 as i16);
        assert_eq!(virtual_async_key_state(state, 0x02), 0);
        assert_eq!(virtual_async_key_state(state, 0x57), 0x8001u16 as i16);
        assert_eq!(virtual_async_key_state(state, -1), 0);
        assert_eq!(virtual_async_key_state(state, 300), 0);

        assert_eq!(virtual_key_state(state, 0x57, 1), 0x8000u16 as i16);
        assert_eq!(virtual_key_state(state, 0x41, 1), 0);
        // CapsLock preserves low toggle bit when passed in.
        assert_eq!(virtual_key_state(state, VK_CAPITAL as i32, 1), 1);
        state.set_key(VK_CAPITAL, true);
        assert_eq!(
            virtual_key_state(state, VK_CAPITAL as i32, 1),
            0x8001u16 as i16
        );
    }
}
