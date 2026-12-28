//! Full Skydive `computer.commands` Win32 desktop & targeted-window executor engine.
//! Supports: move, click, double_click, right_click, middle_click, drag, scroll,
//! press, hold, hotkey, release, text (full UTF-16 Unicode incl. CJK/emoji),
//! sleep, wait, inspect, confirm, confirm.cancel, stop/hangup/task.finish, and
//! ink/label/drawing annotations.

use crate::input::keymap::{hit_child, is_extended_vk, map_vk, send_inputs};
use crate::input::protocol::{
    extract_str_list, now_ntp_ms, parse_point, read_i32_any, resolve_coord, ExecOutcome,
};
use crate::platform::win32;
use opendive_bg_ipc::{
    BgHookController, MOUSE_MOVE_RELATIVE, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP,
    RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct CommandExecutor {
    /// Capture frame dimensions sent to the model (e.g. 1280x720)
    pub frame_w: i32,
    pub frame_h: i32,
    /// Actual OS target dimensions (e.g. 1920x1080 on full desktop, or 1280x720 for a window)
    pub screen_w: i32,
    pub screen_h: i32,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    /// Optional targeted Win32 window (uses coordinate `PostMessageW`)
    pub target_hwnd: Option<win32::HWND>,
    focused_hwnd: Option<win32::HWND>,
    /// Optional Phase 2 native hook controller (updates virtual cursor/keys/buttons in shared memory)
    pub bg_hook: Option<Arc<BgHookController>>,
    /// Current cursor position in *frame* coordinates (`0..frame_w`, `0..frame_h`)
    pub cur_x: i32,
    pub cur_y: i32,
    /// Last virtual client coordinates sent to a bound window (for Raw Input relative deltas)
    prev_client_pos: Option<(i32, i32)>,
    held_keys: HashSet<u16>,
    held_buttons: HashSet<String>,
    pub force_keyframe: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    #[cfg(test)]
    dry_run: bool,
}

unsafe impl Send for CommandExecutor {}

impl CommandExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        frame_w: i32,
        frame_h: i32,
        screen_origin_x: i32,
        screen_origin_y: i32,
        screen_w: i32,
        screen_h: i32,
        target_hwnd: Option<win32::HWND>,
        force_keyframe: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Self {
        Self {
            frame_w: frame_w.max(1),
            frame_h: frame_h.max(1),
            screen_w: screen_w.max(1),
            screen_h: screen_h.max(1),
            screen_origin_x,
            screen_origin_y,
            target_hwnd,
            focused_hwnd: target_hwnd,
            bg_hook: None,
            cur_x: frame_w / 2,
            cur_y: frame_h / 2,
            prev_client_pos: None,
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            force_keyframe,
            cancel_flag,
            #[cfg(test)]
            dry_run: false,
        }
    }

    /// Switch the target HWND (releasing any currently held inputs if the target changes).
    pub fn set_target_hwnd(&mut self, next: Option<win32::HWND>) {
        if self.target_hwnd != next {
            self.release_all();
            self.target_hwnd = next;
            self.focused_hwnd = next;
            self.prev_client_pos = None;
        }
    }

    /// Attach or detach the optional shared-memory background hook controller without releasing held inputs.
    pub fn set_bg_hook(&mut self, hook: Option<Arc<BgHookController>>) {
        self.bg_hook = hook;
    }

    /// Convert frame coordinate (`0..frame_w`) to OS screen coordinate.
    pub fn frame_to_screen(&self, fx: i32, fy: i32) -> (i32, i32) {
        let cx = fx.clamp(0, self.frame_w - 1);
        let cy = fy.clamp(0, self.frame_h - 1);
        let sx = self.screen_origin_x
            + ((cx as f64 / self.frame_w.max(1) as f64) * self.screen_w as f64).round() as i32;
        let sy = self.screen_origin_y
            + ((cy as f64 / self.frame_h.max(1) as f64) * self.screen_h as f64).round() as i32;
        (
            sx.clamp(
                self.screen_origin_x,
                self.screen_origin_x + self.screen_w - 1,
            ),
            sy.clamp(
                self.screen_origin_y,
                self.screen_origin_y + self.screen_h - 1,
            ),
        )
    }

    /// Convert logical frame coordinates `(fx, fy)` (`0..frame_w, 0..frame_h`) to window client
    /// coordinates `(cx, cy)` (`0..client_w, 0..client_h`) via `GetClientRect`.
    pub fn frame_to_client(&self, hwnd: win32::HWND, fx: i32, fy: i32) -> (i32, i32) {
        let mut r = win32::RECT::default();
        let (cw, ch) = if unsafe { win32::GetClientRect(hwnd, &mut r) } != 0 {
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if w > 0 && h > 0 {
                (w, h)
            } else {
                (self.screen_w, self.screen_h)
            }
        } else {
            (self.screen_w, self.screen_h)
        };
        scale_frame_to_client(fx, fy, self.frame_w, self.frame_h, cw, ch)
    }

    pub fn execute(&mut self, cmd: &Value) -> ExecOutcome {
        if self.cancel_flag.load(Ordering::Relaxed) {
            return ExecOutcome {
                status: "interrupted",
                summary: "interrupted".to_string(),
                finish: false,
                ui_note: None,
                code: None,
                output: None,
            };
        }

        let raw_type = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ctype = raw_type.strip_prefix("computer.").unwrap_or(raw_type);

        match ctype {
            "move" => {
                let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                self.do_move(nx, ny);
                ExecOutcome::ok(format!("move({},{})", self.cur_x, self.cur_y))
            }
            "click" | "double_click" | "right_click" | "middle_click" => {
                if cmd.get("x").is_some() && cmd.get("y").is_some() {
                    let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    self.do_move_instant(nx, ny);
                }
                let btn = match ctype {
                    "right_click" => "right",
                    "middle_click" => "middle",
                    _ => cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left"),
                };
                let count = if ctype == "double_click" {
                    2
                } else {
                    cmd.get("count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1)
                        .clamp(1, 5) as u32
                };
                let mods = extract_str_list(cmd.get("modifiers"));
                let mod_vks: Vec<u16> = mods.iter().filter_map(|m| map_vk(m)).collect();
                for &vk in &mod_vks {
                    self.send_vk(vk, false);
                }
                self.do_click(btn, count);
                for &vk in mod_vks.iter().rev() {
                    self.send_vk(vk, true);
                }
                ExecOutcome::ok(format!(
                    "click({}x{}@{},{})",
                    btn, count, self.cur_x, self.cur_y
                ))
            }
            "drag" => {
                let btn = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
                let path = self.resolve_drag_points(cmd);
                if path.len() >= 2 {
                    self.do_drag(&path, btn);
                    let last = *path.last().unwrap();
                    return ExecOutcome::ok(format!(
                        "drag({:?}->({},{}))",
                        path[0], last.0, last.1
                    ));
                }
                // Official Skydive stateful drag: `drag` with no coordinates presses & holds the
                // mouse button at the current pointer position; subsequent `move` commands drag
                // smoothly and `release` lifts the button.
                if !self.held_buttons.contains(btn) {
                    self.send_mouse_btn(btn, true);
                    self.held_buttons.insert(btn.to_string());
                }
                ExecOutcome::ok(format!("drag_hold({})", btn))
            }
            "scroll" => {
                if cmd.get("x").is_some() && cmd.get("y").is_some() {
                    let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    self.do_move_instant(nx, ny);
                }
                // Official Skydive convention: positive DY scrolls up; positive DX scrolls right.
                let dx = read_i32_any(cmd, &["dx", "delta_x", "scroll_x"]).unwrap_or(0);
                let dy = read_i32_any(cmd, &["dy", "delta_y", "scroll_y"]).unwrap_or(0);
                self.do_scroll(dx, dy);
                ExecOutcome::ok(format!("scroll(dx={},dy={})", dx, dy))
            }
            "text" | "type" => {
                let txt = cmd.get("text").and_then(|v| v.as_str()).unwrap_or("");
                self.do_text(txt);
                let preview: String = txt.chars().take(24).collect();
                ExecOutcome::ok(format!("text({:?})", preview))
            }
            "press" | "key" => {
                if let Some(keys) = cmd.get("keys").and_then(|v| v.as_array()) {
                    let list: Vec<String> = keys
                        .iter()
                        .filter_map(|k| k.as_str().map(|s| s.to_string()))
                        .collect();
                    self.do_hotkey(&list);
                    return ExecOutcome::ok(format!("hotkey({:?})", list));
                }
                let key = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mods = extract_str_list(cmd.get("modifiers"));
                if mods.is_empty() {
                    self.do_press_key(key);
                } else {
                    let mut combo = mods;
                    combo.push(key.to_string());
                    self.do_hotkey(&combo);
                }
                ExecOutcome::ok(format!("press({})", key))
            }
            "hotkey" | "keys" => {
                let list = extract_str_list(cmd.get("keys"));
                self.do_hotkey(&list);
                ExecOutcome::ok(format!("hotkey({:?})", list))
            }
            "hold" => {
                // Official Skydive semantics (verified in Skydive.exe):
                // `hold` keeps the key or mouse button pressed until a subsequent `release`
                // command clears holds. Only if an explicit `ms`/`duration_ms` is present do we
                // auto-release after sleeping.
                let explicit_ms = read_i32_any(cmd, &["ms", "duration_ms"]);

                if let Some(keys) = cmd.get("keys").and_then(|v| v.as_array()) {
                    let names: Vec<String> = keys
                        .iter()
                        .filter_map(|k| k.as_str().map(|s| s.to_string()))
                        .collect();
                    let vks: Vec<u16> = names.iter().filter_map(|k| map_vk(k)).collect();
                    for &vk in &vks {
                        if self.held_keys.insert(vk) {
                            self.send_vk(vk, false);
                        }
                    }
                    if let Some(ms_raw) = explicit_ms {
                        let ms = ms_raw.clamp(20, 5000) as u64;
                        self.cancellable_sleep(ms);
                        for &vk in vks.iter().rev() {
                            if self.held_keys.remove(&vk) {
                                self.send_vk(vk, true);
                            }
                        }
                        return ExecOutcome::ok(format!("hold({:?} {}ms)", names, ms));
                    }
                    return ExecOutcome::ok(format!("hold({:?})", names));
                }

                if let Some(key) = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                {
                    let Some(vk) = map_vk(key) else {
                        return ExecOutcome::failed(
                            format!("hold(unknown key {:?})", key),
                            "execution_failed",
                        );
                    };
                    if self.held_keys.insert(vk) {
                        self.send_vk(vk, false);
                    }
                    if let Some(ms_raw) = explicit_ms {
                        let ms = ms_raw.clamp(20, 5000) as u64;
                        self.cancellable_sleep(ms);
                        if self.held_keys.remove(&vk) {
                            self.send_vk(vk, true);
                        }
                        return ExecOutcome::ok(format!("hold({} {}ms)", key, ms));
                    }
                    return ExecOutcome::ok(format!("hold({})", key));
                }

                if cmd.get("x").is_some() && cmd.get("y").is_some() {
                    let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    self.do_move_instant(nx, ny);
                }
                let btn = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
                if self.held_buttons.insert(btn.to_string()) {
                    self.send_mouse_btn(btn, true);
                }
                if let Some(ms_raw) = explicit_ms {
                    let ms = ms_raw.clamp(20, 5000) as u64;
                    self.cancellable_sleep(ms);
                    if self.held_buttons.remove(btn) {
                        self.send_mouse_btn(btn, false);
                    }
                    return ExecOutcome::ok(format!("hold(btn={} {}ms)", btn, ms));
                }
                ExecOutcome::ok(format!("hold(btn={})", btn))
            }
            "release" => {
                if let Some(key) = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(vk) = map_vk(key) {
                        self.held_keys.remove(&vk);
                        self.send_vk(vk, true);
                    }
                    return ExecOutcome::ok(format!("release({})", key));
                }
                if let Some(btn) = cmd.get("button").and_then(|v| v.as_str()) {
                    self.held_buttons.remove(btn);
                    self.send_mouse_btn(btn, false);
                    return ExecOutcome::ok(format!("release(btn={})", btn));
                }
                self.release_all();
                ExecOutcome::ok("release_all()".to_string())
            }
            "sleep" => {
                let ms = read_i32_any(cmd, &["ms", "duration_ms"])
                    .unwrap_or(300)
                    .clamp(20, 4000) as u64;
                self.cancellable_sleep(ms);
                ExecOutcome::ok(format!("sleep({}ms)", ms))
            }
            "wait" => {
                let ms = if let Some(ts) = cmd.get("timestamp").and_then(|v| v.as_i64()) {
                    (ts - now_ntp_ms()).clamp(20, 4000) as u64
                } else {
                    read_i32_any(cmd, &["ms", "duration_ms"])
                        .unwrap_or(300)
                        .clamp(20, 4000) as u64
                };
                self.cancellable_sleep(ms);
                ExecOutcome::ok(format!("wait({}ms)", ms))
            }
            "inspect" => {
                self.force_keyframe.store(true, Ordering::SeqCst);
                ExecOutcome::ok("inspect(keyframe)".to_string())
            }
            "confirm" => {
                // Official Skydive ClickPacing review command (verified in Skydive.exe):
                // pauses for the optional review interval and MUST return
                // `"output": {"review": "elapsed"}` (or `"continued"`) in command.results.
                if let Some(ms_raw) = read_i32_any(cmd, &["ms", "duration_ms"]) {
                    let ms = ms_raw.clamp(0, 4000) as u64;
                    if ms > 0 {
                        self.cancellable_sleep(ms);
                    }
                }
                let msg = cmd
                    .get("title")
                    .or_else(|| cmd.get("message"))
                    .or_else(|| cmd.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Review elapsed");
                ExecOutcome {
                    status: "succeeded",
                    summary: format!("confirm({:?})", msg),
                    finish: false,
                    ui_note: Some(msg.to_string()),
                    code: None,
                    output: Some(json!({ "review": "elapsed" })),
                }
            }
            "confirm.cancel" => ExecOutcome::ok("confirm.cancel".to_string()),
            "stop" | "hangup" | "task.finish" | "done" => {
                self.release_all();
                ExecOutcome {
                    status: "succeeded",
                    summary: format!("finish({})", ctype),
                    finish: true,
                    ui_note: Some("Done".to_string()),
                    code: None,
                    output: None,
                }
            }
            "canvas.list" => ExecOutcome {
                status: "succeeded",
                summary: "canvas.list()".to_string(),
                finish: false,
                ui_note: None,
                code: None,
                output: Some(json!({ "canvases": [] })),
            },
            "ink" | "label" | "box" | "rect" | "line" | "platter" | "circle" | "arc"
            | "polyline" | "fill" | "canvas" | "annotations.clear" => {
                let note = cmd
                    .get("text")
                    .or_else(|| cmd.get("title"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_string());
                ExecOutcome {
                    status: "succeeded",
                    summary: match &note {
                        Some(t) => {
                            format!("{}({:?})", ctype, t.chars().take(48).collect::<String>())
                        }
                        None => format!("{}()", ctype),
                    },
                    finish: false,
                    ui_note: note,
                    code: None,
                    output: None,
                }
            }
            _ => ExecOutcome {
                status: "skipped",
                summary: format!("unsupported({})", raw_type),
                finish: false,
                ui_note: None,
                code: None,
                output: None,
            },
        }
    }

    pub fn release_all(&mut self) {
        let keys: Vec<u16> = self.held_keys.drain().collect();
        for vk in keys {
            self.send_vk(vk, true);
        }
        let btns: Vec<String> = self.held_buttons.drain().collect();
        for b in btns {
            self.send_mouse_btn(&b, false);
        }
        if let Some(ref hook) = self.bg_hook {
            hook.release_all();
        }
    }

    pub fn held_keys_vks(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self.held_keys.iter().copied().collect();
        v.sort_unstable();
        v
    }

    pub fn held_button_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.held_buttons.iter().cloned().collect();
        v.sort();
        v
    }

    pub fn sync_cursor_from_os(&mut self) {
        if self.target_hwnd.is_some() {
            return;
        }
        let mut pt = win32::POINT::default();
        if unsafe { win32::GetCursorPos(&mut pt) } != 0 {
            let fx = (((pt.x - self.screen_origin_x) as f64 / self.screen_w.max(1) as f64)
                * self.frame_w as f64)
                .round() as i32;
            let fy = (((pt.y - self.screen_origin_y) as f64 / self.screen_h.max(1) as f64)
                * self.frame_h as f64)
                .round() as i32;
            self.cur_x = fx.clamp(0, self.frame_w - 1);
            self.cur_y = fy.clamp(0, self.frame_h - 1);
        }
    }

    fn cancellable_sleep(&self, ms: u64) {
        let mut rem = ms;
        while rem > 0 && !self.cancel_flag.load(Ordering::Relaxed) {
            let slice = rem.min(25);
            std::thread::sleep(Duration::from_millis(slice));
            rem -= slice;
        }
    }

    fn resolve_xy(&self, cmd: &Value, def_x: i32, def_y: i32) -> (i32, i32) {
        let nx = resolve_coord(cmd.get("x"), def_x);
        let ny = resolve_coord(cmd.get("y"), def_y);
        (nx.clamp(0, self.frame_w - 1), ny.clamp(0, self.frame_h - 1))
    }

    fn resolve_drag_points(&self, cmd: &Value) -> Vec<(i32, i32)> {
        let mut pts = Vec::new();
        if let Some(arr) = cmd.get("points").and_then(|v| v.as_array()) {
            for p in arr {
                if let Some(xy) = parse_point(p) {
                    pts.push(xy);
                }
            }
        }
        if pts.is_empty() {
            if let (Some(f), Some(t)) = (
                cmd.get("from").and_then(parse_point),
                cmd.get("to").and_then(parse_point),
            ) {
                pts.push(f);
                pts.push(t);
            } else if cmd.get("x").is_some() && cmd.get("y").is_some() {
                pts.push((self.cur_x, self.cur_y));
                pts.push(self.resolve_xy(cmd, self.cur_x, self.cur_y));
            }
        }
        pts
    }

    fn do_move(&mut self, fx: i32, fy: i32) {
        let nx = fx.clamp(0, self.frame_w - 1);
        let ny = fy.clamp(0, self.frame_h - 1);
        if !self.held_buttons.is_empty() && (nx != self.cur_x || ny != self.cur_y) {
            // Smoothly interpolate pointer moves while a mouse button is held (official Skydive drag).
            let (x0, y0) = (self.cur_x, self.cur_y);
            let steps = 10;
            for s in 1..=steps {
                if self.cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let t = s as f64 / steps as f64;
                let ix = (x0 as f64 + (nx - x0) as f64 * t).round() as i32;
                let iy = (y0 as f64 + (ny - y0) as f64 * t).round() as i32;
                self.do_move_instant(ix, iy);
                #[cfg(not(test))]
                std::thread::sleep(Duration::from_millis(8));
            }
            return;
        }
        self.do_move_instant(nx, ny);
    }

    fn do_move_instant(&mut self, fx: i32, fy: i32) {
        let nx = fx.clamp(0, self.frame_w - 1);
        let ny = fy.clamp(0, self.frame_h - 1);
        self.cur_x = nx;
        self.cur_y = ny;

        #[cfg(test)]
        if self.dry_run {
            return;
        }

        if let Some(hwnd) = self.target_hwnd {
            let (cx, cy) = self.frame_to_client(hwnd, nx, ny);
            let (dx, dy) = match self.prev_client_pos {
                Some((px, py)) => (cx - px, cy - py),
                None => (0, 0),
            };
            self.prev_client_pos = Some((cx, cy));
            let (ch, lx, ly) = hit_child(hwnd, cx, cy);
            if let Some(ref hook) = self.bg_hook {
                hook.set_focused_child(ch as usize);
                hook.set_cursor(cx, cy);
                hook.mark_synthetic_window();
                if let Some(raw_lp) = hook.push_raw_mouse(MOUSE_MOVE_RELATIVE, 0, 0, dx, dy) {
                    unsafe {
                        win32::PostMessageW(hwnd, win32::WM_INPUT, 0, raw_lp);
                        if ch != hwnd {
                            win32::PostMessageW(ch, win32::WM_INPUT, 0, raw_lp);
                        }
                    }
                }
                let mut screen_pt = win32::POINT { x: cx, y: cy };
                if unsafe { win32::ClientToScreen(hwnd, &mut screen_pt) } != 0 {
                    hook.dispatch_ll_mouse(win32::WM_MOUSEMOVE, screen_pt.x, screen_pt.y, 0);
                }
            }
            let lp = pack_point_lparam(lx, ly);
            let wp = held_buttons_mk_mask(&self.held_buttons);
            unsafe {
                win32::PostMessageW(ch, win32::WM_MOUSEMOVE, wp, lp);
            }
        } else {
            let (sx, sy) = self.frame_to_screen(nx, ny);
            let vx = unsafe { win32::GetSystemMetrics(win32::SM_XVIRTUALSCREEN) };
            let vy = unsafe { win32::GetSystemMetrics(win32::SM_YVIRTUALSCREEN) };
            let vw = unsafe { win32::GetSystemMetrics(win32::SM_CXVIRTUALSCREEN).max(1) };
            let vh = unsafe { win32::GetSystemMetrics(win32::SM_CYVIRTUALSCREEN).max(1) };
            let ax = (((sx - vx) as i64 * 65535) / (vw - 1).max(1) as i64)
                .clamp(0, 65535) as i32;
            let ay = (((sy - vy) as i64 * 65535) / (vh - 1).max(1) as i64)
                .clamp(0, 65535) as i32;
            let mut flags = win32::MOUSEEVENTF_MOVE
                | win32::MOUSEEVENTF_ABSOLUTE
                | win32::MOUSEEVENTF_VIRTUALDESK;
            if self.held_buttons.contains("left") {
                flags |= win32::MOUSEEVENTF_LEFTDOWN;
            }
            if self.held_buttons.contains("right") {
                flags |= win32::MOUSEEVENTF_RIGHTDOWN;
            }
            if self.held_buttons.contains("middle") {
                flags |= win32::MOUSEEVENTF_MIDDLEDOWN;
            }
            send_inputs(&[win32::INPUT {
                r#type: win32::INPUT_MOUSE,
                u: win32::INPUT_UNION {
                    mi: win32::MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        mouseData: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }]);
        }
    }

    fn do_click(&mut self, button: &str, count: u32) {
        for _ in 0..count {
            self.send_mouse_btn(button, true);
            std::thread::sleep(Duration::from_millis(35));
            self.send_mouse_btn(button, false);
            std::thread::sleep(Duration::from_millis(45));
        }
    }

    fn do_drag(&mut self, pts: &[(i32, i32)], button: &str) {
        let (sx, sy) = pts[0];
        self.do_move_instant(sx, sy);
        std::thread::sleep(Duration::from_millis(30));
        self.send_mouse_btn(button, true);
        self.held_buttons.insert(button.to_string());
        for win in pts.windows(2) {
            let (x0, y0) = win[0];
            let (x1, y1) = win[1];
            let steps = 10;
            for s in 1..=steps {
                if self.cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let t = s as f64 / steps as f64;
                let ix = (x0 as f64 + (x1 - x0) as f64 * t).round() as i32;
                let iy = (y0 as f64 + (y1 - y0) as f64 * t).round() as i32;
                self.do_move_instant(ix, iy);
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        std::thread::sleep(Duration::from_millis(25));
        self.send_mouse_btn(button, false);
        self.held_buttons.remove(button);
    }

    fn do_scroll(&self, dx: i32, dy: i32) {
        if let Some(hwnd) = self.target_hwnd {
            let (cx, cy) = self.frame_to_client(hwnd, self.cur_x, self.cur_y);
            let (ch, lx, ly) = hit_child(hwnd, cx, cy);
            let mut screen_pt = win32::POINT { x: lx, y: ly };
            unsafe {
                win32::ClientToScreen(ch, &mut screen_pt);
            }
            if let Some(ref hook) = self.bg_hook {
                hook.set_focused_child(ch as usize);
                hook.set_cursor(cx, cy);
                if dy != 0 {
                    let wheel_u16 = dy as i16 as u16;
                    if let Some(raw_lp) =
                        hook.push_raw_mouse(MOUSE_MOVE_RELATIVE, RI_MOUSE_WHEEL, wheel_u16, 0, 0)
                    {
                        unsafe {
                            win32::PostMessageW(hwnd, win32::WM_INPUT, 0, raw_lp);
                            if ch != hwnd {
                                win32::PostMessageW(ch, win32::WM_INPUT, 0, raw_lp);
                            }
                        }
                    }
                    hook.dispatch_ll_mouse(
                        win32::WM_MOUSEWHEEL,
                        screen_pt.x,
                        screen_pt.y,
                        (wheel_u16 as u32) << 16,
                    );
                }
                if dx != 0 {
                    let wheel_u16 = dx as i16 as u16;
                    if let Some(raw_lp) =
                        hook.push_raw_mouse(MOUSE_MOVE_RELATIVE, RI_MOUSE_HWHEEL, wheel_u16, 0, 0)
                    {
                        unsafe {
                            win32::PostMessageW(hwnd, win32::WM_INPUT, 0, raw_lp);
                            if ch != hwnd {
                                win32::PostMessageW(ch, win32::WM_INPUT, 0, raw_lp);
                            }
                        }
                    }
                    hook.dispatch_ll_mouse(
                        win32::WM_MOUSEHWHEEL,
                        screen_pt.x,
                        screen_pt.y,
                        (wheel_u16 as u32) << 16,
                    );
                }
            }
            let lp = pack_point_lparam(screen_pt.x, screen_pt.y);
            let mk = held_buttons_mk_mask(&self.held_buttons) & 0xFFFF;
            if dy != 0 {
                let wp = ((((dy as i16 as u16) as usize) << 16) | mk) as win32::WPARAM;
                unsafe {
                    win32::PostMessageW(ch, win32::WM_MOUSEWHEEL, wp, lp);
                }
            }
            if dx != 0 {
                let wp = ((((dx as i16 as u16) as usize) << 16) | mk) as win32::WPARAM;
                unsafe {
                    win32::PostMessageW(ch, win32::WM_MOUSEHWHEEL, wp, lp);
                }
            }
            return;
        }
        if dy != 0 {
            send_inputs(&[win32::INPUT {
                r#type: win32::INPUT_MOUSE,
                u: win32::INPUT_UNION {
                    mi: win32::MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dy as win32::DWORD,
                        dwFlags: win32::MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }]);
        }
        if dx != 0 {
            send_inputs(&[win32::INPUT {
                r#type: win32::INPUT_MOUSE,
                u: win32::INPUT_UNION {
                    mi: win32::MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dx as win32::DWORD,
                        dwFlags: win32::MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }]);
        }
    }

    fn send_mouse_btn(&mut self, button: &str, down: bool) {
        #[cfg(test)]
        if self.dry_run {
            let _ = (button, down);
            return;
        }
        if let Some(hwnd) = self.target_hwnd {
            let (cx, cy) = self.frame_to_client(hwnd, self.cur_x, self.cur_y);
            let (ch, lx, ly) = hit_child(hwnd, cx, cy);
            if down {
                // Non-keyboard Win32 render surfaces (e.g. Qt5/cloud `"Static"` `RenderWindow`)
                // accept mouse events but ignore `WM_KEYDOWN`/`WM_CHAR`; keep keyboard focus on root.
                self.focused_hwnd = Some(if ch != hwnd && is_non_keyboard_child(ch) {
                    hwnd
                } else {
                    ch
                });
            }
            let lp = pack_point_lparam(lx, ly);
            let base_mk = held_buttons_mk_mask(&self.held_buttons);
            let (msg, wp, ri_btn) = match (button, down) {
                ("right", true) => (
                    win32::WM_RBUTTONDOWN,
                    base_mk | win32::MK_RBUTTON,
                    RI_MOUSE_RIGHT_BUTTON_DOWN,
                ),
                ("right", false) => (
                    win32::WM_RBUTTONUP,
                    base_mk & !win32::MK_RBUTTON,
                    RI_MOUSE_RIGHT_BUTTON_UP,
                ),
                ("middle", true) => (
                    win32::WM_MBUTTONDOWN,
                    base_mk | win32::MK_MBUTTON,
                    RI_MOUSE_MIDDLE_BUTTON_DOWN,
                ),
                ("middle", false) => (
                    win32::WM_MBUTTONUP,
                    base_mk & !win32::MK_MBUTTON,
                    RI_MOUSE_MIDDLE_BUTTON_UP,
                ),
                (_, true) => (
                    win32::WM_LBUTTONDOWN,
                    base_mk | win32::MK_LBUTTON,
                    RI_MOUSE_LEFT_BUTTON_DOWN,
                ),
                (_, false) => (
                    win32::WM_LBUTTONUP,
                    base_mk & !win32::MK_LBUTTON,
                    RI_MOUSE_LEFT_BUTTON_UP,
                ),
            };
            if let Some(ref hook) = self.bg_hook {
                hook.set_focused_child(ch as usize);
                hook.set_cursor(cx, cy);
                let _ = hook.set_mouse_button(button, down);
                hook.mark_synthetic_window();
                if let Some(raw_lp) = hook.push_raw_mouse(MOUSE_MOVE_RELATIVE, ri_btn, 0, 0, 0) {
                    unsafe {
                        win32::PostMessageW(hwnd, win32::WM_INPUT, 0, raw_lp);
                        if ch != hwnd {
                            win32::PostMessageW(ch, win32::WM_INPUT, 0, raw_lp);
                        }
                    }
                }
                let mut screen_pt = win32::POINT { x: cx, y: cy };
                if unsafe { win32::ClientToScreen(hwnd, &mut screen_pt) } != 0 {
                    hook.dispatch_ll_mouse(msg, screen_pt.x, screen_pt.y, 0);
                }
            }
            unsafe {
                win32::PostMessageW(ch, msg, wp, lp);
            }
            return;
        }
        let flag = match (button, down) {
            ("right", true) => win32::MOUSEEVENTF_RIGHTDOWN,
            ("right", false) => win32::MOUSEEVENTF_RIGHTUP,
            ("middle", true) => win32::MOUSEEVENTF_MIDDLEDOWN,
            ("middle", false) => win32::MOUSEEVENTF_MIDDLEUP,
            (_, true) => win32::MOUSEEVENTF_LEFTDOWN,
            (_, false) => win32::MOUSEEVENTF_LEFTUP,
        };
        send_inputs(&[win32::INPUT {
            r#type: win32::INPUT_MOUSE,
            u: win32::INPUT_UNION {
                mi: win32::MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flag,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
    }

    fn do_text(&self, text: &str) {
        let dst = match (self.focused_hwnd.or(self.target_hwnd), self.target_hwnd) {
            (Some(d), Some(root)) if d != root && is_non_keyboard_child(d) => Some(root),
            (other, _) => other,
        };
        if let Some(dst) = dst {
            for unit in text.encode_utf16() {
                if unit == 0x000A {
                    self.send_vk(0x0D, false);
                    self.send_vk(0x0D, true);
                } else {
                    unsafe {
                        win32::PostMessageW(dst, win32::WM_CHAR, unit as usize, 0);
                    }
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            return;
        }
        for unit in text.encode_utf16() {
            if unit == 0x000A {
                self.send_vk(0x0D, false);
                self.send_vk(0x0D, true);
                continue;
            }
            if unit == 0x0009 {
                self.send_vk(0x09, false);
                self.send_vk(0x09, true);
                continue;
            }
            send_inputs(&[
                win32::INPUT {
                    r#type: win32::INPUT_KEYBOARD,
                    u: win32::INPUT_UNION {
                        ki: win32::KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: win32::KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
                win32::INPUT {
                    r#type: win32::INPUT_KEYBOARD,
                    u: win32::INPUT_UNION {
                        ki: win32::KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: win32::KEYEVENTF_UNICODE | win32::KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
            ]);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn do_press_key(&self, key: &str) {
        if let Some(vk) = map_vk(key) {
            self.send_vk(vk, false);
            // Cloud/3D games poll at 30-60Hz; 45ms hold in targeted window mode prevents missed taps.
            let hold_ms = if self.target_hwnd.is_some() { 45 } else { 15 };
            std::thread::sleep(Duration::from_millis(hold_ms));
            self.send_vk(vk, true);
        } else if key.chars().count() == 1 {
            self.do_text(key);
        }
    }

    fn do_hotkey(&self, keys: &[String]) {
        let vks: Vec<u16> = keys.iter().filter_map(|k| map_vk(k)).collect();
        for &vk in &vks {
            self.send_vk(vk, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(25));
        for &vk in vks.iter().rev() {
            self.send_vk(vk, true);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn send_vk(&self, vk: u16, key_up: bool) {
        #[cfg(test)]
        if self.dry_run {
            let _ = (vk, key_up);
            return;
        }
        let dst = match (self.focused_hwnd.or(self.target_hwnd), self.target_hwnd) {
            (Some(d), Some(root)) if d != root && is_non_keyboard_child(d) => Some(root),
            (other, _) => other,
        };
        if let Some(dst) = dst {
            let scan = unsafe { win32::MapVirtualKeyW(vk as u32, win32::MAPVK_VK_TO_VSC) };
            let ext = is_extended_vk(vk);
            let msg = if key_up {
                win32::WM_KEYUP
            } else {
                win32::WM_KEYDOWN
            };
            if let Some(ref hook) = self.bg_hook {
                hook.set_key(vk, !key_up);
                if let Some(raw_lp) = hook.push_raw_key(vk, (scan & 0xFF) as u16, ext, key_up) {
                    let root_hwnd = self.target_hwnd.unwrap_or(dst);
                    unsafe {
                        win32::PostMessageW(root_hwnd, win32::WM_INPUT, 0, raw_lp);
                        if dst != root_hwnd {
                            win32::PostMessageW(dst, win32::WM_INPUT, 0, raw_lp);
                        }
                    }
                }
                let mut ll_flags: u32 = 0;
                if ext {
                    ll_flags |= 0x01; // LLKHF_EXTENDED
                }
                if key_up {
                    ll_flags |= 0x80; // LLKHF_UP
                }
                hook.dispatch_ll_key(msg, vk, (scan & 0xFF) as u16, ll_flags);
            }
            let lp = build_key_lparam(scan, ext, key_up);
            unsafe {
                win32::PostMessageW(dst, msg, vk as usize, lp);
            }
            return;
        }
        let mut flags = if key_up { win32::KEYEVENTF_KEYUP } else { 0 };
        let scan = unsafe { win32::MapVirtualKeyW(vk as u32, 4) };
        let use_scan = scan != 0 && scan >> 8 != 0xE1;
        if use_scan {
            flags |= win32::KEYEVENTF_SCANCODE;
        }
        if scan >> 8 == 0xE0 || (!use_scan && is_extended_vk(vk)) {
            flags |= win32::KEYEVENTF_EXTENDEDKEY;
        }
        send_inputs(&[win32::INPUT {
            r#type: win32::INPUT_KEYBOARD,
            u: win32::INPUT_UNION {
                ki: win32::KEYBDINPUT {
                    wVk: if use_scan { 0 } else { vk },
                    wScan: if use_scan { (scan & 0xff) as u16 } else { 0 },
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
    }
}

impl Drop for CommandExecutor {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Returns `true` if `hwnd` is a non-keyboard Win32 render surface class (e.g. `"Static"` used by
/// Qt5/ANGLE/cloud game wrappers for `RenderWindow`) that never handles `WM_KEYDOWN`/`WM_CHAR`.
fn is_non_keyboard_child(hwnd: win32::HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let mut buf = [0u16; 64];
    let n = unsafe { win32::GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..n as usize]);
    cls.eq_ignore_ascii_case("Static")
}

/// Pure helper scaling logical frame coordinates `(fx, fy)` (`0..frame_w, 0..frame_h`)
/// to client coordinates `(cx, cy)` (`0..client_w, 0..client_h`).
pub fn scale_frame_to_client(
    fx: i32,
    fy: i32,
    frame_w: i32,
    frame_h: i32,
    client_w: i32,
    client_h: i32,
) -> (i32, i32) {
    let fw = frame_w.max(1);
    let fh = frame_h.max(1);
    let cw = client_w.max(1);
    let ch = client_h.max(1);
    let clamped_x = fx.clamp(0, fw - 1);
    let clamped_y = fy.clamp(0, fh - 1);
    let cx = ((clamped_x as f64 / fw as f64) * cw as f64).round() as i32;
    let cy = ((clamped_y as f64 / fh as f64) * ch as f64).round() as i32;
    (cx.clamp(0, cw - 1), cy.clamp(0, ch - 1))
}

/// Build the Win32 `MK_*` button state bitmask from currently held button names.
pub fn held_buttons_mk_mask(held_buttons: &HashSet<String>) -> win32::WPARAM {
    let mut mask: win32::WPARAM = 0;
    if held_buttons.contains("left") {
        mask |= win32::MK_LBUTTON;
    }
    if held_buttons.contains("right") {
        mask |= win32::MK_RBUTTON;
    }
    if held_buttons.contains("middle") {
        mask |= win32::MK_MBUTTON;
    }
    mask
}

/// Pack signed 16-bit `(x, y)` coordinates into Win32 `LPARAM` (`MAKELPARAM`).
pub fn pack_point_lparam(x: i32, y: i32) -> win32::LPARAM {
    let lo = (x as i16 as u16) as u32;
    let hi = (y as i16 as u16) as u32;
    (((hi << 16) | lo) as usize) as win32::LPARAM
}

/// Build Win32 `WM_KEYDOWN` / `WM_KEYUP` `lParam`:
/// - bits 0..15: repeat count = 1
/// - bits 16..23: hardware scan code (`scan_code & 0xFF`)
/// - bit 24: extended key flag (`is_extended_vk`)
/// - bits 30 & 31: previous key state & transition state (set on key up)
pub fn build_key_lparam(scan_code: u32, extended: bool, key_up: bool) -> win32::LPARAM {
    let mut lp: u32 = 1;
    lp |= (scan_code & 0xFF) << 16;
    if extended {
        lp |= 1 << 24;
    }
    if key_up {
        lp |= (1 << 30) | (1 << 31);
    }
    (lp as usize) as win32::LPARAM
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_dry_executor() -> CommandExecutor {
        let mut ex = CommandExecutor::new(
            1280,
            720,
            0,
            0,
            1920,
            1080,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        ex.dry_run = true;
        ex
    }

    #[test]
    fn test_coord_scaling() {
        let ex = new_dry_executor();
        assert_eq!(ex.frame_to_screen(640, 360), (960, 540));
        assert_eq!(ex.frame_to_screen(0, 0), (0, 0));
        assert_eq!(ex.frame_to_screen(1280, 720), (1919, 1079));
    }

    #[test]
    fn test_hold_persists_until_release() {
        let mut ex = new_dry_executor();
        let out_hold = ex.execute(&json!({ "type": "hold", "key": "ctrl" }));
        assert_eq!(out_hold.status, "succeeded");
        assert!(ex.held_keys.contains(&0x11)); // VK_CONTROL remains held!

        let out_press = ex.execute(&json!({ "type": "press", "key": "c" }));
        assert_eq!(out_press.status, "succeeded");
        assert!(ex.held_keys.contains(&0x11)); // Still held after press

        let out_rel = ex.execute(&json!({ "type": "release" }));
        assert_eq!(out_rel.status, "succeeded");
        assert!(ex.held_keys.is_empty());
    }

    #[test]
    fn test_stateful_drag_move_release() {
        let mut ex = new_dry_executor();
        let out_drag = ex.execute(&json!({ "type": "drag", "button": "left" }));
        assert_eq!(out_drag.status, "succeeded");
        assert!(ex.held_buttons.contains("left"));

        let out_move = ex.execute(&json!({ "type": "move", "x": 590, "y": 634 }));
        assert_eq!(out_move.status, "succeeded");
        assert_eq!((ex.cur_x, ex.cur_y), (590, 634));
        assert!(ex.held_buttons.contains("left"));

        let out_rel = ex.execute(&json!({ "type": "release" }));
        assert_eq!(out_rel.status, "succeeded");
        assert!(ex.held_buttons.is_empty());
    }

    #[test]
    fn test_confirm_and_canvas_list_outputs() {
        let mut ex = new_dry_executor();
        let out_confirm = ex.execute(&json!({ "type": "confirm", "x": 400, "y": 300 }));
        assert_eq!(out_confirm.status, "succeeded");
        assert_eq!(out_confirm.output, Some(json!({ "review": "elapsed" })));

        let out_canvas = ex.execute(&json!({ "type": "canvas.list" }));
        assert_eq!(out_canvas.status, "succeeded");
        assert_eq!(out_canvas.output, Some(json!({ "canvases": [] })));
    }

    #[test]
    fn test_frame_to_client_scaling() {
        // 1280x720 logical frame -> 1920x1080 client area
        assert_eq!(scale_frame_to_client(0, 0, 1280, 720, 1920, 1080), (0, 0));
        assert_eq!(
            scale_frame_to_client(640, 360, 1280, 720, 1920, 1080),
            (960, 540)
        );
        assert_eq!(
            scale_frame_to_client(1280, 720, 1280, 720, 1920, 1080),
            (1919, 1079)
        );
        // 1280x720 -> smaller 800x600 window client area
        assert_eq!(
            scale_frame_to_client(640, 360, 1280, 720, 800, 600),
            (400, 300)
        );
        // Negative inputs clamp to 0
        assert_eq!(scale_frame_to_client(-20, -10, 1280, 720, 800, 600), (0, 0));
    }

    #[test]
    fn test_held_buttons_mk_mask() {
        let mut set = HashSet::new();
        assert_eq!(held_buttons_mk_mask(&set), 0);

        set.insert("left".to_string());
        assert_eq!(held_buttons_mk_mask(&set), win32::MK_LBUTTON);

        set.insert("right".to_string());
        assert_eq!(
            held_buttons_mk_mask(&set),
            win32::MK_LBUTTON | win32::MK_RBUTTON
        );

        set.insert("middle".to_string());
        assert_eq!(
            held_buttons_mk_mask(&set),
            win32::MK_LBUTTON | win32::MK_RBUTTON | win32::MK_MBUTTON
        );
    }

    #[test]
    fn test_build_key_lparam() {
        // Key down, non-extended, scan = 0x1E ('A') -> repeat=1 | (0x1E << 16)
        assert_eq!(build_key_lparam(0x1E, false, false), 0x001E_0001);
        // Key up, non-extended, scan = 0x1E -> bits 30 and 31 set
        assert_eq!(build_key_lparam(0x1E, false, true), 0xC01E_0001);
        // Key down, extended (e.g. Right Arrow, scan = 0x4D) -> bit 24 set
        assert_eq!(build_key_lparam(0x4D, true, false), 0x014D_0001);
        // Key up, extended -> bits 24, 30, 31 set
        assert_eq!(build_key_lparam(0x4D, true, true), 0xC14D_0001);
    }
}
