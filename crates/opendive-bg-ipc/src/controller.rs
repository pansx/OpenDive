//! Safe host-side controller and Win32 DLL injector for OpenDive background hooks.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HWND, RECT, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, IsWow64Process, IsWow64Process2, OpenProcess,
    WaitForSingleObject, PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowThreadProcessId, IsWindow, PostMessageW, WA_ACTIVE, WM_ACTIVATE,
    WM_ACTIVATEAPP, WM_SETFOCUS,
};

use crate::protocol::{
    encode_wide_nul, now_unix_ms, SharedMapping, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT,
    DEFAULT_HEARTBEAT_MAX_AGE_MS, FLAG_ACTIVE, FLAG_UNBIND_REQUESTED, HOOK_STATUS_ERROR,
    HOOK_STATUS_READY, HOOK_STATUS_UNLOADED, WM_OPENDIVE_LL_DISPATCH,
};

const ATTACH_READY_TIMEOUT: Duration = Duration::from_millis(3_000);
const DETACH_UNLOAD_TIMEOUT: Duration = Duration::from_millis(600);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// RAII wrapper for a Win32 `HANDLE`.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

/// Point-in-time status snapshot returned by [`BgHookController::status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BgHookStatus {
    pub hwnd: usize,
    pub pid: u32,
    pub flags: u32,
    pub hook_status: u32,
    pub active_hooks_mask: u32,
    pub virt_client_x: i32,
    pub virt_client_y: i32,
    pub client_w: i32,
    pub client_h: i32,
    pub mouse_buttons: u32,
    pub heartbeat_ms: u64,
    pub synthetic_msg_seq: u32,
    pub is_ready: bool,
    pub is_heartbeat_fresh: bool,
    pub detached: bool,
}

/// Manages one bound target window, its shared-memory mapping, injected hook DLL,
/// and background heartbeat thread.
pub struct BgHookController {
    hwnd: usize,
    pid: u32,
    mapping: Option<Arc<SharedMapping>>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    heartbeat_thread: Option<JoinHandle<()>>,
}

