//! Windows virtual-key mapping and low-level `SendInput` / child-window hit helpers.

use crate::platform::win32;

pub fn send_inputs(items: &[win32::INPUT]) {
    unsafe {
        let sent = win32::SendInput(
            items.len() as win32::UINT,
            items.as_ptr(),
            std::mem::size_of::<win32::INPUT>() as i32,
        );
        if sent as usize != items.len() {
            let error = std::io::Error::last_os_error();
            crate::core::logx::warn(
                "INPUT",
                &format!("SendInput inserted {sent}/{} events ({error})", items.len()),
            );
        }
    }
}

fn child_depth(root: win32::HWND, ch: win32::HWND) -> u32 {
    let mut depth = 0u32;
    let mut cur = ch;
    while !cur.is_null() && cur != root && depth < 32 {
        cur = unsafe { win32::GetParent(cur) };
        depth += 1;
    }
    depth
}

fn is_ignored_hit_child_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Intermediate D3D Window")
}

/// Matches Win32 real mouse hit-testing rules for child windows:
/// hidden windows, `WS_DISABLED` (`IsWindowEnabled == 0`, e.g. MuMu's cross-process `nemuwin`
/// render surface embedded inside an enabled Qt5 `MuMuNxDevice` input canvas), and
/// `WS_EX_TRANSPARENT` click-through overlays never receive mouse input.
fn is_hit_child_interactive(visible: bool, enabled: bool, ex_style: u32) -> bool {
    visible && enabled && (ex_style & win32::WS_EX_TRANSPARENT) == 0
}

/// Pure tie-breaker for `hit_child`: smaller area always wins; on equal area only a strictly
/// deeper nested descendant replaces the current best (preserving Windows top-to-bottom Z-order
/// among equal-area siblings such as Chrome's `Chrome_RenderWidgetHostHWND` vs `Intermediate D3D Window`,
/// while still drilling into nested equal-area Qt5/GameViewer children).
fn is_better_child_candidate(area: i64, depth: u32, best_area: i64, best_depth: u32) -> bool {
    area > 0 && (area < best_area || (area == best_area && depth > best_depth))
}

/// Resolve the deepest visible interactive child window at client coordinates `(cx, cy)` relative
/// to `root`, returning `(child_hwnd, child_client_x, child_client_y)`. Falls back to `(root, cx, cy)`.
pub fn hit_child(root: win32::HWND, cx: i32, cy: i32) -> (win32::HWND, i32, i32) {
    let mut screen_pt = win32::POINT { x: cx, y: cy };
    if unsafe { win32::ClientToScreen(root, &mut screen_pt) } == 0 {
        return (root, cx, cy);
    }
    struct Ctx {
        root: win32::HWND,
        sx: i32,
        sy: i32,
        best_area: i64,
        best_depth: u32,
        best: Option<(win32::HWND, i32, i32)>,
    }
    unsafe extern "system" fn cb(ch: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let ctx = &mut *(lp as *mut Ctx);
        let visible = win32::IsWindowVisible(ch) != 0;
        let enabled = win32::IsWindowEnabled(ch) != 0;
        let ex_style = win32::GetWindowLongPtrW(ch, win32::GWL_EXSTYLE) as usize as u32;
        if !is_hit_child_interactive(visible, enabled, ex_style) {
            return 1;
        }
        let mut cls_buf = [0u16; 64];
        let cls_n = win32::GetClassNameW(ch, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        if cls_n > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..cls_n as usize]);
            if is_ignored_hit_child_class(&cls) {
                return 1;
            }
        }
        let mut r = win32::RECT::default();
        if win32::GetWindowRect(ch, &mut r) != 0
            && ctx.sx >= r.left
            && ctx.sx < r.right
            && ctx.sy >= r.top
            && ctx.sy < r.bottom
        {
            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
            let depth = child_depth(ctx.root, ch);
            if is_better_child_candidate(area, depth, ctx.best_area, ctx.best_depth) {
                let mut child_pt = win32::POINT {
                    x: ctx.sx,
                    y: ctx.sy,
                };
                if win32::ScreenToClient(ch, &mut child_pt) != 0 {
                    ctx.best_area = area;
                    ctx.best_depth = depth;
                    ctx.best = Some((ch, child_pt.x, child_pt.y));
                }
            }
        }
        1
    }
    let mut ctx = Ctx {
        root,
        sx: screen_pt.x,
        sy: screen_pt.y,
        best_area: i64::MAX,
        best_depth: 0,
        best: None,
    };
    unsafe {
        win32::EnumChildWindows(root, Some(cb), (&mut ctx as *mut Ctx) as win32::LPARAM);
    }
    ctx.best.unwrap_or((root, cx, cy))
}

