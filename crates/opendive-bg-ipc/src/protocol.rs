//! Lock-free shared-memory protocol between OpenDive host and `opendive_hook.dll`.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

/// Magic value `"ODBG"` (`0x4F44_4247`) stored at the start of [`SharedBgState`].
pub const SHARED_BG_MAGIC: u32 = 0x4F44_4247;

/// Protocol version number.
pub const SHARED_BG_VERSION: u32 = 2;

/// Master activation bit; hooks only spoof/filter while this bit is set.
pub const FLAG_ACTIVE: u32 = 1 << 0;
/// Spoof foreground/active/focus queries and swallow deactivation messages.
pub const FLAG_FAKE_ACTIVE: u32 = 1 << 1;
/// Hook `GetCursorPos`/`SetCursorPos`/`ClipCursor`/`GetClipCursor`/`GetMessagePos`.
pub const FLAG_LOCK_CURSOR: u32 = 1 << 2;
/// Hook `GetAsyncKeyState`/`GetKeyState`/`GetKeyboardState`.
pub const FLAG_LOCK_KEYS: u32 = 1 << 3;
/// Filter physical `WM_MOUSEMOVE`/`WM_NCMOUSEMOVE` messages in subclassed `WndProc`.
pub const FLAG_BLOCK_PHYS_MOUSE: u32 = 1 << 4;
/// Signals the injected DLL to restore all hooks and exit cleanly.
pub const FLAG_UNBIND_REQUESTED: u32 = 1 << 5;

/// Default feature flags (all background hook features enabled).
pub const FLAGS_DEFAULT_ALL: u32 =
    FLAG_FAKE_ACTIVE | FLAG_LOCK_CURSOR | FLAG_LOCK_KEYS | FLAG_BLOCK_PHYS_MOUSE;

/// Virtual mouse button bitmask flags stored in [`SharedBgState::mouse_buttons`].
pub const BTN_LEFT: u32 = 1 << 0;
pub const BTN_RIGHT: u32 = 1 << 1;
pub const BTN_MIDDLE: u32 = 1 << 2;

/// Hook lifecycle states stored in [`SharedBgState::hook_status`].
pub const HOOK_STATUS_INIT: u32 = 0;
pub const HOOK_STATUS_READY: u32 = 1;
pub const HOOK_STATUS_UNLOADED: u32 = 2;
pub const HOOK_STATUS_ERROR: u32 = 0x8000_0001;

/// Bitmask constants reported by `opendive_hook.dll` in [`SharedBgState::active_hooks_mask`].
pub const HOOK_BIT_GET_FOREGROUND_WINDOW: u32 = 1 << 0;
pub const HOOK_BIT_GET_ACTIVE_WINDOW: u32 = 1 << 1;
pub const HOOK_BIT_GET_FOCUS: u32 = 1 << 2;
pub const HOOK_BIT_GET_CURSOR_POS: u32 = 1 << 3;
pub const HOOK_BIT_SET_CURSOR_POS: u32 = 1 << 4;
pub const HOOK_BIT_CLIP_CURSOR: u32 = 1 << 5;
pub const HOOK_BIT_GET_CLIP_CURSOR: u32 = 1 << 6;
pub const HOOK_BIT_GET_MESSAGE_POS: u32 = 1 << 7;
pub const HOOK_BIT_GET_ASYNC_KEY_STATE: u32 = 1 << 8;
pub const HOOK_BIT_GET_KEY_STATE: u32 = 1 << 9;
pub const HOOK_BIT_GET_KEYBOARD_STATE: u32 = 1 << 10;
pub const HOOK_BIT_WNDPROC_SUBCLASS: u32 = 1 << 11;
pub const HOOK_BIT_GET_RAW_INPUT_DATA: u32 = 1 << 12;
pub const HOOK_BIT_WINDOW_FROM_POINT: u32 = 1 << 13;
pub const HOOK_BIT_SET_WINDOWS_HOOK_EX: u32 = 1 << 14;
pub const HOOK_BIT_UNHOOK_WINDOWS_HOOK_EX: u32 = 1 << 15;

/// High-32-bit sentinel tag (`"ODRI"`) embedded into synthetic `WM_INPUT` keyboard `HRAWINPUT` (`LPARAM`)
/// handles posted by the OpenDive host and decoded by `opendive_hook.dll`'s `GetRawInputData` detour.
pub const SYNTHETIC_HRAWINPUT_TAG: u64 = 0x4F44_5249_0000_0000;

/// High-32-bit sentinel tag (`"ODRM"`) embedded into synthetic `WM_INPUT` mouse `HRAWINPUT` (`LPARAM`).
pub const SYNTHETIC_HRAWINPUT_MOUSE_TAG: u64 = 0x4F44_524D_0000_0000;

