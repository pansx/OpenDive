//! `WndProc` subclassing for swallowing focus-loss messages and filtering physical mouse moves.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicIsize, AtomicPtr, Ordering};

use opendive_bg_ipc::{
    decode_synthetic_raw_input, decode_synthetic_raw_mouse, SharedBgState, FLAG_BLOCK_PHYS_MOUSE,
    FLAG_FAKE_ACTIVE, FLAG_LOCK_KEYS, WM_OPENDIVE_LL_DISPATCH,
};
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GetWindowLongPtrW, IsWindow, PostMessageW, SetWindowLongPtrW,
    GWLP_WNDPROC, WA_ACTIVE, WA_INACTIVE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_CAPTURECHANGED,
    WM_INPUT, WM_KILLFOCUS, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCMOUSEMOVE, WM_SETFOCUS, WNDPROC,
};

use crate::{active_state_for, InFlightGuard};

static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static SUBCLASSED_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// Installs our `WndProc` subclass on `hwnd`.
///
/// Pre-seeds `ORIG_WNDPROC` via `GetWindowLongPtrW` before `SetWindowLongPtrW` so the very
/// first message arriving on the UI thread already sees a valid original procedure.
pub(crate) fn install(hwnd: HWND) -> bool {
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }

    let hook_addr = hook_wndproc as *const () as usize as isize;
    let current = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if current == 0 || current == hook_addr {
        return false;
    }

    ORIG_WNDPROC.store(current, Ordering::Release);
    SUBCLASSED_HWND.store(hwnd, Ordering::Release);

    unsafe { SetLastError(0) };
    let prev = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, hook_addr) };
    if prev == 0 && unsafe { GetLastError() } != 0 {
        ORIG_WNDPROC.store(0, Ordering::Release);
        SUBCLASSED_HWND.store(null_mut(), Ordering::Release);
        return false;
    }

    if prev != 0 && prev != hook_addr {
        ORIG_WNDPROC.store(prev, Ordering::Release);
    }
    // Wake up games that cached `is_focused = false` before hook injection without bringing them to foreground.
    if active_state_for(FLAG_FAKE_ACTIVE).is_some() {
        unsafe {
            PostMessageW(hwnd, WM_ACTIVATEAPP, 1, 0);
            PostMessageW(hwnd, WM_ACTIVATE, WA_ACTIVE as usize, 0);
            PostMessageW(hwnd, WM_SETFOCUS, 0, 0);
        }
    }
    true
}

/// Restores the original `WndProc` on the subclassed window if still installed at the top of the chain.
pub(crate) fn uninstall() {
    let hwnd = SUBCLASSED_HWND.swap(null_mut(), Ordering::AcqRel) as HWND;
    let orig = ORIG_WNDPROC.load(Ordering::Acquire);
    if hwnd.is_null() || orig == 0 {
        return;
    }

    if unsafe { IsWindow(hwnd) } != 0 {
        let hook_addr = hook_wndproc as *const () as usize as isize;
        let current = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
        if current == hook_addr {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig);
            }
        }
    }
}

