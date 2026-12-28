//! Top-level Win32 window enumeration (including process executable filename)
//! and per-conversation concurrent background target-binding state.

use crate::core::logx;
use crate::platform::win32;
use opendive_bg_ipc::{BgHookController, FLAGS_DEFAULT_ALL, FLAG_ACTIVE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

const OPENDIVE_PILL_CLASS: &str = "OpenDiveFloatingPill";
pub const DEFAULT_SESSION_KEY: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: usize,
    pub title: String,
    pub exe_name: String,
    pub class_name: String,
    pub pid: u32,
    pub client_w: i32,
    pub client_h: i32,
    pub is_minimized: bool,
    pub is_visible: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetBindMode {
    #[default]
    Desktop,
    /// Automatic background mode: tries `native_hook` first and falls back to `wgc_msg` if
    /// the target process cannot be hooked (e.g. 32-bit process or insufficient privileges).
    Auto,
    WgcMsg,
    NativeHook,
}

impl TargetBindMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetBindMode::Desktop => "desktop",
            TargetBindMode::Auto => "auto",
            TargetBindMode::WgcMsg => "wgc_msg",
            TargetBindMode::NativeHook => "native_hook",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "desktop" | "foreground" | "none" => Some(TargetBindMode::Desktop),
            "auto" | "background" | "bg" => Some(TargetBindMode::Auto),
            "wgc_msg" | "wgc" => Some(TargetBindMode::WgcMsg),
            "native_hook" | "hook" => Some(TargetBindMode::NativeHook),
            _ => None,
        }
    }

    pub fn effective_mode(&self) -> TargetBindMode {
        *self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundTarget {
    pub hwnd: usize,
    pub title: String,
    pub exe_name: String,
    pub class_name: String,
    pub pid: u32,
    pub client_w: i32,
    pub client_h: i32,
    pub mode: TargetBindMode,
}

/// Compact identity of a session's active target binding (`None` = foreground desktop).
/// Used to detect live foreground/background/mode/window changes on user input or auto-reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetBindingKey {
    pub hwnd: usize,
    pub mode: TargetBindMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedTarget {
    hwnd: usize,
    pid: u32,
    exe_name: String,
    title: String,
    class_name: String,
    mode: TargetBindMode,
}

fn read_window_title(hwnd: win32::HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { win32::GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize]).trim().to_string()
}

fn read_window_class(hwnd: win32::HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { win32::GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize]).trim().to_string()
}

fn read_client_size(hwnd: win32::HWND) -> (i32, i32) {
    let mut r = win32::RECT::default();
    if unsafe { win32::GetClientRect(hwnd, &mut r) } == 0 {
        return (0, 0);
    }
    ((r.right - r.left).max(0), (r.bottom - r.top).max(0))
}

fn read_process_exe_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let hproc = win32::OpenProcess(win32::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as win32::DWORD;
        let ok = win32::QueryFullProcessImageNameW(hproc, 0, buf.as_mut_ptr(), &mut size);
        win32::CloseHandle(hproc);
        if ok == 0 || size == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&full)
            .to_string()
    }
}

struct EnumWindowCandidate {
    info: WindowInfo,
    has_owner: bool,
    is_layered: bool,
    is_transparent: bool,
}

/// Filter out click-through transparent overlays and owned layered HUD overlays when the same
/// process already exposes a real non-layered primary window (e.g. Qt5 cloud game clients like
/// `Zenless Zone Zero Cloud.exe` which stack 2 layered overlays above their main `RenderWindow`).
fn filter_overlay_candidates(candidates: Vec<EnumWindowCandidate>) -> Vec<WindowInfo> {
    let primary_pids: std::collections::HashSet<u32> = candidates
        .iter()
        .filter(|c| !c.has_owner && !c.is_layered && !c.is_transparent && c.info.pid != 0)
        .map(|c| c.info.pid)
        .collect();

    let mut kept: Vec<EnumWindowCandidate> = candidates
        .into_iter()
        .filter(|c| {
            // Click-through layered overlays (`WS_EX_LAYERED | WS_EX_TRANSPARENT`) cannot receive input.
            if c.is_layered && c.is_transparent {
                return false;
            }
            // Owned layered overlays (HUD / floating toolbar shells) shadow the real main window
            // of the same process in Z-order; drop them when the real primary window is present.
            if c.has_owner && c.is_layered && primary_pids.contains(&c.info.pid) {
                return false;
            }
            true
        })
        .collect();

    // Preserve relative Z-order among primary windows, while putting non-owned/non-layered windows
    // ahead of any remaining owned/layered auxiliary windows within the same process.
    kept.sort_by_key(|c| (c.has_owner, c.is_layered));
    kept.into_iter().map(|c| c.info).collect()
}