/// Custom `WM_APP + 0x54D` message posted to the subclassed window to invoke captured
/// `WH_MOUSE_LL` / `WH_KEYBOARD_LL` callbacks synchronously on the target UI thread.
pub const WM_OPENDIVE_LL_DISPATCH: u32 = 0x854D;

/// Number of lock-free slots in [`SharedBgState::raw_key_ring`] (must be a power of two).
pub const RAW_KEY_RING_LEN: usize = 64;
/// Number of lock-free slots in [`SharedBgState::raw_mouse_ring`] (must be a power of two).
pub const RAW_MOUSE_RING_LEN: usize = 64;
/// Number of lock-free slots in [`SharedBgState::ll_event_ring`] (must be a power of two).
pub const LL_EVENT_RING_LEN: usize = 64;

/// Win32 `RAWKEYBOARD::Flags` bits.
pub const RI_KEY_MAKE: u16 = 0x0000;
pub const RI_KEY_BREAK: u16 = 0x0001;
pub const RI_KEY_E0: u16 = 0x0002;

/// Win32 `RAWMOUSE::usFlags` / `usButtonFlags` bits.
pub const MOUSE_MOVE_RELATIVE: u16 = 0x0000;
pub const MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;
pub const RI_MOUSE_LEFT_BUTTON_DOWN: u16 = 0x0001;
pub const RI_MOUSE_LEFT_BUTTON_UP: u16 = 0x0002;
pub const RI_MOUSE_RIGHT_BUTTON_DOWN: u16 = 0x0004;
pub const RI_MOUSE_RIGHT_BUTTON_UP: u16 = 0x0008;
pub const RI_MOUSE_MIDDLE_BUTTON_DOWN: u16 = 0x0010;
pub const RI_MOUSE_MIDDLE_BUTTON_UP: u16 = 0x0020;
pub const RI_MOUSE_WHEEL: u16 = 0x0400;
pub const RI_MOUSE_HWHEEL: u16 = 0x0800;

/// Event kinds stored in [`LlEventSlot::kind`].
pub const LL_KIND_MOUSE: u32 = 1;
pub const LL_KIND_KEYBOARD: u32 = 2;

/// Win32 `WM_KEYDOWN` / `WM_KEYUP` message identifiers.
pub const WM_KEYDOWN_MSG: u32 = 0x0100;
pub const WM_KEYUP_MSG: u32 = 0x0101;

/// Returns `Some(slot_index)` if `lparam` is a synthetic keyboard `HRAWINPUT` handle produced by OpenDive.
#[inline]
pub fn decode_synthetic_raw_input(lparam: isize) -> Option<usize> {
    let raw = lparam as usize as u64;
    if (raw & 0xFFFF_FFFF_0000_0000) == SYNTHETIC_HRAWINPUT_TAG {
        Some((raw & 0xFFFF_FFFF) as usize & (RAW_KEY_RING_LEN - 1))
    } else {
        None
    }
}

/// Returns `Some(slot_index)` if `lparam` is a synthetic mouse `HRAWINPUT` handle produced by OpenDive.
#[inline]
pub fn decode_synthetic_raw_mouse(lparam: isize) -> Option<usize> {
    let raw = lparam as usize as u64;
    if (raw & 0xFFFF_FFFF_0000_0000) == SYNTHETIC_HRAWINPUT_MOUSE_TAG {
        Some((raw & 0xFFFF_FFFF) as usize & (RAW_MOUSE_RING_LEN - 1))
    } else {
        None
    }
}

/// Lock-free slot describing a single synthetic `WM_INPUT` keyboard event.
#[repr(C)]
pub struct RawKeySlot {
    pub seq: AtomicU32,
    pub vkey: AtomicU32,
    pub make_code: AtomicU32,
    pub flags: AtomicU32,
    pub message: AtomicU32,
}

/// Lock-free slot describing a single synthetic `WM_INPUT` mouse event (`RAWMOUSE`).
#[repr(C)]
pub struct RawMouseSlot {
    pub seq: AtomicU32,
    pub us_flags: AtomicU32,
    pub us_button_flags: AtomicU32,
    pub us_button_data: AtomicU32,
    pub last_x: AtomicI32,
    pub last_y: AtomicI32,
}

/// Lock-free slot describing a single synthetic `WH_MOUSE_LL` or `WH_KEYBOARD_LL` callback event.
#[repr(C)]
pub struct LlEventSlot {
    pub seq: AtomicU32,
    pub kind: AtomicU32,
    pub wparam: AtomicU32,
    pub x: AtomicI32,
    pub y: AtomicI32,
    pub mouse_data: AtomicU32,
    pub vk: AtomicU32,
    pub scan_code: AtomicU32,
    pub flags: AtomicU32,
}

