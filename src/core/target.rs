//! Top-level Win32 window enumeration and active target-binding state.

use crate::core::logx;
use crate::platform::win32;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Mutex;

const OPENDIVE_PILL_CLASS: &str = "OpenDiveFloatingPill";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: usize,
    pub title: String,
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
    WgcMsg,
    NativeHook,
}

impl TargetBindMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetBindMode::Desktop => "desktop",
            TargetBindMode::WgcMsg => "wgc_msg",
            TargetBindMode::NativeHook => "native_hook",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "desktop" => Some(TargetBindMode::Desktop),
            "wgc_msg" | "wgc" => Some(TargetBindMode::WgcMsg),
            "native_hook" | "hook" => Some(TargetBindMode::NativeHook),
            _ => None,
        }
    }

    pub fn effective_mode(&self) -> TargetBindMode {
        match self {
            TargetBindMode::Desktop => TargetBindMode::Desktop,
            TargetBindMode::WgcMsg => TargetBindMode::WgcMsg,
            // Phase 1 graceful fallback until Phase 2 IPC crate is wired in integration.
            TargetBindMode::NativeHook => TargetBindMode::WgcMsg,
        }
    }

    pub fn phase_note(&self) -> Option<&'static str> {
        match self {
            TargetBindMode::NativeHook => {
                Some("native_hook is accepted in Phase 1 and falls back gracefully to wgc_msg until IPC integration")
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundTarget {
    pub hwnd: usize,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub client_w: i32,
    pub client_h: i32,
    pub mode: TargetBindMode,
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

/// Enumerate visible top-level Win32 windows with non-empty titles and positive client size,
/// excluding OpenDive's own floating pill window.
pub fn list_top_level_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn enum_cb(hwnd: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let out = &mut *(lp as *mut Vec<WindowInfo>);
        if win32::IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let title = read_window_title(hwnd);
        if title.is_empty() {
            return 1;
        }
        let class_name = read_window_class(hwnd);
        if class_name == OPENDIVE_PILL_CLASS {
            return 1;
        }
        let (client_w, client_h) = read_client_size(hwnd);
        if client_w <= 0 || client_h <= 0 {
            return 1;
        }
        let mut pid: win32::DWORD = 0;
        win32::GetWindowThreadProcessId(hwnd, &mut pid);
        let is_minimized = win32::IsIconic(hwnd) != 0;
        out.push(WindowInfo {
            hwnd: hwnd as usize,
            title,
            class_name,
            pid,
            client_w,
            client_h,
            is_minimized,
            is_visible: true,
        });
        1
    }

    let mut windows: Vec<WindowInfo> = Vec::new();
    unsafe {
        win32::EnumWindows(Some(enum_cb), (&mut windows as *mut Vec<WindowInfo>) as win32::LPARAM);
    }
    windows
}

pub struct TargetManager {
    active: Mutex<Option<BoundTarget>>,
}

impl Default for TargetManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TargetManager {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(None),
        }
    }

    pub fn bind(&self, hwnd: usize, mode: TargetBindMode) -> Result<BoundTarget, String> {
        if mode == TargetBindMode::Desktop {
            return Err("Cannot bind a window with mode 'desktop'; call unbind instead".to_string());
        }
        if hwnd == 0 {
            return Err("Invalid HWND: 0".to_string());
        }
        let raw_hwnd = hwnd as win32::HWND;
        if unsafe { win32::IsWindow(raw_hwnd) } == 0 {
            return Err(format!("Window 0x{:X} does not exist or is no longer valid", hwnd));
        }
        let title = read_window_title(raw_hwnd);
        let class_name = read_window_class(raw_hwnd);
        if class_name == OPENDIVE_PILL_CLASS {
            return Err("Cannot bind OpenDive's own floating pill window".to_string());
        }
        if unsafe { win32::IsIconic(raw_hwnd) } != 0 {
            return Err(format!(
                "Target window '{}' (0x{:X}) is minimized; restore it before binding",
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

        let bound = BoundTarget {
            hwnd,
            title: if title.is_empty() {
                format!("HWND 0x{:X}", hwnd)
            } else {
                title
            },
            class_name,
            pid,
            client_w,
            client_h,
            mode,
        };
        if let Ok(mut guard) = self.active.lock() {
            *guard = Some(bound.clone());
        }
        if let Some(note) = mode.phase_note() {
            logx::info(
                "TARGET",
                &format!(
                    "Bound HWND 0x{:X} '{}' ({}x{}, pid={}, mode={}, note={})",
                    bound.hwnd,
                    bound.title,
                    bound.client_w,
                    bound.client_h,
                    bound.pid,
                    bound.mode.as_str(),
                    note
                ),
            );
        } else {
            logx::info(
                "TARGET",
                &format!(
                    "Bound HWND 0x{:X} '{}' ({}x{}, pid={}, mode={})",
                    bound.hwnd,
                    bound.title,
                    bound.client_w,
                    bound.client_h,
                    bound.pid,
                    bound.mode.as_str()
                ),
            );
        }
        Ok(bound)
    }

    pub fn bind_by_title(&self, title_query: &str, mode: TargetBindMode) -> Result<BoundTarget, String> {
        let needle = title_query.trim();
        if needle.is_empty() {
            return Err("Window title query must not be empty".to_string());
        }
        let needle_low = needle.to_ascii_lowercase();
        let windows = list_top_level_windows();
        let matched = windows
            .iter()
            .find(|w| w.title.eq_ignore_ascii_case(needle))
            .or_else(|| {
                windows
                    .iter()
                    .find(|w| w.title.to_ascii_lowercase().contains(&needle_low))
            })
            .ok_or_else(|| format!("No visible window matching title '{}'", needle))?;
        self.bind(matched.hwnd, mode)
    }

    pub fn unbind(&self) {
        if let Ok(mut guard) = self.active.lock() {
            if let Some(prev) = guard.take() {
                logx::info(
                    "TARGET",
                    &format!(
                        "Unbound HWND 0x{:X} '{}' -> desktop mode",
                        prev.hwnd, prev.title
                    ),
                );
            }
        }
    }

    pub fn current(&self) -> Option<BoundTarget> {
        let mut guard = self.active.lock().ok()?;
        let bound = guard.as_mut()?;
        let raw_hwnd = bound.hwnd as win32::HWND;
        if unsafe { win32::IsWindow(raw_hwnd) } == 0 {
            logx::warn(
                "TARGET",
                &format!(
                    "Bound window 0x{:X} '{}' was closed; auto-clearing back to desktop mode",
                    bound.hwnd, bound.title
                ),
            );
            *guard = None;
            return None;
        }
        let (cw, ch) = read_client_size(raw_hwnd);
        if cw > 0 && ch > 0 {
            bound.client_w = cw;
            bound.client_h = ch;
        }
        let latest_title = read_window_title(raw_hwnd);
        if !latest_title.is_empty() {
            bound.title = latest_title;
        }
        Some(bound.clone())
    }

    pub fn status_json(&self) -> Value {
        match self.current() {
            Some(bound) => {
                let effective = bound.mode.effective_mode();
                let note = bound.mode.phase_note();
                json!({
                    "bound": true,
                    "mode": bound.mode,
                    "effective_mode": effective,
                    "note": note,
                    "target": bound,
                })
            }
            None => json!({
                "bound": false,
                "mode": TargetBindMode::Desktop,
                "effective_mode": TargetBindMode::Desktop,
                "note": Value::Null,
                "target": Value::Null,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_bind_mode_serde_and_fallback() {
        let m: TargetBindMode = serde_json::from_str("\"wgc_msg\"").unwrap();
        assert_eq!(m, TargetBindMode::WgcMsg);
        assert_eq!(serde_json::to_string(&m).unwrap(), "\"wgc_msg\"");
        assert_eq!(m.effective_mode(), TargetBindMode::WgcMsg);
        assert!(m.phase_note().is_none());

        let hook: TargetBindMode = serde_json::from_str("\"native_hook\"").unwrap();
        assert_eq!(hook, TargetBindMode::NativeHook);
        assert_eq!(hook.effective_mode(), TargetBindMode::WgcMsg);
        assert!(hook.phase_note().is_some());

        let desk: TargetBindMode = serde_json::from_str("\"desktop\"").unwrap();
        assert_eq!(desk, TargetBindMode::Desktop);
    }

    #[test]
    fn test_target_manager_invalid_hwnd_and_status() {
        let mgr = TargetManager::new();
        assert!(mgr.current().is_none());
        let st = mgr.status_json();
        assert_eq!(st["bound"], false);
        assert_eq!(st["mode"], "desktop");
        assert!(mgr.bind(0, TargetBindMode::WgcMsg).is_err());
        assert!(mgr.bind(12345, TargetBindMode::Desktop).is_err());
    }

    #[test]
    fn test_list_top_level_windows_smoke() {
        let windows = list_top_level_windows();
        for w in &windows {
            assert_ne!(w.hwnd, 0);
            assert!(!w.title.trim().is_empty());
            assert_ne!(w.class_name, OPENDIVE_PILL_CLASS);
            assert!(w.client_w > 0);
            assert!(w.client_h > 0);
            assert!(w.is_visible);
        }
    }
}