impl BgHookController {
    /// Checks whether the target process `pid` is 64-bit.
    ///
    /// Uses `IsWow64Process2` with a fallback to `IsWow64Process` so the host can
    /// reject architecture mismatches before touching remote process memory.
    pub fn is_process_64bit(pid: u32) -> Result<bool, String> {
        if pid == 0 {
            return Err("Invalid PID 0".to_string());
        }

        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let proc_handle = OwnedHandle::new(handle).ok_or_else(|| {
            let err = unsafe { GetLastError() };
            format!(
                "OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, pid={pid}) failed: Win32 error {err}"
            )
        })?;

        let mut process_machine: u16 = IMAGE_FILE_MACHINE_UNKNOWN;
        let mut native_machine: u16 = IMAGE_FILE_MACHINE_UNKNOWN;
        let ok2 = unsafe {
            IsWow64Process2(proc_handle.raw(), &mut process_machine, &mut native_machine)
        };
        if ok2 != 0 {
            if process_machine == IMAGE_FILE_MACHINE_UNKNOWN {
                // Process is not running under WOW64; it matches native OS architecture.
                return Ok(native_machine == IMAGE_FILE_MACHINE_AMD64
                    || native_machine == IMAGE_FILE_MACHINE_ARM64);
            }
            // Running under WOW64 emulation (32-bit x86 on 64-bit Windows).
            return Ok(false);
        }

        // Fallback to IsWow64Process.
        let mut is_wow64: i32 = 0;
        let ok1 = unsafe { IsWow64Process(proc_handle.raw(), &mut is_wow64) };
        if ok1 == 0 {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "IsWow64Process(pid={pid}) failed: Win32 error {err}"
            ));
        }

        if is_wow64 != 0 {
            Ok(false)
        } else {
            Ok(cfg!(target_pointer_width = "64"))
        }
    }

    /// Attaches the background hook DLL to `hwnd` with the requested feature `flags`.
    ///
    /// Steps performed:
    /// 1. Validates `IsWindow(hwnd)` and resolves owning `pid`.
    /// 2. Verifies target process architecture matches this binary.
    /// 3. Verifies `dll_path` exists and creates `Local\OpenDiveBgPid_<pid>`.
    /// 4. Initializes [`crate::SharedBgState`] with `FLAG_ACTIVE | flags` and a fresh heartbeat.
    /// 5. Injects `dll_path` via `OpenProcess` + `VirtualAllocEx` + `WriteProcessMemory` +
    ///    `CreateRemoteThread(LoadLibraryW)`.
    /// 6. Waits up to 3000ms for `hook_status == HOOK_STATUS_READY`.
    /// Attaches to `hwnd` and starts with `FLAG_ACTIVE` enabled (immediately locking input).
    pub fn attach(hwnd: usize, dll_path: &Path, flags: u32) -> Result<Self, String> {
        Self::attach_internal(hwnd, dll_path, flags, true)
    }

    /// Attaches to `hwnd` in passive standby mode (`FLAG_ACTIVE` cleared) so the target window's
    /// native mouse/keyboard input remains completely unlocked until [`Self::set_active(true)`] is called.
    pub fn attach_standby(hwnd: usize, dll_path: &Path, flags: u32) -> Result<Self, String> {
        Self::attach_internal(hwnd, dll_path, flags, false)
    }

    fn attach_internal(
        hwnd: usize,
        dll_path: &Path,
        flags: u32,
        start_active: bool,
    ) -> Result<Self, String> {
        if hwnd == 0 || unsafe { IsWindow(hwnd as HWND) } == 0 {
            return Err(format!("Target HWND {hwnd:#x} is not a valid window"));
        }

        let mut pid: u32 = 0;
        let tid = unsafe { GetWindowThreadProcessId(hwnd as HWND, &mut pid) };
        if tid == 0 || pid == 0 {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "GetWindowThreadProcessId({hwnd:#x}) failed: Win32 error {err}"
            ));
        }

        let target_is_64bit = Self::is_process_64bit(pid)?;
        let host_is_64bit = cfg!(target_pointer_width = "64");
        if target_is_64bit != host_is_64bit {
            return Err(format!(
                "Architecture mismatch for PID {pid}: target is {}-bit, host is {}-bit",
                if target_is_64bit { 64 } else { 32 },
                if host_is_64bit { 64 } else { 32 }
            ));
        }

        if !dll_path.exists() || !dll_path.is_file() {
            return Err(format!(
                "Hook DLL does not exist: {}",
                dll_path.display()
            ));
        }
        let abs_dll = normalize_dll_path(dll_path)?;

        let (client_w, client_h) = query_client_size(hwnd as HWND);

        let mut mapping = SharedMapping::create_for_pid(pid)?;
        let base_flags = flags & !FLAG_UNBIND_REQUESTED;
        let effective_flags = if start_active {
            FLAG_ACTIVE | base_flags
        } else {
            base_flags & !FLAG_ACTIVE
        };
        mapping
            .state_mut()
            .init(hwnd as u64, pid, client_w, client_h, effective_flags);
        mapping.state().touch_heartbeat();

        let mapping = Arc::new(mapping);

        // Inject DLL into the target process.
        if let Err(err) = inject_dll_load_library_w(pid, &abs_dll) {
            mapping
                .state()
                .flags
                .fetch_or(FLAG_UNBIND_REQUESTED, Ordering::AcqRel);
            mapping
                .state()
                .flags
                .fetch_and(!FLAG_ACTIVE, Ordering::AcqRel);
            return Err(err);
        }

        // Wait up to 3000ms for DLL worker thread to finish installing hooks.
        let deadline = Instant::now() + ATTACH_READY_TIMEOUT;
        loop {
            mapping.state().touch_heartbeat();
            let status = mapping.state().hook_status.load(Ordering::Acquire);
            match status {
                HOOK_STATUS_READY => break,
                HOOK_STATUS_ERROR => {
                    mapping
                        .state()
                        .flags
                        .fetch_or(FLAG_UNBIND_REQUESTED, Ordering::AcqRel);
                    mapping
                        .state()
                        .flags
                        .fetch_and(!FLAG_ACTIVE, Ordering::AcqRel);
                    return Err(format!(
                        "Hook DLL reported HOOK_STATUS_ERROR while attaching to PID {pid} (HWND {hwnd:#x})"
                    ));
                }
                HOOK_STATUS_UNLOADED => {
                    return Err(format!(
                        "Hook DLL unloaded unexpectedly during attach to PID {pid} (HWND {hwnd:#x})"
                    ));
                }
                _ => {}
            }

            if Instant::now() >= deadline {
                mapping
                    .state()
                    .flags
                    .fetch_or(FLAG_UNBIND_REQUESTED, Ordering::AcqRel);
                mapping
                    .state()
                    .flags
                    .fetch_and(!FLAG_ACTIVE, Ordering::AcqRel);
                return Err(format!(
                    "Timed out after {}ms waiting for hook DLL to report HOOK_STATUS_READY (pid={pid}, last_status={status:#x})",
                    ATTACH_READY_TIMEOUT.as_millis()
                ));
            }
            thread::sleep(POLL_INTERVAL);
        }

        // Start lightweight heartbeat thread (updates every 500ms, wakes immediately on detach).
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let hb_mapping = Arc::clone(&mapping);
        let hb_stop = Arc::clone(&stop_signal);
        let heartbeat_thread = thread::Builder::new()
            .name(format!("opendive-bg-hb-{pid}"))
            .spawn(move || {
                let (lock, cvar) = &*hb_stop;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    hb_mapping.state().touch_heartbeat();
                    let (guard, _) = cvar
                        .wait_timeout(stopped, HEARTBEAT_INTERVAL)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                }
            })
            .map_err(|e| format!("Failed to spawn heartbeat thread: {e}"))?;

        Ok(Self {
            hwnd,
            pid,
            mapping: Some(mapping),
            stop_signal,
            heartbeat_thread: Some(heartbeat_thread),
        })
    }

    /// Returns the bound target window handle.
    #[inline]
    pub fn hwnd(&self) -> usize {
        self.hwnd
    }

    /// Returns the bound target process ID.
    #[inline]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Updates virtual client-space cursor coordinates `(cx, cy)`.
    pub fn set_cursor(&self, cx: i32, cy: i32) {
        if let Some(m) = &self.mapping {
            m.state().set_cursor(cx, cy);
        }
    }

    /// Updates cached client area size `(w, h)`.
    pub fn set_client_size(&self, w: i32, h: i32) {
        if let Some(m) = &self.mapping {
            m.state().set_client_size(w, h);
        }
    }

    /// Sets or clears a virtual mouse button by name (`"left"`, `"right"`, `"middle"`).
    pub fn set_mouse_button(&self, button: &str, down: bool) -> Result<(), String> {
        let bit = parse_mouse_button(button)?;
        if let Some(m) = &self.mapping {
            m.state().set_mouse_btn(bit, down);
        }
        Ok(())
    }

    /// Sets or clears a virtual keyboard key by Win32 virtual-key code (`0..256`).
    pub fn set_key(&self, vk: u16, down: bool) {
        if let Some(m) = &self.mapping {
            m.state().set_key(vk, down);
        }
    }

    /// Enqueues a synthetic Raw Input keyboard event into shared memory and returns the tagged
    /// synthetic `HRAWINPUT` (`LPARAM`) for `PostMessageW(hwnd, WM_INPUT, 0, lparam)`.
    pub fn push_raw_key(&self, vk: u16, scan_code: u16, extended: bool, key_up: bool) -> Option<isize> {
        self.mapping
            .as_ref()
            .map(|m| m.state().push_raw_key(vk, scan_code, extended, key_up))
    }

    /// Updates the deepest active child HWND targeted for `WindowFromPoint` / `GetFocus` spoofing.
    pub fn set_focused_child(&self, child_hwnd: usize) {
        if let Some(m) = &self.mapping {
            m.state().set_focused_child(child_hwnd as u64);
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
    ) -> Option<isize> {
        self.mapping.as_ref().map(|m| {
            m.state()
                .push_raw_mouse(us_flags, us_button_flags, us_button_data, last_x, last_y)
        })
    }

    /// Enqueues a synthetic `WH_MOUSE_LL` event and posts `WM_OPENDIVE_LL_DISPATCH` so the
    /// target UI thread invokes any captured `WH_MOUSE_LL` hook procedures.
    pub fn dispatch_ll_mouse(&self, wm_msg: u32, screen_x: i32, screen_y: i32, mouse_data: u32) {
        if let Some(m) = &self.mapping {
            let idx = m.state().push_ll_mouse(wm_msg, screen_x, screen_y, mouse_data);
            let hwnd = self.hwnd as HWND;
            if !hwnd.is_null() && unsafe { IsWindow(hwnd) } != 0 {
                unsafe {
                    PostMessageW(hwnd, WM_OPENDIVE_LL_DISPATCH, idx, 0);
                }
            }
        }
    }

    /// Enqueues a synthetic `WH_KEYBOARD_LL` event and posts `WM_OPENDIVE_LL_DISPATCH` so the
    /// target UI thread invokes any captured `WH_KEYBOARD_LL` hook procedures.
    pub fn dispatch_ll_key(&self, wm_msg: u32, vk: u16, scan_code: u16, flags: u32) {
        if let Some(m) = &self.mapping {
            let idx = m.state().push_ll_key(wm_msg, vk, scan_code, flags);
            let hwnd = self.hwnd as HWND;
            if !hwnd.is_null() && unsafe { IsWindow(hwnd) } != 0 {
                unsafe {
                    PostMessageW(hwnd, WM_OPENDIVE_LL_DISPATCH, idx, 0);
                }
            }
        }
    }

    /// Releases all virtually held keys and mouse buttons.
    pub fn release_all(&self) {
        if let Some(m) = &self.mapping {
            m.state().release_all_inputs();
        }
    }

    /// Marks a synthetic input window by incrementing `synthetic_msg_seq`.
    ///
    /// Call immediately before sending synthetic `PostMessageW(WM_MOUSEMOVE, ...)` so the
    /// subclassed `WndProc` distinguishes host-injected mouse moves from physical mouse motion.
    pub fn mark_synthetic_window(&self) -> u32 {
        if let Some(m) = &self.mapping {
            m.state().bump_synthetic_msg_seq()
        } else {
            0
        }
    }

    /// Updates feature flags while preserving the current `FLAG_ACTIVE` state and without triggering unbind.
    pub fn set_flags(&self, flags: u32) {
        if let Some(m) = &self.mapping {
            let cur_active = m.state().flags.load(Ordering::Acquire) & FLAG_ACTIVE;
            let clean = cur_active | (flags & !(FLAG_UNBIND_REQUESTED | FLAG_ACTIVE));
            m.state().flags.store(clean, Ordering::Release);
        }
    }

    /// Enables or disables input/focus interception (`FLAG_ACTIVE`).
    ///
    /// When set to `false`, releases all virtual keys/buttons and clears `FLAG_ACTIVE` so every
    /// hook detour and subclassed `WndProc` transparently passes through to native Win32 input.
    /// When transitioning from `false` to `true`, posts non-activating focus wakeup messages so
    /// backgrounded games resume accepting synthetic input immediately.
    pub fn set_active(&self, active: bool) {
        if let Some(m) = &self.mapping {
            let state = m.state();
            if active {
                let prev = state.flags.fetch_or(FLAG_ACTIVE, Ordering::AcqRel);
                if (prev & FLAG_ACTIVE) == 0 {
                    let hwnd = self.hwnd as HWND;
                    if !hwnd.is_null() && unsafe { IsWindow(hwnd) } != 0 {
                        unsafe {
                            PostMessageW(hwnd, WM_ACTIVATEAPP, 1, 0);
                            PostMessageW(hwnd, WM_ACTIVATE, WA_ACTIVE as usize, 0);
                            PostMessageW(hwnd, WM_SETFOCUS, 0, 0);
                        }
                    }
                    let ch = state.focused_child() as HWND;
                    if !ch.is_null() && ch != hwnd && unsafe { IsWindow(ch) } != 0 {
                        unsafe {
                            PostMessageW(ch, WM_SETFOCUS, 0, 0);
                        }
                    }
                }
            } else {
                state.release_all_inputs();
                state.flags.fetch_and(!FLAG_ACTIVE, Ordering::AcqRel);
            }
        }
    }

    /// Returns `true` if `FLAG_ACTIVE` is currently set (input/focus interception engaged).
    pub fn is_active(&self) -> bool {
        self.mapping
            .as_ref()
            .map(|m| (m.state().flags.load(Ordering::Acquire) & FLAG_ACTIVE) != 0)
            .unwrap_or(false)
    }

    /// Returns a point-in-time snapshot of the hook controller and shared state.
    pub fn status(&self) -> BgHookStatus {
        if let Some(m) = &self.mapping {
            let s = m.state();
            let now = now_unix_ms();
            let hook_status = s.hook_status.load(Ordering::Acquire);
            BgHookStatus {
                hwnd: self.hwnd,
                pid: self.pid,
                flags: s.flags.load(Ordering::Acquire),
                hook_status,
                active_hooks_mask: s.active_hooks_mask.load(Ordering::Acquire),
                virt_client_x: s.virt_client_x.load(Ordering::Acquire),
                virt_client_y: s.virt_client_y.load(Ordering::Acquire),
                client_w: s.client_w.load(Ordering::Acquire),
                client_h: s.client_h.load(Ordering::Acquire),
                mouse_buttons: s.mouse_buttons.load(Ordering::Acquire),
                heartbeat_ms: s.heartbeat_ms.load(Ordering::Acquire),
                synthetic_msg_seq: s.synthetic_msg_seq.load(Ordering::Acquire),
                is_ready: hook_status == HOOK_STATUS_READY,
                is_heartbeat_fresh: s.is_heartbeat_fresh(now, DEFAULT_HEARTBEAT_MAX_AGE_MS),
                detached: false,
            }
        } else {
            BgHookStatus {
                hwnd: self.hwnd,
                pid: self.pid,
                flags: 0,
                hook_status: HOOK_STATUS_UNLOADED,
                active_hooks_mask: 0,
                virt_client_x: 0,
                virt_client_y: 0,
                client_w: 0,
                client_h: 0,
                mouse_buttons: 0,
                heartbeat_ms: 0,
                synthetic_msg_seq: 0,
                is_ready: false,
                is_heartbeat_fresh: false,
                detached: true,
            }
        }
    }

    /// Cleanly stops the heartbeat thread, requests DLL unbind, waits up to 600ms for
    /// `HOOK_STATUS_UNLOADED`, and closes the shared-memory mapping handle.
    ///
    /// Safe to call multiple times; also invoked automatically on [`Drop`].
    pub fn detach(&mut self) {
        // 1. Signal and join the heartbeat thread.
        {
            let (lock, cvar) = &*self.stop_signal;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.heartbeat_thread.take() {
            let _ = handle.join();
        }

        // 2. Request DLL unload and wait briefly for confirmation before closing mapping.
        if let Some(mapping) = self.mapping.take() {
            let state = mapping.state();
            state.release_all_inputs();
            state
                .flags
                .fetch_or(FLAG_UNBIND_REQUESTED, Ordering::AcqRel);
            state.flags.fetch_and(!FLAG_ACTIVE, Ordering::AcqRel);

            let deadline = Instant::now() + DETACH_UNLOAD_TIMEOUT;
            while Instant::now() < deadline {
                if state.hook_status.load(Ordering::Acquire) == HOOK_STATUS_UNLOADED {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
            // `mapping` drops here, unmapping view and closing HANDLE.
        }
    }
}

impl Drop for BgHookController {
    fn drop(&mut self) {
        self.detach();
    }
}

fn parse_mouse_button(button: &str) -> Result<u32, String> {
    match button.trim().to_ascii_lowercase().as_str() {
        "left" | "l" | "lbutton" | "primary" => Ok(BTN_LEFT),
        "right" | "r" | "rbutton" | "secondary" => Ok(BTN_RIGHT),
        "middle" | "m" | "mbutton" => Ok(BTN_MIDDLE),
        other => Err(format!("Unsupported mouse button: '{other}'")),
    }
}

fn query_client_size(hwnd: HWND) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetClientRect(hwnd, &mut rc) } != 0 {
        ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
    } else {
        (0, 0)
    }
}

fn normalize_dll_path(dll_path: &Path) -> Result<PathBuf, String> {
    let canon = std::fs::canonicalize(dll_path)
        .map_err(|e| format!("Failed to canonicalize DLL path {}: {e}", dll_path.display()))?;
    let s = canon.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        if !stripped.starts_with("UNC\\") && stripped.len() < 248 {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(canon)
}

fn inject_dll_load_library_w(pid: u32, dll_path: &Path) -> Result<(), String> {
    let access = PROCESS_CREATE_THREAD
        | PROCESS_QUERY_INFORMATION
        | PROCESS_VM_OPERATION
        | PROCESS_VM_WRITE
        | PROCESS_VM_READ;
    let hproc = OwnedHandle::new(unsafe { OpenProcess(access, 0, pid) }).ok_or_else(|| {
        let err = unsafe { GetLastError() };
        format!("OpenProcess(pid={pid}) for injection failed: Win32 error {err}")
    })?;

    let wide_path = encode_wide_nul(&dll_path.to_string_lossy());
    let byte_len = wide_path.len() * std::mem::size_of::<u16>();

    let remote_buf = unsafe {
        VirtualAllocEx(
            hproc.raw(),
            null(),
            byte_len,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote_buf.is_null() {
        let err = unsafe { GetLastError() };
        return Err(format!(
            "VirtualAllocEx(pid={pid}, bytes={byte_len}) failed: Win32 error {err}"
        ));
    }

    let mut written: usize = 0;
    let write_ok = unsafe {
        WriteProcessMemory(
            hproc.raw(),
            remote_buf,
            wide_path.as_ptr() as *const c_void,
            byte_len,
            &mut written,
        )
    };
    if write_ok == 0 || written != byte_len {
        let err = unsafe { GetLastError() };
        unsafe {
            VirtualFreeEx(hproc.raw(), remote_buf, 0, MEM_RELEASE);
        }
        return Err(format!(
            "WriteProcessMemory(pid={pid}) failed: Win32 error {err} (wrote {written}/{byte_len})"
        ));
    }

    let kernel32_wide = encode_wide_nul("kernel32.dll");
    let hkernel32 = unsafe { GetModuleHandleW(kernel32_wide.as_ptr()) };
    if hkernel32.is_null() {
        let err = unsafe { GetLastError() };
        unsafe {
            VirtualFreeEx(hproc.raw(), remote_buf, 0, MEM_RELEASE);
        }
        return Err(format!("GetModuleHandleW(kernel32.dll) failed: Win32 error {err}"));
    }

    let load_lib_proc = unsafe { GetProcAddress(hkernel32, c"LoadLibraryW".as_ptr() as *const u8) };
    let load_lib_fn = match load_lib_proc {
        Some(f) => f,
        None => {
            let err = unsafe { GetLastError() };
            unsafe {
                VirtualFreeEx(hproc.raw(), remote_buf, 0, MEM_RELEASE);
            }
            return Err(format!("GetProcAddress(LoadLibraryW) failed: Win32 error {err}"));
        }
    };

    // Safety: LoadLibraryW has ABI `extern "system" fn(*mut c_void) -> HMODULE` which
    // matches Win32 `LPTHREAD_START_ROUTINE` (`extern "system" fn(*mut c_void) -> u32`)
    // for the standard CreateRemoteThread(LoadLibraryW) idiom on Windows x64/x86.
    let start_routine: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(load_lib_fn) };

    let remote_thread = OwnedHandle::new(unsafe {
        CreateRemoteThread(
            hproc.raw(),
            null(),
            0,
            Some(start_routine),
            remote_buf,
            0,
            null_mut(),
        )
    });

    let remote_thread = match remote_thread {
        Some(t) => t,
        None => {
            let err = unsafe { GetLastError() };
            unsafe {
                VirtualFreeEx(hproc.raw(), remote_buf, 0, MEM_RELEASE);
            }
            return Err(format!(
                "CreateRemoteThread(LoadLibraryW, pid={pid}) failed: Win32 error {err}"
            ));
        }
    };

    let wait_rc = unsafe {
        WaitForSingleObject(
            remote_thread.raw(),
            ATTACH_READY_TIMEOUT.as_millis() as u32,
        )
    };
    if wait_rc == WAIT_OBJECT_0 {
        let mut exit_code: u32 = 0;
        let _ = unsafe { GetExitCodeThread(remote_thread.raw(), &mut exit_code) };
        unsafe {
            VirtualFreeEx(hproc.raw(), remote_buf, 0, MEM_RELEASE);
        }
        // Note: on 64-bit Windows, GetExitCodeThread only returns the low 32 bits of HMODULE;
        // an HMODULE aligned to 4GB has low 32 bits == 0 even on success, so we rely on
        // shared memory `hook_status` to definitively verify load success.
        let _ = exit_code;
        Ok(())
    } else {
        // Do not free remote_buf if the remote LoadLibraryW thread is still running.
        Err(format!(
            "CreateRemoteThread(LoadLibraryW, pid={pid}) did not finish within {}ms (wait_rc={wait_rc:#x})",
            ATTACH_READY_TIMEOUT.as_millis()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_arch_matches_host() {
        let pid = std::process::id();
        let is_64 = BgHookController::is_process_64bit(pid).expect("is_process_64bit(self)");
        assert_eq!(is_64, cfg!(target_pointer_width = "64"));
    }

    #[test]
    fn reject_invalid_pid_and_hwnd() {
        assert!(BgHookController::is_process_64bit(0).is_err());
        let res = BgHookController::attach(0, Path::new("nonexistent.dll"), 0);
        assert!(res.is_err());
    }

    #[test]
    fn mouse_button_parsing() {
        assert_eq!(parse_mouse_button("left").unwrap(), BTN_LEFT);
        assert_eq!(parse_mouse_button("RIGHT").unwrap(), BTN_RIGHT);
        assert_eq!(parse_mouse_button("Middle").unwrap(), BTN_MIDDLE);
        assert!(parse_mouse_button("xbutton9").is_err());
    }
}