/// Enumerate all visible top-level Win32 windows with process filename (`exe_name`) and title,
/// excluding OpenDive's own floating pill window and non-interactive layered overlays. Includes
/// minimized windows so users can search and locate any running HWND.
pub fn list_top_level_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn enum_cb(hwnd: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let out = &mut *(lp as *mut Vec<EnumWindowCandidate>);
        if win32::IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let class_name = read_window_class(hwnd);
        if class_name == OPENDIVE_PILL_CLASS {
            return 1;
        }
        let title = read_window_title(hwnd);
        let is_minimized = win32::IsIconic(hwnd) != 0;
        let (client_w, client_h) = read_client_size(hwnd);
        // Skip invisible/zero-area helper windows unless minimized (minimized windows have 0x0 client rect).
        if !is_minimized && (client_w <= 0 || client_h <= 0) {
            return 1;
        }
        let mut pid: win32::DWORD = 0;
        win32::GetWindowThreadProcessId(hwnd, &mut pid);
        let exe_name = read_process_exe_name(pid);
        if title.is_empty() && exe_name.is_empty() {
            return 1;
        }
        // Skip unnamed non-minimized chrome/shell helper windows without a title.
        if title.is_empty() && (client_w < 64 || client_h < 64) {
            return 1;
        }
        let ex_style = win32::GetWindowLongPtrW(hwnd, win32::GWL_EXSTYLE) as usize as u32;
        let has_owner = !win32::GetWindow(hwnd, win32::GW_OWNER).is_null();
        let is_layered = (ex_style & win32::WS_EX_LAYERED) != 0;
        let is_transparent = (ex_style & win32::WS_EX_TRANSPARENT) != 0;
        out.push(EnumWindowCandidate {
            info: WindowInfo {
                hwnd: hwnd as usize,
                title: if title.is_empty() {
                    format!("{} (0x{:X})", exe_name, hwnd as usize)
                } else {
                    title
                },
                exe_name,
                class_name,
                pid,
                client_w,
                client_h,
                is_minimized,
                is_visible: true,
            },
            has_owner,
            is_layered,
            is_transparent,
        });
        1
    }

    let mut candidates: Vec<EnumWindowCandidate> = Vec::new();
    unsafe {
        win32::EnumWindows(
            Some(enum_cb),
            (&mut candidates as *mut Vec<EnumWindowCandidate>) as win32::LPARAM,
        );
    }
    filter_overlay_candidates(candidates)
}

struct ActiveTarget {
    bound: BoundTarget,
    effective_mode: TargetBindMode,
    hook: Option<Arc<BgHookController>>,
    hook_dll: Option<String>,
    fallback_note: Option<String>,
    preview_locked: bool,
    session_locks: usize,
    direct_locks: usize,
}

impl ActiveTarget {
    fn wants_lock(&self) -> bool {
        self.preview_locked || self.session_locks > 0 || self.direct_locks > 0
    }
}

#[derive(Clone, Copy)]
enum LockKind {
    Session,
    Direct,
}

/// RAII guard keeping background hook input locked while a Skydive session or direct input batch
/// is actively operating on a bound window, automatically unlocking on drop for human takeover.
pub struct TargetInputLockGuard {
    manager: Arc<TargetManager>,
    session_key: String,
    kind: LockKind,
}

impl Drop for TargetInputLockGuard {
    fn drop(&mut self) {
        self.manager.release_counted_lock(&self.session_key, self.kind);
    }
}

/// Locate `opendive_hook.dll` next to the running binary, via `OPENDIVE_HOOK_DLL`, or in workspace build outputs.
pub fn find_hook_dll() -> Result<PathBuf, String> {
    if let Ok(env_path) = std::env::var("OPENDIVE_HOOK_DLL") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(p);
            }
            return Err(format!(
                "OPENDIVE_HOOK_DLL points to a missing file: {}",
                p.display()
            ));
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("opendive_hook.dll"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("opendive_hook.dll"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("opendive_hook.dll"));
        candidates.push(cwd.join("target").join("debug").join("opendive_hook.dll"));
        candidates.push(cwd.join("target").join("release").join("opendive_hook.dll"));
        candidates.push(
            cwd.join("crates")
                .join("opendive-hook")
                .join("target")
                .join("debug")
                .join("opendive_hook.dll"),
        );
        candidates.push(
            cwd.join("crates")
                .join("opendive-hook")
                .join("target")
                .join("release")
                .join("opendive_hook.dll"),
        );
    }

    for cand in &candidates {
        if cand.is_file() {
            return Ok(cand.clone());
        }
    }

    Err(
        "opendive_hook.dll not found; build workspace (`cargo build --workspace`) or set OPENDIVE_HOOK_DLL"
            .to_string(),
    )
}