/// Extracts signed 16-bit `(x, y)` coordinates from a Win32 mouse message `LPARAM`.
#[inline]
pub(crate) fn unpack_lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam as usize as u32;
    let x = (raw & 0xFFFF) as u16 as i16 as i32;
    let y = ((raw >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Returns `true` if a focus/deactivation message should be swallowed under `FLAG_FAKE_ACTIVE`.
#[inline]
pub(crate) fn should_swallow_focus_loss(msg: u32, wparam: WPARAM) -> bool {
    match msg {
        WM_ACTIVATE => (wparam & 0xFFFF) == WA_INACTIVE as usize,
        WM_ACTIVATEAPP => wparam == 0,
        WM_KILLFOCUS | WM_CAPTURECHANGED => true,
        _ => false,
    }
}

/// Returns `true` if a mouse-move message should be suppressed under `FLAG_BLOCK_PHYS_MOUSE`.
#[inline]
pub(crate) fn should_suppress_mouse_move(state: &SharedBgState, msg: u32, lparam: LPARAM) -> bool {
    match msg {
        WM_NCMOUSEMOVE => true,
        WM_MOUSEMOVE => {
            let seq = state.synthetic_msg_seq.load(Ordering::Acquire);
            if seq == 0 {
                return true;
            }
            let (mx, my) = unpack_lparam_xy(lparam);
            let (vx, vy) = state.cursor();
            mx != vx || my != vy
        }
        _ => false,
    }
}

unsafe extern "system" fn hook_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let _guard = InFlightGuard::enter();

    let orig = ORIG_WNDPROC.load(Ordering::Acquire);

    if msg == WM_NCDESTROY {
        // Restore original WndProc before final destruction completes.
        uninstall();
    } else {
        if msg == WM_OPENDIVE_LL_DISPATCH {
            if let Some(state) = active_state_for(FLAG_FAKE_ACTIVE) {
                crate::hooks::dispatch_ll_event(state, wparam);
            }
            return 0;
        }

        if active_state_for(FLAG_FAKE_ACTIVE).is_some() && should_swallow_focus_loss(msg, wparam) {
            return 0;
        }

        if let Some(state) = active_state_for(FLAG_BLOCK_PHYS_MOUSE) {
            if should_suppress_mouse_move(state, msg, lparam) {
                return 0;
            }
        }

        // Allow OpenDive synthetic WM_INPUT keyboard & mouse events through; drop physical
        // background RIDEV_INPUTSINK WM_INPUT so user activity in other apps never leaks in.
        if msg == WM_INPUT
            && decode_synthetic_raw_input(lparam).is_none()
            && decode_synthetic_raw_mouse(lparam).is_none()
        {
            if active_state_for(FLAG_LOCK_KEYS).is_some()
                || active_state_for(FLAG_BLOCK_PHYS_MOUSE).is_some()
            {
                return 0;
            }
        }
    }

    if orig != 0 {
        let orig_proc: WNDPROC = std::mem::transmute(orig);
        CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendive_bg_ipc::{SharedMapping, FLAG_ACTIVE, FLAG_BLOCK_PHYS_MOUSE};

    #[test]
    fn focus_loss_filter_rules() {
        assert!(should_swallow_focus_loss(WM_ACTIVATE, WA_INACTIVE as usize));
        assert!(!should_swallow_focus_loss(WM_ACTIVATE, 1)); // WA_ACTIVE
        assert!(!should_swallow_focus_loss(WM_ACTIVATE, 2)); // WA_CLICKACTIVE
        assert!(should_swallow_focus_loss(WM_ACTIVATEAPP, 0));
        assert!(!should_swallow_focus_loss(WM_ACTIVATEAPP, 1));
        assert!(should_swallow_focus_loss(WM_KILLFOCUS, 0));
        assert!(should_swallow_focus_loss(WM_CAPTURECHANGED, 0));
        assert!(!should_swallow_focus_loss(WM_MOUSEMOVE, 0));
    }

    #[test]
    fn physical_mouse_move_filter_rules() {
        let name = format!("Local\\OpenDiveHookTest_WndProc_{}", std::process::id());
        let mut mapping = SharedMapping::create_named(&name).expect("create_named");
        mapping
            .state_mut()
            .init(1, 1, 1280, 720, FLAG_ACTIVE | FLAG_BLOCK_PHYS_MOUSE);
        let state = mapping.state();
        state.set_cursor(320, 240);

        let matching_lparam = ((240u32 << 16) | 320u32) as usize as isize;
        let other_lparam = ((100u32 << 16) | 50u32) as usize as isize;

        // Before any synthetic message is marked, even matching coords are suppressed.
        assert!(should_suppress_mouse_move(
            state,
            WM_MOUSEMOVE,
            matching_lparam
        ));
        assert!(should_suppress_mouse_move(
            state,
            WM_NCMOUSEMOVE,
            matching_lparam
        ));

        // After marking synthetic window, matching virtual coords pass; other coords & NC moves are suppressed.
        state.bump_synthetic_msg_seq();
        assert!(!should_suppress_mouse_move(
            state,
            WM_MOUSEMOVE,
            matching_lparam
        ));
        assert!(should_suppress_mouse_move(
            state,
            WM_MOUSEMOVE,
            other_lparam
        ));
        assert!(should_suppress_mouse_move(
            state,
            WM_NCMOUSEMOVE,
            matching_lparam
        ));
    }

    #[test]
    fn lparam_signed_unpacking() {
        let lparam = (((-10i16 as u16 as u32) << 16) | (-25i16 as u16 as u32)) as usize as isize;
        assert_eq!(unpack_lparam_xy(lparam), (-25, -10));
    }
}
