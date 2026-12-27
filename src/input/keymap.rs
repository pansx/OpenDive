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

/// Resolve the deepest visible child window at client coordinates `(cx, cy)` relative to `root`,
/// returning `(child_hwnd, child_client_x, child_client_y)`. Falls back to `(root, cx, cy)`.
pub fn hit_child(root: win32::HWND, cx: i32, cy: i32) -> (win32::HWND, i32, i32) {
    let mut screen_pt = win32::POINT { x: cx, y: cy };
    if unsafe { win32::ClientToScreen(root, &mut screen_pt) } == 0 {
        return (root, cx, cy);
    }
    struct Ctx {
        sx: i32,
        sy: i32,
        best_area: i64,
        best: Option<(win32::HWND, i32, i32)>,
    }
    unsafe extern "system" fn cb(ch: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let ctx = &mut *(lp as *mut Ctx);
        if win32::IsWindowVisible(ch) == 0 {
            return 1;
        }
        let mut r = win32::RECT::default();
        if win32::GetWindowRect(ch, &mut r) != 0
            && ctx.sx >= r.left
            && ctx.sx < r.right
            && ctx.sy >= r.top
            && ctx.sy < r.bottom
        {
            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
            // Use `<=` because `EnumChildWindows` visits parents before deeper nested children;
            // apps like Qt5/GameViewer often wrap a render canvas in multiple identical-size child windows.
            if area > 0 && area <= ctx.best_area {
                let mut child_pt = win32::POINT {
                    x: ctx.sx,
                    y: ctx.sy,
                };
                if win32::ScreenToClient(ch, &mut child_pt) != 0 {
                    ctx.best_area = area;
                    ctx.best = Some((ch, child_pt.x, child_pt.y));
                }
            }
        }
        1
    }
    let mut ctx = Ctx {
        sx: screen_pt.x,
        sy: screen_pt.y,
        best_area: i64::MAX,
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
}