/// Default maximum heartbeat age (milliseconds) before the DLL watchdog disables hooks.
pub const DEFAULT_HEARTBEAT_MAX_AGE_MS: u64 = 5_000;

/// Win32 virtual-key constants for mouse buttons.
pub const VK_LBUTTON: u16 = 0x01;
pub const VK_RBUTTON: u16 = 0x02;
pub const VK_MBUTTON: u16 = 0x04;

/// Returns the named Win32 file mapping identifier for a target process ID.
pub fn mapping_name_for_pid(pid: u32) -> String {
    format!("Local\\OpenDiveBgPid_{pid}")
}

/// Returns a NUL-terminated UTF-16 encoding of `mapping_name_for_pid(pid)`.
pub fn mapping_name_wide_for_pid(pid: u32) -> Vec<u16> {
    encode_wide_nul(&mapping_name_for_pid(pid))
}

/// Encodes a Rust string as a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
pub fn encode_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns current Unix epoch time in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Lock-free shared state mapped into both the OpenDive host and the target process.
///
/// Both processes must share the same architecture (64-bit) and compile against this
/// exact `#[repr(C)]` definition.
#[repr(C)]
pub struct SharedBgState {
    pub magic: u32,
    pub version: u32,
    pub bound_hwnd: AtomicU64,
    pub target_pid: u32,
    pub flags: AtomicU32,
    pub virt_client_x: AtomicI32,
    pub virt_client_y: AtomicI32,
    pub client_w: AtomicI32,
    pub client_h: AtomicI32,
    pub mouse_buttons: AtomicU32,
    pub key_state: [AtomicU8; 256],
    pub heartbeat_ms: AtomicU64,
    pub hook_status: AtomicU32,
    pub active_hooks_mask: AtomicU32,
    pub synthetic_msg_seq: AtomicU32,
    pub raw_key_seq: AtomicU32,
    pub raw_key_ring: [RawKeySlot; RAW_KEY_RING_LEN],
    pub focused_child_hwnd: AtomicU64,
    pub raw_mouse_seq: AtomicU32,
    pub ll_event_seq: AtomicU32,
    pub raw_mouse_ring: [RawMouseSlot; RAW_MOUSE_RING_LEN],
    pub ll_event_ring: [LlEventSlot; LL_EVENT_RING_LEN],
}

impl SharedBgState {
    /// Initializes all fields of a freshly created shared state block.
    ///
    /// Should be called by the host before injecting the hook DLL.
    pub fn init(&mut self, hwnd: u64, target_pid: u32, client_w: i32, client_h: i32, flags: u32) {
        self.magic = SHARED_BG_MAGIC;
        self.version = SHARED_BG_VERSION;
        self.bound_hwnd.store(hwnd, Ordering::Relaxed);
        self.target_pid = target_pid;
        self.flags.store(flags, Ordering::Relaxed);
        self.virt_client_x.store(0, Ordering::Relaxed);
        self.virt_client_y.store(0, Ordering::Relaxed);
        self.client_w.store(client_w, Ordering::Relaxed);
        self.client_h.store(client_h, Ordering::Relaxed);
        self.mouse_buttons.store(0, Ordering::Relaxed);
        for slot in &self.key_state {
            slot.store(0, Ordering::Relaxed);
        }
        self.heartbeat_ms.store(now_unix_ms(), Ordering::Relaxed);
        self.hook_status.store(HOOK_STATUS_INIT, Ordering::Relaxed);
        self.active_hooks_mask.store(0, Ordering::Relaxed);
        self.synthetic_msg_seq.store(0, Ordering::Relaxed);
        self.raw_key_seq.store(0, Ordering::Relaxed);
        for slot in &self.raw_key_ring {
            slot.seq.store(0, Ordering::Relaxed);
            slot.vkey.store(0, Ordering::Relaxed);
            slot.make_code.store(0, Ordering::Relaxed);
            slot.flags.store(0, Ordering::Relaxed);
            slot.message.store(0, Ordering::Relaxed);
        }
        self.focused_child_hwnd.store(hwnd, Ordering::Relaxed);
        self.raw_mouse_seq.store(0, Ordering::Relaxed);
        self.ll_event_seq.store(0, Ordering::Relaxed);
        for slot in &self.raw_mouse_ring {
            slot.seq.store(0, Ordering::Relaxed);
            slot.us_flags.store(0, Ordering::Relaxed);
            slot.us_button_flags.store(0, Ordering::Relaxed);
            slot.us_button_data.store(0, Ordering::Relaxed);
            slot.last_x.store(0, Ordering::Relaxed);
            slot.last_y.store(0, Ordering::Relaxed);
        }
        for slot in &self.ll_event_ring {
            slot.seq.store(0, Ordering::Relaxed);
            slot.kind.store(0, Ordering::Relaxed);
            slot.wparam.store(0, Ordering::Relaxed);
            slot.x.store(0, Ordering::Relaxed);
            slot.y.store(0, Ordering::Relaxed);
            slot.mouse_data.store(0, Ordering::Relaxed);
            slot.vk.store(0, Ordering::Relaxed);
            slot.scan_code.store(0, Ordering::Relaxed);
            slot.flags.store(0, Ordering::Relaxed);
        }
        std::sync::atomic::fence(Ordering::Release);
    }

