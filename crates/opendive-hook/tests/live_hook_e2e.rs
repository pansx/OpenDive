//! End-to-end live verification of `opendive-bg-ipc` + `opendive_hook.dll`.
//!
//! Creates a hidden Win32 window on a dedicated message-loop thread, attaches the compiled
//! `opendive_hook.dll` via `BgHookController::attach`, verifies all 11 Win32 API detours and
//! `WndProc` subclass filters, then detaches and verifies clean DLL unload and restoration.

use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use opendive_bg_ipc::{
    BgHookController, FLAGS_DEFAULT_ALL, HOOK_BIT_CLIP_CURSOR, HOOK_BIT_GET_ACTIVE_WINDOW,
    HOOK_BIT_GET_ASYNC_KEY_STATE, HOOK_BIT_GET_CLIP_CURSOR, HOOK_BIT_GET_CURSOR_POS,
    HOOK_BIT_GET_FOCUS, HOOK_BIT_GET_FOREGROUND_WINDOW, HOOK_BIT_GET_KEYBOARD_STATE,
    HOOK_BIT_GET_KEY_STATE, HOOK_BIT_GET_MESSAGE_POS, HOOK_BIT_GET_RAW_INPUT_DATA,
    HOOK_BIT_SET_CURSOR_POS, HOOK_BIT_SET_WINDOWS_HOOK_EX, HOOK_BIT_UNHOOK_WINDOWS_HOOK_EX,
    HOOK_BIT_WINDOW_FROM_POINT, HOOK_BIT_WNDPROC_SUBCLASS, HOOK_STATUS_UNLOADED,
    MOUSE_MOVE_RELATIVE, RI_MOUSE_LEFT_BUTTON_DOWN,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetActiveWindow, GetAsyncKeyState, GetFocus, GetKeyState, GetKeyboardState,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetClipCursor, GetCursorPos, GetForegroundWindow, GetMessagePos, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetCursorPos, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, MSG, WA_INACTIVE, WH_MOUSE_LL,
    WM_ACTIVATE, WM_ACTIVATEAPP, WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_NCMOUSEMOVE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

#[link(name = "user32")]
extern "system" {
    fn GetRawInputData(
        hrawinput: *mut std::ffi::c_void,
        uicommand: u32,
        pdata: *mut std::ffi::c_void,
        pcbsize: *mut u32,
        cbsizeheader: u32,
    ) -> u32;
}

static SEEN_ACTIVATE_INACTIVE: AtomicUsize = AtomicUsize::new(0);
static SEEN_ACTIVATEAPP_FALSE: AtomicUsize = AtomicUsize::new(0);
static SEEN_KILLFOCUS: AtomicUsize = AtomicUsize::new(0);
static SEEN_CAPTURECHANGED: AtomicUsize = AtomicUsize::new(0);
static SEEN_MOUSEMOVE: AtomicUsize = AtomicUsize::new(0);
static SEEN_NCMOUSEMOVE: AtomicUsize = AtomicUsize::new(0);
static SEEN_LL_MOUSE_EVENTS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn test_ll_mouse_proc(
    n_code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if n_code >= 0 && wparam == WM_LBUTTONDOWN as WPARAM {
        SEEN_LL_MOUSE_EVENTS.fetch_add(1, Ordering::SeqCst);
    }
    CallNextHookEx(null_mut(), n_code, wparam, lparam)
}

unsafe extern "system" fn test_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE if (wparam & 0xFFFF) == WA_INACTIVE as usize => {
            SEEN_ACTIVATE_INACTIVE.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        WM_ACTIVATEAPP if wparam == 0 => {
            SEEN_ACTIVATEAPP_FALSE.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        WM_KILLFOCUS => {
            SEEN_KILLFOCUS.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        WM_CAPTURECHANGED => {
            SEEN_CAPTURECHANGED.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        WM_MOUSEMOVE => {
            SEEN_MOUSEMOVE.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        WM_NCMOUSEMOVE => {
            SEEN_NCMOUSEMOVE.fetch_add(1, Ordering::SeqCst);
            return 0;
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn find_built_hook_dll() -> Option<PathBuf> {
    // Integration test binary lives in `<target>/<profile>/deps/<test>.exe`.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(deps_dir) = exe.parent() {
            if let Some(profile_dir) = deps_dir.parent() {
                let candidate = profile_dir.join("opendive_hook.dll");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "target/debug/opendive_hook.dll",
        "target/release/opendive_hook.dll",
    ] {
        let p = manifest_dir.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

#[test]
fn live_inject_spoof_filter_and_clean_unload() {
    let Some(dll_path) = find_built_hook_dll() else {
        eprintln!("Skipping live DLL E2E test: opendive_hook.dll not yet built (run cargo build first)");
        return;
    };

    SEEN_ACTIVATE_INACTIVE.store(0, Ordering::SeqCst);
    SEEN_ACTIVATEAPP_FALSE.store(0, Ordering::SeqCst);
    SEEN_KILLFOCUS.store(0, Ordering::SeqCst);
    SEEN_CAPTURECHANGED.store(0, Ordering::SeqCst);
    SEEN_MOUSEMOVE.store(0, Ordering::SeqCst);
    SEEN_NCMOUSEMOVE.store(0, Ordering::SeqCst);
    SEEN_LL_MOUSE_EVENTS.store(0, Ordering::SeqCst);

    // 1. Spawn hidden test window with an active Win32 message loop.
    let (tx, rx) = mpsc::channel::<usize>();
    let ui_thread = thread::spawn(move || unsafe {
        let class_name = encode_wide("OpenDiveHookE2ETestWindow");
        let hinst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(test_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let title = encode_wide("OpenDive Hook E2E");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            100,
            120,
            640,
            480,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        tx.send(hwnd as usize).unwrap();

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    let hwnd_usize = rx.recv_timeout(Duration::from_secs(5)).expect("hwnd");
    let hwnd = hwnd_usize as HWND;

    // 2. Attach real hook DLL via BgHookController::attach.
    let mut ctrl = BgHookController::attach(hwnd_usize, &dll_path, FLAGS_DEFAULT_ALL)
        .expect("BgHookController::attach failed");

    let expected_mask = HOOK_BIT_GET_FOREGROUND_WINDOW
        | HOOK_BIT_GET_ACTIVE_WINDOW
        | HOOK_BIT_GET_FOCUS
        | HOOK_BIT_GET_CURSOR_POS
        | HOOK_BIT_SET_CURSOR_POS
        | HOOK_BIT_CLIP_CURSOR
        | HOOK_BIT_GET_CLIP_CURSOR
        | HOOK_BIT_GET_MESSAGE_POS
        | HOOK_BIT_GET_ASYNC_KEY_STATE
        | HOOK_BIT_GET_KEY_STATE
        | HOOK_BIT_GET_KEYBOARD_STATE
        | HOOK_BIT_GET_RAW_INPUT_DATA
        | HOOK_BIT_WINDOW_FROM_POINT
        | HOOK_BIT_SET_WINDOWS_HOOK_EX
        | HOOK_BIT_UNHOOK_WINDOWS_HOOK_EX
        | HOOK_BIT_WNDPROC_SUBCLASS;

    let st = ctrl.status();
    assert!(st.is_ready, "hook should be ready: {st:?}");
    assert!(st.is_heartbeat_fresh);
    assert_eq!(
        st.active_hooks_mask, expected_mask,
        "all 16 hooks should be installed (got {:#x}, expected {:#x})",
        st.active_hooks_mask, expected_mask
    );

    // 3. Verify focus spoofing APIs.
    unsafe {
        assert_eq!(GetForegroundWindow(), hwnd);
        assert_eq!(GetActiveWindow(), hwnd);
        assert_eq!(GetFocus(), hwnd);
    }

    // 4. Verify cursor lock APIs.
    ctrl.set_cursor(123, 234);
    unsafe {
        let mut expected_pt = POINT { x: 123, y: 234 };
        assert_ne!(ClientToScreen(hwnd, &mut expected_pt), 0);

        let mut got_pt = POINT { x: 0, y: 0 };
        assert_ne!(GetCursorPos(&mut got_pt), 0);
        assert_eq!((got_pt.x, got_pt.y), (expected_pt.x, expected_pt.y));

        let msg_pos = GetMessagePos();
        assert_eq!((msg_pos & 0xFFFF) as u16 as i16 as i32, expected_pt.x);
        assert_eq!(
            ((msg_pos >> 16) & 0xFFFF) as u16 as i16 as i32,
            expected_pt.y
        );

        assert_ne!(SetCursorPos(0, 0), 0);
        assert_ne!(ClipCursor(null()), 0);

        let mut client_rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        assert_ne!(GetClientRect(hwnd, &mut client_rc), 0);
        let mut tl = POINT {
            x: client_rc.left,
            y: client_rc.top,
        };
        let mut br = POINT {
            x: client_rc.right,
            y: client_rc.bottom,
        };
        assert_ne!(ClientToScreen(hwnd, &mut tl), 0);
        assert_ne!(ClientToScreen(hwnd, &mut br), 0);

        let mut clip_rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        assert_ne!(GetClipCursor(&mut clip_rc), 0);
        assert_eq!(
            (clip_rc.left, clip_rc.top, clip_rc.right, clip_rc.bottom),
            (tl.x, tl.y, br.x, br.y)
        );
    }

    // 5. Verify key & mouse state detours.
    ctrl.set_mouse_button("left", true).unwrap();
    ctrl.set_key(0x57, true); // 'W'
    unsafe {
        assert_eq!(GetAsyncKeyState(0x01), 0x8001u16 as i16);
        assert_eq!(GetAsyncKeyState(0x02), 0);
        assert_eq!(GetAsyncKeyState(0x57), 0x8001u16 as i16);

        assert_eq!(GetKeyState(0x57), 0x8000u16 as i16);
        assert_eq!(GetKeyState(0x41), 0);

        let mut kb = [0u8; 256];
        assert_ne!(GetKeyboardState(kb.as_mut_ptr()), 0);
        assert_eq!(kb[0x01], 0x80);
        assert_eq!(kb[0x02], 0x00);
        assert_eq!(kb[0x57], 0x80);
        assert_eq!(kb[0x41], 0x00);
    }

    ctrl.release_all();
    unsafe {
        assert_eq!(GetAsyncKeyState(0x01), 0);
        assert_eq!(GetAsyncKeyState(0x57), 0);
    }

    // 6. Verify WndProc focus-loss swallowing and physical mouse-move filtering.
    unsafe {
        SendMessageW(hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0);
        SendMessageW(hwnd, WM_ACTIVATEAPP, 0, 0);
        SendMessageW(hwnd, WM_KILLFOCUS, 0, 0);
        SendMessageW(hwnd, WM_CAPTURECHANGED, 0, 0);

        let matching_lparam = ((234u32 << 16) | 123u32) as usize as isize;
        let mismatch_lparam = ((50u32 << 16) | 60u32) as usize as isize;

        // Before mark_synthetic_window(), all mouse moves are suppressed.
        SendMessageW(hwnd, WM_MOUSEMOVE, 0, matching_lparam);
        SendMessageW(hwnd, WM_NCMOUSEMOVE, 0, matching_lparam);
        assert_eq!(SEEN_ACTIVATE_INACTIVE.load(Ordering::SeqCst), 0);
        assert_eq!(SEEN_ACTIVATEAPP_FALSE.load(Ordering::SeqCst), 0);
        assert_eq!(SEEN_KILLFOCUS.load(Ordering::SeqCst), 0);
        assert_eq!(SEEN_CAPTURECHANGED.load(Ordering::SeqCst), 0);
        assert_eq!(SEEN_MOUSEMOVE.load(Ordering::SeqCst), 0);
        assert_eq!(SEEN_NCMOUSEMOVE.load(Ordering::SeqCst), 0);

        // After mark_synthetic_window(), exact virtual coords pass; mismatching & NC remain blocked.
        ctrl.mark_synthetic_window();
        SendMessageW(hwnd, WM_MOUSEMOVE, 0, mismatch_lparam);
        SendMessageW(hwnd, WM_NCMOUSEMOVE, 0, matching_lparam);
        assert_eq!(SEEN_MOUSEMOVE.load(Ordering::SeqCst), 0);
        assert_eq!(SEEN_NCMOUSEMOVE.load(Ordering::SeqCst), 0);

        SendMessageW(hwnd, WM_MOUSEMOVE, 0, matching_lparam);
        assert_eq!(SEEN_MOUSEMOVE.load(Ordering::SeqCst), 1);

        // 6b. Verify WindowFromPoint spoof returns bound hwnd even though window is hidden.
        let mut expected_pt = POINT { x: 123, y: 234 };
        assert_ne!(ClientToScreen(hwnd, &mut expected_pt), 0);
        assert_eq!(WindowFromPoint(expected_pt), hwnd);

        // 6c. Verify synthetic Raw Input mouse (ODRM) via GetRawInputData.
        let raw_mouse_lp = ctrl
            .push_raw_mouse(MOUSE_MOVE_RELATIVE, RI_MOUSE_LEFT_BUTTON_DOWN, 0, 12, -7)
            .expect("push_raw_mouse");
        let mut sz: u32 = 0;
        assert_eq!(
            GetRawInputData(raw_mouse_lp as *mut std::ffi::c_void, 0x1000_0003, null_mut(), &mut sz, 24),
            0
        );
        assert_eq!(sz, 48);
        let mut buf = [0u8; 48];
        let written = GetRawInputData(
            raw_mouse_lp as *mut std::ffi::c_void,
            0x1000_0003,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut sz,
            24,
        );
        assert_eq!(written, 48);
        let dw_type = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let btn_flags = u16::from_ne_bytes([buf[28], buf[29]]);
        let last_x = i32::from_ne_bytes([buf[36], buf[37], buf[38], buf[39]]);
        let last_y = i32::from_ne_bytes([buf[40], buf[41], buf[42], buf[43]]);
        assert_eq!(dw_type, 0); // RIM_TYPEMOUSE
        assert_eq!(btn_flags, RI_MOUSE_LEFT_BUTTON_DOWN);
        assert_eq!((last_x, last_y), (12, -7));

        // 6d. Verify SetWindowsHookExW(WH_MOUSE_LL) capture + WM_OPENDIVE_LL_DISPATCH replay.
        let hh = SetWindowsHookExW(WH_MOUSE_LL, Some(test_ll_mouse_proc), null_mut(), 0);
        assert!(!hh.is_null(), "SetWindowsHookExW(WH_MOUSE_LL) failed");
        ctrl.dispatch_ll_mouse(WM_LBUTTONDOWN, expected_pt.x, expected_pt.y, 0);
        let ll_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < ll_deadline && SEEN_LL_MOUSE_EVENTS.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(SEEN_LL_MOUSE_EVENTS.load(Ordering::SeqCst), 1);
        assert_ne!(UnhookWindowsHookEx(hh), 0);
    }

    // 7. Detach and verify DLL unloads cleanly and restores original WndProc.
    ctrl.detach();
    let post_status = ctrl.status();
    assert!(post_status.detached);
    assert_eq!(post_status.hook_status, HOOK_STATUS_UNLOADED);

    // Wait briefly for FreeLibraryAndExitThread to finish unmapping the DLL module.
    let dll_name_w = encode_wide("opendive_hook.dll");
    let unload_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < unload_deadline {
        if unsafe { GetModuleHandleW(dll_name_w.as_ptr()) }.is_null() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        unsafe { GetModuleHandleW(dll_name_w.as_ptr()) }.is_null(),
        "opendive_hook.dll should have cleanly unloaded via FreeLibraryAndExitThread"
    );

    // Original WndProc should now receive WM_KILLFOCUS normally.
    unsafe {
        SendMessageW(hwnd, WM_KILLFOCUS, 0, 0);
    }
    assert_eq!(SEEN_KILLFOCUS.load(Ordering::SeqCst), 1);

    // 8. Tear down test window cleanly.
    unsafe {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
    ui_thread.join().expect("ui_thread join");
}
