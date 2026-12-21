//! OpenDive user-mode background window hook DLL (`opendive_hook.dll`).
//!
//! Strictly user-mode, reversible hooks driven by lock-free shared memory
//! (`Local\OpenDiveBgPid_<pid>`) provided by `opendive-bg-ipc`.

mod hooks;
mod wndproc;

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use opendive_bg_ipc::{
    now_unix_ms, SharedBgState, SharedMapping, DEFAULT_HEARTBEAT_MAX_AGE_MS, FLAG_UNBIND_REQUESTED,
    HOOK_BIT_WNDPROC_SUBCLASS, HOOK_STATUS_ERROR, HOOK_STATUS_READY, HOOK_STATUS_UNLOADED,
};
use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HMODULE, HWND};
use windows_sys::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, FreeLibraryAndExitThread,
};
use windows_sys::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows_sys::Win32::System::Threading::{CreateThread, GetCurrentProcessId};
use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;

static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static SHARED_STATE_PTR: AtomicPtr<SharedBgState> = AtomicPtr::new(null_mut());
static HOOKS_LIVE: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// RAII guard tracking threads currently inside any hook detour or subclassed WndProc.
pub(crate) struct InFlightGuard;

impl InFlightGuard {
    #[inline]
    pub(crate) fn enter() -> Self {
        IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for InFlightGuard {
    #[inline]
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::Release);
    }
}

/// Returns the mapped [`SharedBgState`] if hooks are live, `flag` is enabled,
/// unbind has not been requested, and the host heartbeat is fresh.
#[inline]
pub(crate) fn active_state_for(flag: u32) -> Option<&'static SharedBgState> {
    if !HOOKS_LIVE.load(Ordering::Acquire) {
        return None;
    }
    let ptr = SHARED_STATE_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    // Safety: `SHARED_STATE_PTR` remains valid until after `HOOKS_LIVE` is cleared,
    // hooks are removed, and all in-flight calls have drained.
    let state = unsafe { &*ptr };
    if state.is_active_with_flag(flag, now_unix_ms(), DEFAULT_HEARTBEAT_MAX_AGE_MS) {
        Some(state)
    } else {
        None
    }
}

/// Standard Win32 DLL entry point.
///
/// Only calls `DisableThreadLibraryCalls` and spawns a worker thread — never acquires
/// locks or installs hooks under the Windows loader lock.
#[no_mangle]
#[allow(non_snake_case)]
pub unsafe extern "system" fn DllMain(
    hinst: HMODULE,
    reason: u32,
    _reserved: *mut c_void,
) -> BOOL {
    match reason {
        DLL_PROCESS_ATTACH => {
            DisableThreadLibraryCalls(hinst);
            if !WORKER_STARTED.swap(true, Ordering::AcqRel) {
                let thread = CreateThread(
                    null(),
                    0,
                    Some(worker_thread_entry),
                    hinst as *const c_void,
                    0,
                    null_mut(),
                );
                if thread.is_null() {
                    WORKER_STARTED.store(false, Ordering::Release);
                    return 0;
                }
                CloseHandle(thread);
            }
            1
        }
        DLL_PROCESS_DETACH => 1,
        _ => 1,
    }
}

unsafe extern "system" fn worker_thread_entry(param: *mut c_void) -> u32 {
    let hinst = param as HMODULE;
    // Run the full lifecycle in an inner function so every Rust RAII value
    // (SharedMapping, Vecs, etc.) is dropped BEFORE FreeLibraryAndExitThread.
    let early_exit = std::panic::catch_unwind(run_worker).unwrap_or(true);
    if early_exit {
        // Brief grace delay so CreateRemoteThread(LoadLibraryW) finishes returning cleanly.
        std::thread::sleep(Duration::from_millis(50));
    }
    FreeLibraryAndExitThread(hinst, 0);
}

/// Returns `true` if exiting early (before entering the steady-state watchdog loop).
fn run_worker() -> bool {
    let pid = unsafe { GetCurrentProcessId() };
    let mapping = match SharedMapping::open_for_pid(pid) {
        Ok(m) => m,
        Err(_) => return true,
    };

    let state = mapping.state();
    if !state.validate_header() {
        state
            .hook_status
            .store(HOOK_STATUS_ERROR, Ordering::Release);
        return true;
    }

    let bound_hwnd = state.bound_hwnd.load(Ordering::Acquire) as HWND;
    if bound_hwnd.is_null() || unsafe { IsWindow(bound_hwnd) } == 0 {
        state
            .hook_status
            .store(HOOK_STATUS_ERROR, Ordering::Release);
        return true;
    }

    SHARED_STATE_PTR.store(mapping.as_ptr(), Ordering::Release);
    HOOKS_LIVE.store(true, Ordering::Release);

    let (installed_hooks, api_mask) = hooks::install_all();
    if api_mask == 0 {
        HOOKS_LIVE.store(false, Ordering::Release);
        installed_hooks.uninstall();
        SHARED_STATE_PTR.store(null_mut(), Ordering::Release);
        state
            .hook_status
            .store(HOOK_STATUS_ERROR, Ordering::Release);
        return true;
    }

    let wndproc_installed = wndproc::install(bound_hwnd);
    let total_mask = api_mask
        | if wndproc_installed {
            HOOK_BIT_WNDPROC_SUBCLASS
        } else {
            0
        };

    state
        .active_hooks_mask
        .store(total_mask, Ordering::Release);
    state
        .hook_status
        .store(HOOK_STATUS_READY, Ordering::Release);

    // Watchdog loop: polls every 100ms for unbind request, window closure, or stale heartbeat.
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let flags = state.flags.load(Ordering::Acquire);
        let unbind_requested = (flags & FLAG_UNBIND_REQUESTED) != 0;
        let window_alive = unsafe { IsWindow(bound_hwnd) != 0 };
        let heartbeat_fresh = state.is_heartbeat_fresh(now_unix_ms(), DEFAULT_HEARTBEAT_MAX_AGE_MS);

        if unbind_requested || !window_alive || !heartbeat_fresh {
            break;
        }
    }

    // Clean teardown sequence:
    // 1. Stop intercepting immediately so any in-flight call falls through.
    HOOKS_LIVE.store(false, Ordering::Release);

    // 2. Restore subclassed WndProc before removing API hooks.
    wndproc::uninstall();

    // 3. Disable and remove all MinHook inline detours.
    installed_hooks.uninstall();

    // 4. Drain in-flight calls and allow threads returning from detours to exit our code pages.
    let drain_deadline = Instant::now() + Duration::from_millis(250);
    while IN_FLIGHT.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(30));

    // 5. Publish unloaded state and drop mapping before FreeLibraryAndExitThread.
    SHARED_STATE_PTR.store(null_mut(), Ordering::Release);
    state.active_hooks_mask.store(0, Ordering::Release);
    state
        .hook_status
        .store(HOOK_STATUS_UNLOADED, Ordering::Release);
    drop(mapping);

    false
}