    /// Validates that `magic` and `version` match the expected protocol header.
    #[inline]
    pub fn validate_header(&self) -> bool {
        self.magic == SHARED_BG_MAGIC && self.version == SHARED_BG_VERSION
    }

    /// Updates `heartbeat_ms` to the current Unix epoch millisecond timestamp.
    #[inline]
    pub fn touch_heartbeat(&self) {
        self.touch_heartbeat_at(now_unix_ms());
    }

    /// Updates `heartbeat_ms` to a caller-supplied timestamp (useful for deterministic tests).
    #[inline]
    pub fn touch_heartbeat_at(&self, now_ms: u64) {
        self.heartbeat_ms.store(now_ms, Ordering::Release);
    }

    /// Returns `true` if `heartbeat_ms` is non-zero and within `max_age_ms` of `now_ms`.
    #[inline]
    pub fn is_heartbeat_fresh(&self, now_ms: u64, max_age_ms: u64) -> bool {
        let hb = self.heartbeat_ms.load(Ordering::Acquire);
        if hb == 0 {
            return false;
        }
        now_ms.saturating_sub(hb) <= max_age_ms
    }

    /// Returns `true` if hooks are globally active, not unbinding, `flag` is set, and heartbeat is fresh.
    #[inline]
    pub fn is_active_with_flag(&self, flag: u32, now_ms: u64, max_age_ms: u64) -> bool {
        let f = self.flags.load(Ordering::Acquire);
        (f & FLAG_ACTIVE) != 0
            && (f & FLAG_UNBIND_REQUESTED) == 0
            && (f & flag) == flag
            && self.is_heartbeat_fresh(now_ms, max_age_ms)
    }

    /// Sets the virtual client-space cursor position `(x, y)`.
    #[inline]
    pub fn set_cursor(&self, x: i32, y: i32) {
        self.virt_client_x.store(x, Ordering::Release);
        self.virt_client_y.store(y, Ordering::Release);
    }

    /// Reads the current virtual client-space cursor position `(x, y)`.
    #[inline]
    pub fn cursor(&self) -> (i32, i32) {
        (
            self.virt_client_x.load(Ordering::Acquire),
            self.virt_client_y.load(Ordering::Acquire),
        )
    }

    /// Updates the cached target client area dimensions.
    #[inline]
    pub fn set_client_size(&self, w: i32, h: i32) {
        self.client_w.store(w, Ordering::Release);
        self.client_h.store(h, Ordering::Release);
    }

    /// Sets or clears one or more mouse button bits (`BTN_LEFT`, `BTN_RIGHT`, `BTN_MIDDLE`).
    #[inline]
    pub fn set_mouse_btn(&self, bit: u32, down: bool) {
        if down {
            self.mouse_buttons.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.mouse_buttons.fetch_and(!bit, Ordering::AcqRel);
        }
    }

    /// Sets or clears a virtual key state indexed by Win32 VK code (`0..256`).
    #[inline]
    pub fn set_key(&self, vk: u16, down: bool) {
        if let Some(slot) = self.key_state.get(vk as usize) {
            slot.store(u8::from(down), Ordering::Release);
        }
    }

    /// Releases all virtual mouse buttons and virtual keys.
    pub fn release_all_inputs(&self) {
        self.mouse_buttons.store(0, Ordering::Release);
        for slot in &self.key_state {
            slot.store(0, Ordering::Release);
        }
    }

    /// Returns `true` if the given Win32 VK code is currently virtually pressed.
    ///
    /// For `VK_LBUTTON` (`0x01`), `VK_RBUTTON` (`0x02`), and `VK_MBUTTON` (`0x04`),
    /// checks both `mouse_buttons` and `key_state[vk]`.
    #[inline]
    pub fn is_vk_down(&self, vk: u16) -> bool {
        let btn_down = match vk {
            VK_LBUTTON => (self.mouse_buttons.load(Ordering::Acquire) & BTN_LEFT) != 0,
            VK_RBUTTON => (self.mouse_buttons.load(Ordering::Acquire) & BTN_RIGHT) != 0,
            VK_MBUTTON => (self.mouse_buttons.load(Ordering::Acquire) & BTN_MIDDLE) != 0,
            _ => false,
        };
        if btn_down {
            return true;
        }
        self.key_state
            .get(vk as usize)
            .map(|slot| slot.load(Ordering::Acquire) != 0)
            .unwrap_or(false)
    }