fn normalize_session_key(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        DEFAULT_SESSION_KEY.to_string()
    } else {
        trimmed.to_string()
    }
}

pub struct TargetManager {
    sessions: Mutex<HashMap<String, ActiveTarget>>,
    /// Weak pool keyed by `(pid, hwnd)` so multiple sessions referencing the same process share
    /// a single `BgHookController` and cleanly unload when the last session unbinds.
    hook_pool: Mutex<HashMap<(u32, usize), Weak<BgHookController>>>,
    persist_path: Mutex<Option<PathBuf>>,
    persisted: Mutex<HashMap<String, PersistedTarget>>,
}

impl Default for TargetManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TargetManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            hook_pool: Mutex::new(HashMap::new()),
            persist_path: Mutex::new(None),
            persisted: Mutex::new(HashMap::new()),
        }
    }

    /// Enables disk persistence for per-conversation bound HWNDs (`session_targets.json`)
    /// and loads any previously saved records into memory without binding them yet.
    pub fn enable_persistence(&self, path: PathBuf) {
        let loaded: HashMap<String, PersistedTarget> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        if let Ok(mut p) = self.persist_path.lock() {
            *p = Some(path);
        }
        if let Ok(mut saved) = self.persisted.lock() {
            *saved = loaded;
        }
    }

    fn save_persisted(&self) {
        let path = match self.persist_path.lock().ok().and_then(|p| p.clone()) {
            Some(p) => p,
            None => return,
        };
        let bytes = match self.persisted.lock() {
            Ok(saved) => serde_json::to_vec_pretty(&*saved).unwrap_or_default(),
            Err(_) => return,
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&path, bytes) {
            logx::warn(
                "TARGET",
                &format!("Failed to persist session targets to {}: {}", path.display(), e),
            );
        }
    }

    fn record_persisted(&self, key: &str, bound: &BoundTarget, requested_mode: TargetBindMode) {
        if let Ok(mut saved) = self.persisted.lock() {
            saved.insert(
                key.to_string(),
                PersistedTarget {
                    hwnd: bound.hwnd,
                    pid: bound.pid,
                    exe_name: bound.exe_name.clone(),
                    title: bound.title.clone(),
                    class_name: bound.class_name.clone(),
                    mode: requested_mode,
                },
            );
        }
        self.save_persisted();
    }

    fn remove_persisted(&self, key: &str) {
        let removed = self
            .persisted
            .lock()
            .map(|mut saved| saved.remove(key).is_some())
            .unwrap_or(false);
        if removed {
            self.save_persisted();
        }
    }

    /// Auto-restores any persisted per-conversation HWND bindings whose exact window still exists
    /// and belongs to the same PID or executable (guards against Win32 HWND reuse). Restored
    /// windows always start in standby (unlocked) mode so human input is never blocked on boot.
    pub fn restore_persisted_targets(&self) -> usize {
        let snapshot: Vec<(String, PersistedTarget)> = self
            .persisted
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let mut restored = 0usize;
        for (cid, saved) in snapshot {
            if saved.hwnd == 0 || saved.mode == TargetBindMode::Desktop {
                continue;
            }
            let raw_hwnd = saved.hwnd as win32::HWND;
            if unsafe { win32::IsWindow(raw_hwnd) } == 0 {
                logx::info(
                    "TARGET",
                    &format!(
                        "Saved HWND 0x{:X} [{}] '{}' for session {} no longer exists; skipping auto-restore",
                        saved.hwnd, saved.exe_name, saved.title, cid
                    ),
                );
                continue;
            }
            let class_name = read_window_class(raw_hwnd);
            if class_name == OPENDIVE_PILL_CLASS {
                continue;
            }
            if unsafe { win32::IsIconic(raw_hwnd) } != 0 {
                logx::info(
                    "TARGET",
                    &format!(
                        "Saved HWND 0x{:X} [{}] '{}' for session {} is minimized; skipping auto-restore",
                        saved.hwnd, saved.exe_name, saved.title, cid
                    ),
                );
                continue;
            }
            let (cw, ch) = read_client_size(raw_hwnd);
            if cw <= 0 || ch <= 0 {
                continue;
            }
            let mut pid: win32::DWORD = 0;
            unsafe {
                win32::GetWindowThreadProcessId(raw_hwnd, &mut pid);
            }
            let exe_name = read_process_exe_name(pid);
            let identity_ok = (saved.pid != 0 && pid == saved.pid)
                || (!saved.exe_name.is_empty() && exe_name.eq_ignore_ascii_case(&saved.exe_name));
            if !identity_ok {
                logx::warn(
                    "TARGET",
                    &format!(
                        "Saved HWND 0x{:X} for session {} now belongs to pid={} [{}] instead of pid={} [{}]; skipping auto-restore",
                        saved.hwnd, cid, pid, exe_name, saved.pid, saved.exe_name
                    ),
                );
                continue;
            }
            match self.bind_for_with_lock(&cid, saved.hwnd, saved.mode, false) {
                Ok(bound) => {
                    restored += 1;
                    logx::info(
                        "TARGET",
                        &format!(
                            "Auto-restored saved HWND 0x{:X} [{}] '{}' for session {} (mode={})",
                            bound.hwnd,
                            bound.exe_name,
                            bound.title,
                            cid,
                            bound.mode.as_str()
                        ),
                    );
                }
                Err(e) => {
                    logx::warn(
                        "TARGET",
                        &format!(
                            "Failed to auto-restore saved HWND 0x{:X} [{}] for session {}: {}",
                            saved.hwnd, saved.exe_name, cid, e
                        ),
                    );
                }
            }
        }
        restored
    }

    fn acquire_or_attach_hook(
        &self,
        pid: u32,
        hwnd: usize,
    ) -> Result<(Arc<BgHookController>, String), String> {
        let dll_path = find_hook_dll()?;
        let dll_str = dll_path.to_string_lossy().to_string();

        if let Ok(mut pool) = self.hook_pool.lock() {
            pool.retain(|_, w| w.strong_count() > 0);
            if let Some(existing) = pool.get(&(pid, hwnd)).and_then(Weak::upgrade) {
                let st = existing.status();
                if st.is_ready && st.is_heartbeat_fresh && !st.detached {
                    return Ok((existing, dll_str));
                }
            }
        }

        let ctrl = Arc::new(BgHookController::attach_standby(
            hwnd,
            &dll_path,
            FLAGS_DEFAULT_ALL,
        )?);
        let st = ctrl.status();
        logx::info(
            "TARGET",
            &format!(
                "Native hook attached in standby (unlocked) to HWND 0x{:X} (pid={}, hooks_mask=0x{:04X}, dll={})",
                hwnd,
                pid,
                st.active_hooks_mask,
                dll_path.display()
            ),
        );
        if let Ok(mut pool) = self.hook_pool.lock() {
            pool.insert((pid, hwnd), Arc::downgrade(&ctrl));
        }
        Ok((ctrl, dll_str))
    }

    fn recompute_hook_lock_locked(
        map: &HashMap<String, ActiveTarget>,
        pid: u32,
        hwnd: usize,
        fallback_hook: Option<&Arc<BgHookController>>,
    ) {
        let mut any_locked = false;
        let mut hook_ref: Option<&Arc<BgHookController>> = fallback_hook;
        for active in map.values() {
            if active.bound.pid == pid && active.bound.hwnd == hwnd {
                if active.wants_lock() {
                    any_locked = true;
                }
                if hook_ref.is_none() {
                    hook_ref = active.hook.as_ref();
                }
            }
        }
        if let Some(hook) = hook_ref {
            let was_active = hook.is_active();
            if was_active != any_locked {
                hook.set_active(any_locked);
                logx::info(
                    "TARGET",
                    &format!(
                        "Hook input lock {} for HWND 0x{:X} (pid={})",
                        if any_locked { "ENGAGED" } else { "RELEASED" },
                        hwnd,
                        pid
                    ),
                );
            }
        }
    }

    pub fn bind_for(
        &self,
        session_id: &str,
        hwnd: usize,
        mode: TargetBindMode,
    ) -> Result<BoundTarget, String> {
        self.bind_for_with_lock(session_id, hwnd, mode, false)
    }

    pub fn bind_for_with_lock(
        &self,
        session_id: &str,
        hwnd: usize,
        mode: TargetBindMode,
        preview_locked: bool,
    ) -> Result<BoundTarget, String> {
        let key = normalize_session_key(session_id);
        if mode == TargetBindMode::Desktop {
            return Err("Cannot bind a window with mode 'desktop'; call unbind instead".to_string());
        }
        if hwnd == 0 {
            return Err("Invalid HWND: 0".to_string());
        }
        let raw_hwnd = hwnd as win32::HWND;
        if unsafe { win32::IsWindow(raw_hwnd) } == 0 {
            return Err(format!(
                "Window 0x{:X} does not exist or is no longer valid",
                hwnd
            ));
        }
        let title = read_window_title(raw_hwnd);
        let class_name = read_window_class(raw_hwnd);
        if class_name == OPENDIVE_PILL_CLASS {
            return Err("Cannot bind OpenDive's own floating pill window".to_string());
        }
        if unsafe { win32::IsIconic(raw_hwnd) } != 0 {
            return Err(format!(
                "目标窗口 '{}' (0x{:X}) 当前处于最小化状态，请先还原窗口后再绑定",
                title, hwnd
            ));
        }
        let (client_w, client_h) = read_client_size(raw_hwnd);
        if client_w <= 0 || client_h <= 0 {
            return Err(format!(
                "Target window '{}' (0x{:X}) has zero-size client area",
                title, hwnd
            ));
        }
        let mut pid: win32::DWORD = 0;
        unsafe {
            win32::GetWindowThreadProcessId(raw_hwnd, &mut pid);
        }
        let exe_name = read_process_exe_name(pid);

        // Detach this session's previous target outside the mutex so hook unload waits never block readers.
        let prev = self.sessions.lock().ok().and_then(|mut map| {
            let removed = map.remove(&key);
            if let Some(ref old) = removed {
                Self::recompute_hook_lock_locked(
                    &map,
                    old.bound.pid,
                    old.bound.hwnd,
                    old.hook.as_ref(),
                );
            }
            removed
        });
        drop(prev);

        let (effective_mode, hook, hook_dll, fallback_note) = match mode {
            TargetBindMode::NativeHook => {
                let (ctrl, dll_str) = self.acquire_or_attach_hook(pid, hwnd)?;
                (TargetBindMode::NativeHook, Some(ctrl), Some(dll_str), None)
            }
            TargetBindMode::Auto => match self.acquire_or_attach_hook(pid, hwnd) {
                Ok((ctrl, dll_str)) => (TargetBindMode::NativeHook, Some(ctrl), Some(dll_str), None),
                Err(reason) => {
                    logx::warn(
                        "TARGET",
                        &format!(
                            "Session {} auto-bind native_hook unavailable for HWND 0x{:X} ({}); falling back to wgc_msg: {}",
                            key, hwnd, exe_name, reason
                        ),
                    );
                    (
                        TargetBindMode::WgcMsg,
                        None,
                        None,
                        Some(format!("已自动回退至 wgc_msg 后台模式（{}）", reason)),
                    )
                }
            },
            TargetBindMode::WgcMsg => (TargetBindMode::WgcMsg, None, None, None),
            TargetBindMode::Desktop => unreachable!(),
        };

        let bound = BoundTarget {
            hwnd,
            title: if title.is_empty() {
                if !exe_name.is_empty() {
                    format!("{} (0x{:X})", exe_name, hwnd)
                } else {
                    format!("HWND 0x{:X}", hwnd)
                }
            } else {
                title
            },
            exe_name,
            class_name,
            pid,
            client_w,
            client_h,
            mode: effective_mode,
        };
        if let Ok(mut map) = self.sessions.lock() {
            let lock_now = preview_locked && hook.is_some();
            map.insert(
                key.clone(),
                ActiveTarget {
                    bound: bound.clone(),
                    effective_mode,
                    hook,
                    hook_dll,
                    fallback_note,
                    preview_locked: lock_now,
                    session_locks: 0,
                    direct_locks: 0,
                },
            );
            Self::recompute_hook_lock_locked(&map, pid, hwnd, None);
        }
        self.record_persisted(&key, &bound, mode);
        logx::info(
            "TARGET",
            &format!(
                "Session {} bound HWND 0x{:X} [{}] '{}' ({}x{}, pid={}, req={}, effective={})",
                key,
                bound.hwnd,
                bound.exe_name,
                bound.title,
                bound.client_w,
                bound.client_h,
                bound.pid,
                mode.as_str(),
                effective_mode.as_str()
            ),
        );
        Ok(bound)
    }

    pub fn bind_by_title_for(
        &self,
        session_id: &str,
        query: &str,
        mode: TargetBindMode,
    ) -> Result<BoundTarget, String> {
        let needle = query.trim();
        if needle.is_empty() {
            return Err("Window title or filename query must not be empty".to_string());
        }
        let needle_low = needle.to_ascii_lowercase();
        let windows = list_top_level_windows();
        let matched = windows
            .iter()
            .find(|w| w.title.eq_ignore_ascii_case(needle) || w.exe_name.eq_ignore_ascii_case(needle))
            .or_else(|| {
                windows.iter().find(|w| {
                    w.title.to_ascii_lowercase().contains(&needle_low)
                        || w.exe_name.to_ascii_lowercase().contains(&needle_low)
                })
            })
            .ok_or_else(|| format!("No visible window matching '{}'", needle))?;
        self.bind_for(session_id, matched.hwnd, mode)
    }

    pub fn unbind_for(&self, session_id: &str) {
        let key = normalize_session_key(session_id);
        let prev = self.sessions.lock().ok().and_then(|mut map| {
            let removed = map.remove(&key);
            if let Some(ref old) = removed {
                Self::recompute_hook_lock_locked(
                    &map,
                    old.bound.pid,
                    old.bound.hwnd,
                    old.hook.as_ref(),
                );
            }
            removed
        });
        if let Some(active) = prev {
            let had_hook = active.hook.is_some();
            let hwnd = active.bound.hwnd;
            let title = active.bound.title.clone();
            drop(active);
            if let Ok(mut pool) = self.hook_pool.lock() {
                pool.retain(|_, w| w.strong_count() > 0);
            }
            logx::info(
                "TARGET",
                &format!(
                    "Session {} unbound HWND 0x{:X} '{}' (hook_released={}) -> desktop mode",
                    key, hwnd, title, had_hook
                ),
            );
        }
        self.remove_persisted(&key);
    }

    /// Explicitly toggles preview-sandbox input lock for `session_id` (engaged during interactive
    /// preview testing, released immediately on Confirm/Cancel/Close so the user can interact freely).
    pub fn set_preview_lock_for(&self, session_id: &str, locked: bool) -> Value {
        let key = normalize_session_key(session_id);
        if let Ok(mut map) = self.sessions.lock() {
            if let Some(active) = map.get_mut(&key) {
                let pid = active.bound.pid;
                let hwnd = active.bound.hwnd;
                active.preview_locked = locked && active.hook.is_some();
                Self::recompute_hook_lock_locked(&map, pid, hwnd, None);
            }
        }
        self.status_json_for(&key)
    }

    /// Acquires an RAII input lock for an active Skydive session; unlocks automatically on drop.
    pub fn acquire_session_lock(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Option<TargetInputLockGuard> {
        self.acquire_counted_lock(session_id, LockKind::Session)
    }

    /// Acquires an RAII input lock for a direct API input batch; unlocks automatically on drop.
    pub fn acquire_direct_lock(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Option<TargetInputLockGuard> {
        self.acquire_counted_lock(session_id, LockKind::Direct)
    }

    fn acquire_counted_lock(
        self: &Arc<Self>,
        session_id: &str,
        kind: LockKind,
    ) -> Option<TargetInputLockGuard> {
        let key = normalize_session_key(session_id);
        let mut map = self.sessions.lock().ok()?;
        let active = map.get_mut(&key)?;
        active.hook.as_ref()?;
        let pid = active.bound.pid;
        let hwnd = active.bound.hwnd;
        match kind {
            LockKind::Session => active.session_locks += 1,
            LockKind::Direct => active.direct_locks += 1,
        }
        Self::recompute_hook_lock_locked(&map, pid, hwnd, None);
        Some(TargetInputLockGuard {
            manager: Arc::clone(self),
            session_key: key,
            kind,
        })
    }

    fn release_counted_lock(&self, session_key: &str, kind: LockKind) {
        if let Ok(mut map) = self.sessions.lock() {
            if let Some(active) = map.get_mut(session_key) {
                let pid = active.bound.pid;
                let hwnd = active.bound.hwnd;
                match kind {
                    LockKind::Session => active.session_locks = active.session_locks.saturating_sub(1),
                    LockKind::Direct => active.direct_locks = active.direct_locks.saturating_sub(1),
                }
                Self::recompute_hook_lock_locked(&map, pid, hwnd, None);
            }
        }
    }

    pub fn current_for(&self, session_id: &str) -> Option<BoundTarget> {
        let key = normalize_session_key(session_id);
        let mut stale: Option<ActiveTarget> = None;
        let result = {
            let mut map = self.sessions.lock().ok()?;
            let active = map.get_mut(&key)?;
            let raw_hwnd = active.bound.hwnd as win32::HWND;
            if unsafe { win32::IsWindow(raw_hwnd) } == 0 {
                logx::warn(
                    "TARGET",
                    &format!(
                        "Session {} bound window 0x{:X} '{}' was closed; auto-clearing back to desktop mode",
                        key, active.bound.hwnd, active.bound.title
                    ),
                );
                stale = map.remove(&key);
                None
            } else {
                let (cw, ch) = read_client_size(raw_hwnd);
                if cw > 0 && ch > 0 {
                    active.bound.client_w = cw;
                    active.bound.client_h = ch;
                    if let Some(ref hook) = active.hook {
                        hook.set_client_size(cw, ch);
                    }
                }
                let latest_title = read_window_title(raw_hwnd);
                if !latest_title.is_empty() {
                    active.bound.title = latest_title;
                }
                Some(active.bound.clone())
            }
        };
        drop(stale);
        result
    }

    /// Returns a cloned handle to the active `BgHookController` for `session_id` when in `native_hook` mode.
    pub fn current_hook_for(&self, session_id: &str) -> Option<Arc<BgHookController>> {
        let key = normalize_session_key(session_id);
        let map = self.sessions.lock().ok()?;
        map.get(&key)?.hook.clone()
    }

    /// Returns the comparable target-binding key for `session_id` (`None` = foreground desktop).
    pub fn binding_key_for(&self, session_id: &str) -> Option<TargetBindingKey> {
        self.current_for(session_id).map(|b| TargetBindingKey {
            hwnd: b.hwnd,
            mode: b.mode,
        })
    }

    /// Human-readable description of the current binding mode/window for `session_id`.
    pub fn describe_binding_for(&self, session_id: &str) -> String {
        match self.current_for(session_id) {
            None => "前台模式（全屏桌面）".to_string(),
            Some(b) => {
                let name = if b.exe_name.is_empty() {
                    b.title.as_str()
                } else {
                    b.exe_name.as_str()
                };
                format!("后台 {} [{}] (0x{:X})", b.mode.as_str(), name, b.hwnd)
            }
        }
    }

    pub fn status_json_for(&self, session_id: &str) -> Value {
        let key = normalize_session_key(session_id);
        let Some(bound) = self.current_for(&key) else {
            return json!({
                "conversation_id": key,
                "bound": false,
                "mode": TargetBindMode::Desktop,
                "effective_mode": TargetBindMode::Desktop,
                "hook_active": false,
                "input_locked": false,
                "hook": Value::Null,
                "note": Value::Null,
                "target": Value::Null,
            });
        };

        let (effective_mode, hook_active, input_locked, hook_val, note): (
            TargetBindMode,
            bool,
            bool,
            Value,
            Option<String>,
        ) = self
            .sessions
            .lock()
            .ok()
            .and_then(|map| {
                let active = map.get(&key)?;
                let eff = active.effective_mode;
                if let Some(ctrl) = active.hook.as_ref() {
                    let st = ctrl.status();
                    let is_active = st.is_ready && st.is_heartbeat_fresh && !st.detached;
                    let is_locked = is_active && (st.flags & FLAG_ACTIVE) != 0;
                    let note = if !is_active {
                        Some(format!(
                            "Hook attached but not ready (status=0x{:X}, heartbeat_fresh={})",
                            st.hook_status, st.is_heartbeat_fresh
                        ))
                    } else {
                        active.fallback_note.clone()
                    };
                    Some((
                        eff,
                        is_active,
                        is_locked,
                        json!({
                            "is_ready": st.is_ready,
                            "is_heartbeat_fresh": st.is_heartbeat_fresh,
                            "input_locked": is_locked,
                            "hook_status": st.hook_status,
                            "active_hooks_mask": st.active_hooks_mask,
                            "active_hooks_mask_hex": format!("0x{:04X}", st.active_hooks_mask),
                            "flags": st.flags,
                            "virt_cursor": [st.virt_client_x, st.virt_client_y],
                            "client_size": [st.client_w, st.client_h],
                            "dll_path": active.hook_dll,
                        }),
                        note,
                    ))
                } else {
                    Some((eff, false, false, Value::Null, active.fallback_note.clone()))
                }
            })
            .unwrap_or((bound.mode, false, false, Value::Null, None));

        json!({
            "conversation_id": key,
            "bound": true,
            "mode": bound.mode,
            "effective_mode": effective_mode,
            "hook_active": hook_active,
            "input_locked": input_locked,
            "hook": hook_val,
            "note": note,
            "target": bound,
        })
    }

    /// Returns a JSON map `{ [conversation_id]: TargetStatus }` for every currently bound session.
    pub fn all_statuses_json(&self) -> Value {
        let keys: Vec<String> = self
            .sessions
            .lock()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        let mut out = Map::new();
        for key in keys {
            let st = self.status_json_for(&key);
            if st.get("bound").and_then(Value::as_bool) == Some(true) {
                out.insert(key, st);
            }
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_bind_mode_serde_and_effective() {
        let m: TargetBindMode = serde_json::from_str("\"wgc_msg\"").unwrap();
        assert_eq!(m, TargetBindMode::WgcMsg);
        assert_eq!(serde_json::to_string(&m).unwrap(), "\"wgc_msg\"");
        assert_eq!(m.effective_mode(), TargetBindMode::WgcMsg);

        let hook: TargetBindMode = serde_json::from_str("\"native_hook\"").unwrap();
        assert_eq!(hook, TargetBindMode::NativeHook);
        assert_eq!(hook.effective_mode(), TargetBindMode::NativeHook);

        let auto: TargetBindMode = serde_json::from_str("\"auto\"").unwrap();
        assert_eq!(auto, TargetBindMode::Auto);
        assert_eq!(TargetBindMode::from_str_opt("background"), Some(TargetBindMode::Auto));

        let desk: TargetBindMode = serde_json::from_str("\"desktop\"").unwrap();
        assert_eq!(desk, TargetBindMode::Desktop);
    }

    #[test]
    fn test_target_manager_invalid_hwnd_and_status() {
        let mgr = TargetManager::new();
        assert!(mgr.current_for("conv-a").is_none());
        let st = mgr.status_json_for("conv-a");
        assert_eq!(st["bound"], false);
        assert_eq!(st["mode"], "desktop");
        assert_eq!(st["conversation_id"], "conv-a");
        assert!(mgr.bind_for("conv-a", 0, TargetBindMode::WgcMsg).is_err());
        assert!(mgr.bind_for("conv-a", 12345, TargetBindMode::Desktop).is_err());
        assert!(mgr.current_for("conv-b").is_none());
        assert_eq!(mgr.all_statuses_json(), json!({}));
        assert_eq!(mgr.binding_key_for("conv-a"), None);
        assert_eq!(mgr.describe_binding_for("conv-a"), "前台模式（全屏桌面）");
        let k1 = TargetBindingKey {
            hwnd: 0x100,
            mode: TargetBindMode::WgcMsg,
        };
        let k2 = TargetBindingKey {
            hwnd: 0x100,
            mode: TargetBindMode::NativeHook,
        };
        let k3 = TargetBindingKey {
            hwnd: 0x200,
            mode: TargetBindMode::NativeHook,
        };
        assert_ne!(None, Some(k1));
        assert_ne!(k1, k2);
        assert_ne!(k2, k3);
    }

    #[test]
    fn test_filter_overlay_candidates_prefers_real_main_window() {
        let make = |hwnd: usize, pid: u32, has_owner: bool, is_layered: bool, is_transparent: bool| {
            EnumWindowCandidate {
                info: WindowInfo {
                    hwnd,
                    title: "云·绝区零".to_string(),
                    exe_name: "Zenless Zone Zero Cloud.exe".to_string(),
                    class_name: "Qt51518QWindowIcon".to_string(),
                    pid,
                    client_w: 1920,
                    client_h: 1080,
                    is_minimized: false,
                    is_visible: true,
                },
                has_owner,
                is_layered,
                is_transparent,
            }
        };
        let filtered = filter_overlay_candidates(vec![
            make(0x98C0CCA, 22224, true, true, false),  // owned layered HUD overlay
            make(0x70D18, 22224, true, true, true),     // click-through transparent overlay
            make(0x440D6A, 22224, false, false, false), // real main window with RenderWindow
        ]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].hwnd, 0x440D6A);
    }

    #[test]
    fn test_persisted_targets_skip_dead_hwnd_and_unbind_clears() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "opendive_target_persist_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("session_targets.json");
        let sample = json!({
            "conv-dead": {
                "hwnd": 0x7FFF_DEADusize,
                "pid": 999999u32,
                "exe_name": "nonexistent.exe",
                "title": "Ghost Window",
                "class_name": "GhostClass",
                "mode": "native_hook"
            }
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&sample).unwrap()).unwrap();

        let mgr = TargetManager::new();
        mgr.enable_persistence(path.clone());
        assert_eq!(mgr.restore_persisted_targets(), 0);
        assert!(mgr.current_for("conv-dead").is_none());

        mgr.unbind_for("conv-dead");
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after, json!({}));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[test]
    fn test_list_top_level_windows_smoke() {
        let windows = list_top_level_windows();
        for w in &windows {
            assert_ne!(w.hwnd, 0);
            assert!(!w.title.trim().is_empty());
            assert_ne!(w.class_name, OPENDIVE_PILL_CLASS);
            assert!(w.is_visible);
            if !w.is_minimized {
                assert!(w.client_w > 0);
                assert!(w.client_h > 0);
            }
        }
    }
}