pub fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x6F | 0xA3 | 0xA5
    )
}

pub fn map_vk(key: &str) -> Option<u16> {
    let k = key.trim().to_ascii_lowercase();
    let named = match k.as_str() {
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "escape" | "esc" => Some(0x1B),
        "backspace" | "bksp" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "space" | "spacebar" => Some(0x20),
        "left" | "arrowleft" => Some(0x25),
        "up" | "arrowup" => Some(0x26),
        "right" | "arrowright" => Some(0x27),
        "down" | "arrowdown" => Some(0x28),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "ctrl" | "control" => Some(0x11),
        "lctrl" | "controlleft" => Some(0xA2),
        "rctrl" | "controlright" => Some(0xA3),
        "alt" | "option" | "menu" => Some(0x12),
        "lalt" | "altleft" => Some(0xA4),
        "ralt" | "altright" => Some(0xA5),
        "shift" => Some(0x10),
        "lshift" | "shiftleft" => Some(0xA0),
        "rshift" | "shiftright" => Some(0xA1),
        "win" | "super" | "meta" | "cmd" | "command" | "metaleft" => Some(0x5B),
        "metaright" | "rwin" => Some(0x5C),
        "contextmenu" | "apps" => Some(0x5D),
        "capslock" => Some(0x14),
        "numlock" => Some(0x90),
        "scrolllock" => Some(0x91),
        "pause" => Some(0x13),
        "printscreen" | "prtsc" => Some(0x2C),
        "numpad0" => Some(0x60),
        "numpad1" => Some(0x61),
        "numpad2" => Some(0x62),
        "numpad3" => Some(0x63),
        "numpad4" => Some(0x64),
        "numpad5" => Some(0x65),
        "numpad6" => Some(0x66),
        "numpad7" => Some(0x67),
        "numpad8" => Some(0x68),
        "numpad9" => Some(0x69),
        "numpadmultiply" => Some(0x6A),
        "numpadadd" => Some(0x6B),
        "numpadsubtract" => Some(0x6D),
        "numpaddecimal" => Some(0x6E),
        "numpaddivide" => Some(0x6F),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    let mut chars = k.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let scan = unsafe { win32::VkKeyScanW(ch as u16) };
    if scan == -1 {
        None
    } else {
        Some((scan & 0xFF) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vk_mapping() {
        assert_eq!(map_vk("enter"), Some(0x0D));
        assert_eq!(map_vk("Ctrl"), Some(0x11));
        assert_eq!(map_vk("escape"), Some(0x1B));
        assert_eq!(map_vk("f5"), Some(0x74));
    }

    #[test]
    fn test_hit_child_candidate_depth_vs_sibling() {
        let area = 1920i64 * 1080i64;
        // Same-depth equal-area sibling (e.g. Chrome Intermediate D3D Window) must NOT steal from top sibling.
        assert!(!is_better_child_candidate(area, 1, area, 1));
        // Deeper nested equal-area descendant (e.g. GameViewer 4-level Qt5 canvas) MUST replace outer parent.
        assert!(is_better_child_candidate(area, 2, area, 1));
        assert!(is_better_child_candidate(area, 4, area, 3));
        // Strictly smaller child control always wins regardless of depth.
        assert!(is_better_child_candidate(400 * 300, 1, area, 3));
        assert!(is_ignored_hit_child_class("Intermediate D3D Window"));
        assert!(!is_ignored_hit_child_class("Chrome_RenderWidgetHostHWND"));
        // Disabled child (e.g. MuMu nemuwin WS_DISABLED) and WS_EX_TRANSPARENT overlays must be skipped.
        assert!(is_hit_child_interactive(true, true, 0));
        assert!(!is_hit_child_interactive(true, false, 0));
        assert!(!is_hit_child_interactive(false, true, 0));
        assert!(!is_hit_child_interactive(true, true, win32::WS_EX_TRANSPARENT));
    }
}