    /// Increments `synthetic_msg_seq` and returns the new sequence value.
    #[inline]
    pub fn bump_synthetic_msg_seq(&self) -> u32 {
        self.synthetic_msg_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// Writes a synthetic keyboard Raw Input event into [`Self::raw_key_ring`] and returns
    /// the tagged synthetic `HRAWINPUT` (`LPARAM`) to pass to `PostMessageW(hwnd, WM_INPUT, 0, lparam)`.
    pub fn push_raw_key(&self, vk: u16, scan_code: u16, extended: bool, key_up: bool) -> isize {
        let seq = self.raw_key_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let idx = (seq as usize) & (RAW_KEY_RING_LEN - 1);
        let slot = &self.raw_key_ring[idx];
        let mut ri_flags = if key_up { RI_KEY_BREAK } else { RI_KEY_MAKE };
        if extended {
            ri_flags |= RI_KEY_E0;
        }
        let msg = if key_up { WM_KEYUP_MSG } else { WM_KEYDOWN_MSG };
        slot.vkey.store(vk as u32, Ordering::Relaxed);
        slot.make_code.store((scan_code & 0xFF) as u32, Ordering::Relaxed);
        slot.flags.store(ri_flags as u32, Ordering::Relaxed);
        slot.message.store(msg, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Release);
        (SYNTHETIC_HRAWINPUT_TAG | (idx as u64)) as usize as isize
    }

    /// Reads `(vkey, make_code, flags, message)` from a ring slot previously written by [`Self::push_raw_key`].
    #[inline]
    pub fn read_raw_key(&self, idx: usize) -> Option<(u16, u16, u16, u32)> {
        let slot = self.raw_key_ring.get(idx)?;
        if slot.seq.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some((
            slot.vkey.load(Ordering::Relaxed) as u16,
            slot.make_code.load(Ordering::Relaxed) as u16,
            slot.flags.load(Ordering::Relaxed) as u16,
            slot.message.load(Ordering::Relaxed),
        ))
    }

    /// Sets the deepest child window currently targeted for `WindowFromPoint` / `GetFocus`.
    #[inline]
    pub fn set_focused_child(&self, hwnd: u64) {
        self.focused_child_hwnd.store(hwnd, Ordering::Release);
    }

    /// Reads the deepest child window currently targeted, falling back to `bound_hwnd`.
    #[inline]
    pub fn focused_child(&self) -> u64 {
        let ch = self.focused_child_hwnd.load(Ordering::Acquire);
        if ch != 0 {
            ch
        } else {
            self.bound_hwnd.load(Ordering::Acquire)
        }
    }

    /// Enqueues a synthetic Raw Input mouse event (`RAWMOUSE`) and returns the tagged
    /// synthetic `HRAWINPUT` (`LPARAM`) for `PostMessageW(hwnd, WM_INPUT, 0, lparam)`.
    pub fn push_raw_mouse(
        &self,
        us_flags: u16,
        us_button_flags: u16,
        us_button_data: u16,
        last_x: i32,
        last_y: i32,
    ) -> isize {
        let seq = self.raw_mouse_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let idx = (seq as usize) & (RAW_MOUSE_RING_LEN - 1);
        let slot = &self.raw_mouse_ring[idx];
        slot.us_flags.store(us_flags as u32, Ordering::Relaxed);
        slot.us_button_flags.store(us_button_flags as u32, Ordering::Relaxed);
        slot.us_button_data.store(us_button_data as u32, Ordering::Relaxed);
        slot.last_x.store(last_x, Ordering::Relaxed);
        slot.last_y.store(last_y, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Release);
        (SYNTHETIC_HRAWINPUT_MOUSE_TAG | (idx as u64)) as usize as isize
    }

    /// Reads `(us_flags, us_button_flags, us_button_data, last_x, last_y)` from `raw_mouse_ring`.
    #[inline]
    pub fn read_raw_mouse(&self, idx: usize) -> Option<(u16, u16, u16, i32, i32)> {
        let slot = self.raw_mouse_ring.get(idx)?;
        if slot.seq.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some((
            slot.us_flags.load(Ordering::Relaxed) as u16,
            slot.us_button_flags.load(Ordering::Relaxed) as u16,
            slot.us_button_data.load(Ordering::Relaxed) as u16,
            slot.last_x.load(Ordering::Relaxed),
            slot.last_y.load(Ordering::Relaxed),
        ))
    }

    /// Enqueues a synthetic `WH_MOUSE_LL` event and returns its ring index.
    pub fn push_ll_mouse(&self, wm_msg: u32, screen_x: i32, screen_y: i32, mouse_data: u32) -> usize {
        let seq = self.ll_event_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let idx = (seq as usize) & (LL_EVENT_RING_LEN - 1);
        let slot = &self.ll_event_ring[idx];
        slot.kind.store(LL_KIND_MOUSE, Ordering::Relaxed);
        slot.wparam.store(wm_msg, Ordering::Relaxed);
        slot.x.store(screen_x, Ordering::Relaxed);
        slot.y.store(screen_y, Ordering::Relaxed);
        slot.mouse_data.store(mouse_data, Ordering::Relaxed);
        slot.vk.store(0, Ordering::Relaxed);
        slot.scan_code.store(0, Ordering::Relaxed);
        slot.flags.store(0, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Release);
        idx
    }

    /// Enqueues a synthetic `WH_KEYBOARD_LL` event and returns its ring index.
    pub fn push_ll_key(&self, wm_msg: u32, vk: u16, scan_code: u16, flags: u32) -> usize {
        let seq = self.ll_event_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let idx = (seq as usize) & (LL_EVENT_RING_LEN - 1);
        let slot = &self.ll_event_ring[idx];
        slot.kind.store(LL_KIND_KEYBOARD, Ordering::Relaxed);
        slot.wparam.store(wm_msg, Ordering::Relaxed);
        slot.x.store(0, Ordering::Relaxed);
        slot.y.store(0, Ordering::Relaxed);
        slot.mouse_data.store(0, Ordering::Relaxed);
        slot.vk.store(vk as u32, Ordering::Relaxed);
        slot.scan_code.store(scan_code as u32, Ordering::Relaxed);
        slot.flags.store(flags, Ordering::Relaxed);
        slot.seq.store(seq, Ordering::Release);
        idx
    }

    /// Reads `(kind, wparam, x, y, mouse_data, vk, scan_code, flags)` from `ll_event_ring`.
    #[inline]
    pub fn read_ll_event(&self, idx: usize) -> Option<(u32, u32, i32, i32, u32, u32, u32, u32)> {
        let slot = self.ll_event_ring.get(idx)?;
        if slot.seq.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some((
            slot.kind.load(Ordering::Relaxed),
            slot.wparam.load(Ordering::Relaxed),
            slot.x.load(Ordering::Relaxed),
            slot.y.load(Ordering::Relaxed),
            slot.mouse_data.load(Ordering::Relaxed),
            slot.vk.load(Ordering::Relaxed),
            slot.scan_code.load(Ordering::Relaxed),
            slot.flags.load(Ordering::Relaxed),
        ))
    }
}

/// RAII wrapper around a Win32 named file mapping backing a [`SharedBgState`].
pub struct SharedMapping {
    handle: HANDLE,
    view: *mut SharedBgState,
    is_owner: bool,
    name: String,
}

// Safety: `SharedMapping` holds a Win32 kernel handle and a view pointer to a struct
// whose cross-thread mutable fields are all atomic.
unsafe impl Send for SharedMapping {}
unsafe impl Sync for SharedMapping {}

impl SharedMapping {
    /// Creates (or opens) the host file mapping `Local\OpenDiveBgPid_<pid>`.
    pub fn create_for_pid(pid: u32) -> Result<Self, String> {
        Self::create_named(&mapping_name_for_pid(pid))
    }

    /// Opens an existing file mapping `Local\OpenDiveBgPid_<pid>` from the target process.
    pub fn open_for_pid(pid: u32) -> Result<Self, String> {
        Self::open_named(&mapping_name_for_pid(pid))
    }

    /// Creates a named Win32 file mapping large enough for [`SharedBgState`].
    pub fn create_named(name: &str) -> Result<Self, String> {
        let wide = encode_wide_nul(name);
        let size = size_of::<SharedBgState>();

        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                null(),
                PAGE_READWRITE,
                0,
                size as u32,
                wide.as_ptr(),
            )
        };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "CreateFileMappingW({name}) failed: Win32 error {err}"
            ));
        }

        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if mapped.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!("MapViewOfFile({name}) failed: Win32 error {err}"));
        }

        // Zero-initialize the fresh owner mapping before exposing it.
        unsafe {
            std::ptr::write_bytes(mapped.Value as *mut u8, 0, size);
        }

        Ok(Self {
            handle,
            view: mapped.Value as *mut SharedBgState,
            is_owner: true,
            name: name.to_string(),
        })
    }

    /// Opens an existing named Win32 file mapping.
    pub fn open_named(name: &str) -> Result<Self, String> {
        let wide = encode_wide_nul(name);
        let size = size_of::<SharedBgState>();

        let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "OpenFileMappingW({name}) failed: Win32 error {err}"
            ));
        }

        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if mapped.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!(
                "MapViewOfFile({name}, open) failed: Win32 error {err}"
            ));
        }

        Ok(Self {
            handle,
            view: mapped.Value as *mut SharedBgState,
            is_owner: false,
            name: name.to_string(),
        })
    }

    /// Returns a shared reference to the mapped [`SharedBgState`].
    #[inline]
    pub fn state(&self) -> &SharedBgState {
        unsafe { &*self.view }
    }

    /// Returns a mutable reference to the mapped [`SharedBgState`] for initial host setup.
    #[inline]
    pub fn state_mut(&mut self) -> &mut SharedBgState {
        unsafe { &mut *self.view }
    }

    /// Returns the raw pointer to the mapped [`SharedBgState`].
    #[inline]
    pub fn as_ptr(&self) -> *mut SharedBgState {
        self.view
    }

    /// Returns the Win32 mapping name.
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns `true` if this wrapper created the mapping.
    #[inline]
    pub fn is_owner(&self) -> bool {
        self.is_owner
    }
}

impl Drop for SharedMapping {
    fn drop(&mut self) {
        if !self.view.is_null() {
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view as *mut c_void,
                });
            }
            self.view = null_mut();
        }
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of};

    #[test]
    fn shared_bg_state_layout_and_size() {
        assert_eq!(align_of::<SharedBgState>(), 8);
        assert_eq!(offset_of!(SharedBgState, magic), 0);
        assert_eq!(offset_of!(SharedBgState, version), 4);
        assert_eq!(offset_of!(SharedBgState, bound_hwnd), 8);
        assert_eq!(offset_of!(SharedBgState, target_pid), 16);
        assert_eq!(offset_of!(SharedBgState, flags), 20);
        assert_eq!(offset_of!(SharedBgState, virt_client_x), 24);
        assert_eq!(offset_of!(SharedBgState, virt_client_y), 28);
        assert_eq!(offset_of!(SharedBgState, client_w), 32);
        assert_eq!(offset_of!(SharedBgState, client_h), 36);
        assert_eq!(offset_of!(SharedBgState, mouse_buttons), 40);
        assert_eq!(offset_of!(SharedBgState, key_state), 44);
        assert_eq!(offset_of!(SharedBgState, heartbeat_ms), 304);
        assert_eq!(offset_of!(SharedBgState, hook_status), 312);
        assert_eq!(offset_of!(SharedBgState, active_hooks_mask), 316);
        assert_eq!(offset_of!(SharedBgState, synthetic_msg_seq), 320);
        assert_eq!(offset_of!(SharedBgState, raw_key_seq), 324);
        assert_eq!(offset_of!(SharedBgState, raw_key_ring), 328);
        assert_eq!(size_of::<RawKeySlot>(), 20);
        assert_eq!(size_of::<RawMouseSlot>(), 24);
        assert_eq!(size_of::<LlEventSlot>(), 36);
        assert!(size_of::<SharedBgState>() <= 8192);
    }

    #[test]
    fn shared_memory_create_and_open_roundtrip() {
        let name = format!("Local\\OpenDiveBgTest_Roundtrip_{}", std::process::id());
        let mut creator = SharedMapping::create_named(&name).expect("create_named");
        assert!(creator.is_owner());
        creator.state_mut().init(
            0x0012_3456,
            std::process::id(),
            1280,
            720,
            FLAG_ACTIVE | FLAGS_DEFAULT_ALL,
        );
        creator.state().set_cursor(640, 360);
        creator.state().set_mouse_btn(BTN_LEFT, true);
        creator.state().set_key(0x57, true); // 'W'
        creator.state().hook_status.store(HOOK_STATUS_READY, Ordering::Release);
        creator
            .state()
            .active_hooks_mask
            .store(HOOK_BIT_GET_CURSOR_POS | HOOK_BIT_WNDPROC_SUBCLASS, Ordering::Release);

        let opener = SharedMapping::open_named(&name).expect("open_named");
        assert!(!opener.is_owner());
        let s = opener.state();
        assert!(s.validate_header());
        assert_eq!(s.magic, SHARED_BG_MAGIC);
        assert_eq!(s.version, SHARED_BG_VERSION);
        assert_eq!(s.bound_hwnd.load(Ordering::Acquire), 0x0012_3456);
        assert_eq!(s.target_pid, std::process::id());
        assert_eq!(s.cursor(), (640, 360));
        assert_eq!(s.client_w.load(Ordering::Acquire), 1280);
        assert_eq!(s.client_h.load(Ordering::Acquire), 720);
        assert!(s.is_vk_down(VK_LBUTTON));
        assert!(!s.is_vk_down(VK_RBUTTON));
        assert!(s.is_vk_down(0x57));
        assert_eq!(s.hook_status.load(Ordering::Acquire), HOOK_STATUS_READY);
        assert_eq!(
            s.active_hooks_mask.load(Ordering::Acquire),
            HOOK_BIT_GET_CURSOR_POS | HOOK_BIT_WNDPROC_SUBCLASS
        );

        // Mutations from opener are immediately visible in creator.
        let seq = s.bump_synthetic_msg_seq();
        assert_eq!(seq, 1);
        assert_eq!(creator.state().synthetic_msg_seq.load(Ordering::Acquire), 1);

        drop(opener);
        drop(creator);

        // After all handles close, opening the named mapping must fail.
        assert!(SharedMapping::open_named(&name).is_err());
    }

    #[test]
    fn heartbeat_freshness_checks() {
        let name = format!("Local\\OpenDiveBgTest_Heartbeat_{}", std::process::id());
        let mut mapping = SharedMapping::create_named(&name).expect("create_named");
        mapping
            .state_mut()
            .init(1, 42, 800, 600, FLAG_ACTIVE | FLAG_FAKE_ACTIVE);
        let state = mapping.state();

        // Zero heartbeat is never fresh.
        state.touch_heartbeat_at(0);
        assert!(!state.is_heartbeat_fresh(1_000, 5_000));
        assert!(!state.is_active_with_flag(FLAG_FAKE_ACTIVE, 1_000, 5_000));

        // Exact boundary and within window.
        state.touch_heartbeat_at(10_000);
        assert!(state.is_heartbeat_fresh(10_000, 5_000));
        assert!(state.is_heartbeat_fresh(15_000, 5_000));
        assert!(state.is_active_with_flag(FLAG_FAKE_ACTIVE, 14_999, 5_000));
        // Clock skew backwards saturates to 0 -> still fresh.
        assert!(state.is_heartbeat_fresh(9_500, 5_000));

        // Past max age -> stale.
        assert!(!state.is_heartbeat_fresh(15_001, 5_000));
        assert!(!state.is_active_with_flag(FLAG_FAKE_ACTIVE, 15_001, 5_000));

        // Unbind flag immediately disables active check even when heartbeat is fresh.
        state.flags.fetch_or(FLAG_UNBIND_REQUESTED, Ordering::AcqRel);
        assert!(!state.is_active_with_flag(FLAG_FAKE_ACTIVE, 10_100, 5_000));
    }

    #[test]
    fn virtual_inputs_and_release_all() {
        let name = format!("Local\\OpenDiveBgTest_Inputs_{}", std::process::id());
        let mut mapping = SharedMapping::create_named(&name).expect("create_named");
        mapping
            .state_mut()
            .init(1, 99, 1920, 1080, FLAG_ACTIVE | FLAG_LOCK_KEYS);
        let state = mapping.state();

        state.set_mouse_btn(BTN_LEFT, true);
        state.set_mouse_btn(BTN_RIGHT, true);
        state.set_mouse_btn(BTN_MIDDLE, true);
        assert!(state.is_vk_down(VK_LBUTTON));
        assert!(state.is_vk_down(VK_RBUTTON));
        assert!(state.is_vk_down(VK_MBUTTON));

        state.set_mouse_btn(BTN_RIGHT, false);
        assert!(!state.is_vk_down(VK_RBUTTON));
        assert!(state.is_vk_down(VK_LBUTTON));

        state.set_key(0x20, true); // VK_SPACE
        state.set_key(0x41, true); // 'A'
        state.set_key(0xFF, true); // boundary index 255
        state.set_key(0x100, true); // out-of-range safely ignored
        assert!(state.is_vk_down(0x20));
        assert!(state.is_vk_down(0x41));
        assert!(state.is_vk_down(0xFF));
        assert!(!state.is_vk_down(0x100));

        state.release_all_inputs();
        assert_eq!(state.mouse_buttons.load(Ordering::Acquire), 0);
        assert!(!state.is_vk_down(VK_LBUTTON));
        assert!(!state.is_vk_down(VK_RBUTTON));
        assert!(!state.is_vk_down(VK_MBUTTON));
        for vk in 0u16..256 {
            assert!(!state.is_vk_down(vk), "vk {vk:#x} should be released");
        }
    }

    #[test]
    fn mapping_name_matches_spec() {
        assert_eq!(mapping_name_for_pid(12345), "Local\\OpenDiveBgPid_12345");
        let wide = mapping_name_wide_for_pid(42);
        assert_eq!(*wide.last().unwrap(), 0);
        let decoded = String::from_utf16(&wide[..wide.len() - 1]).unwrap();
        assert_eq!(decoded, "Local\\OpenDiveBgPid_42");
    }
}
