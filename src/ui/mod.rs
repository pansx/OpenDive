//! Minimalist always-on-top floating pill UI matching the Skydive floating capsule design.
//! Pairs a premultiplied ARGB `UpdateLayeredWindow` surface (`render.rs`) with an owned borderless
//! Win32 `EDIT` control (full CJK/English IME).

pub mod render;

use crate::core::accounts::SharedAppState;
use crate::core::logx;
use crate::core::session::{self, SessionConfig, SessionHandle, UiEvent};
use crate::media::capture;
use crate::platform::win32;
use crate::web;
use render::{
    blend_gdi_text, dist, draw_circle_aa, draw_continue_icon, draw_fill_stroke_pill, draw_mic_icon,
    draw_play_triangle, draw_rounded_rect_aa, draw_segment_aa, draw_shadow_pill, draw_sliders_icon,
    draw_spinner_arc, draw_wifi_alert_icon, measure_text_width, sd_rounded_box,
};
use std::collections::HashMap;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

const LOGICAL_W: f32 = 504.0;
const LOGICAL_H: f32 = 132.0;

// Top pill geometry (logical px, centered in canvas so bottom pill can expand wider for AI messages)
const TOP_X: f32 = 38.0;
const TOP_Y: f32 = 18.0;
const TOP_W: f32 = 418.0;
const TOP_H: f32 = 54.0;
const TOP_R: f32 = 27.0;

// Edit box region inside top pill (logical px)
const EDIT_X: f32 = 58.0;
const EDIT_Y: f32 = 32.0;
const EDIT_W: f32 = 224.0;
const EDIT_H: f32 = 26.0;

// Buttons (logical px)
const PANEL_CX: f32 = 304.0;
const PANEL_CY: f32 = 45.0;
const PANEL_R: f32 = 15.5;

const MIC_CX: f32 = 343.0;
const MIC_CY: f32 = 45.0;
const MIC_R: f32 = 16.5;

const ACT_CX: f32 = 388.0;
const ACT_CY: f32 = 45.0;
const ACT_R: f32 = 19.0;

const CONTINUE_CX: f32 = 426.0;
const CONTINUE_CY: f32 = 45.0;
const CONTINUE_R: f32 = 16.5;

const CLOSE_CX: f32 = 449.0;
const CLOSE_CY: f32 = 22.0;
const CLOSE_R: f32 = 12.5;

// Collapsed mini-pill geometry when Skydive is running:
// Keeps the Stop button fixed at (ACT_CX, ACT_CY) so hovering it expands smoothly with zero jump.
const MINI_X: f32 = ACT_CX - 27.0;
const MINI_Y: f32 = TOP_Y;
const MINI_W: f32 = 54.0;
const MINI_H: f32 = TOP_H;
const MINI_R: f32 = 27.0;
const MINI_CLOSE_CX: f32 = MINI_X + MINI_W - 2.0;
const MINI_CLOSE_CY: f32 = CLOSE_CY;

// Bottom status pill geometry (logical px)
const BOT_Y: f32 = 82.0;
const BOT_H: f32 = 38.0;
const BOT_R: f32 = 19.0;

const TIMER_ID: usize = 1;
const SMOKE_TIMER_ID: usize = 2;

#[derive(Clone, Debug)]
pub struct UiOptions {
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub fps: Option<u32>,
    pub force_no_mic: bool,
    pub initial_prompt: String,
    pub window_title: Option<String>,
    pub smoke_ui_ms: Option<u64>,
    pub ui_screenshot: Option<String>,
    pub preview_error: Option<String>,
    pub open_panel_on_start: bool,
    pub panel_bind: Option<String>,
    pub panel_port: Option<u16>,
    pub debug_mode: bool,
    pub debug_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum UiPhase {
    Idle,
    Connecting(String),
    Live {
        status: String,
        action: String,
        ai_message: String,
        rtt_ms: f64,
    },
    Finished(String),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Drag,
    Panel,
    Mic,
    Action,
    Continue,
    Close,
    Retry,
    StatusBar,
}

#[derive(Clone, Copy, Default)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF {
    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

struct RunningSession {
    handle: SessionHandle,
    ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    is_desktop: bool,
    target_binding: Option<crate::core::target::TargetBindingKey>,
    target_label: String,
    phase: UiPhase,
    record_override: Option<bool>,
    auto_continue_override: Option<bool>,
}

struct AppState {
    hwnd: win32::HWND,
    edit_hwnd: win32::HWND,
    orig_edit_proc: win32::WNDPROC,
    edit_bg_brush: win32::HBRUSH,
    edit_font: win32::HFONT,
    text_font: win32::HFONT,
    btn_font: win32::HFONT,
    scale: f32,
    win_w: i32,
    win_h: i32,
    win_x: i32,
    win_y: i32,

    opts: UiOptions,
    shared: Arc<SharedAppState>,
    phase: UiPhase,
    last_prompt: String,
    /// Notes (`ink`/`label` texts) seen in the most recent session, used by the Continue button
    /// to resume with context instead of starting a brand-new conversation.
    context_notes: Vec<String>,
    mic_enabled: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
    sessions: HashMap<String, RunningSession>,
    rt: tokio::runtime::Runtime,

    hover: Hit,
    hover_expanded: bool,
    edit_visible: bool,
    dragging: bool,
    drag_start_cursor: win32::POINT,
    drag_start_win: win32::POINT,
    tracking_leave: bool,
    anim_tick: u32,

    status_rect: RectF,
    retry_rect: RectF,
    dirty: bool,
    canvas: Vec<u32>,
}

impl AppState {
    fn is_active(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// While Skydive is running, collapse the pill to just Stop + Close unless
    /// the user hovered the Stop button to expand it.
    fn is_collapsed(&self) -> bool {
        self.is_active() && !self.hover_expanded
    }

    fn px(&self, logical: f32) -> i32 {
        (logical * self.scale).round() as i32
    }

    fn status_display_text(&self) -> Option<(String, bool)> {
        match &self.phase {
            UiPhase::Idle => None,
            UiPhase::Connecting(msg) => Some((msg.clone(), false)),
            UiPhase::Live {
                status,
                action,
                ai_message,
                rtt_ms,
            } => {
                if !ai_message.is_empty() {
                    return Some((ai_message.clone(), false));
                }
                let mut s = if *rtt_ms > 0.5 {
                    format!("Live · {:.0}ms", rtt_ms)
                } else {
                    status.clone()
                };
                if !action.is_empty() {
                    s.push_str(" · ");
                    s.push_str(action);
                }
                Some((s, false))
            }
            UiPhase::Finished(msg) => Some((msg.clone(), false)),
            UiPhase::Error(msg) => Some((shorten_error(msg), true)),
        }
    }

    fn hit_test_expanded(&self, lx: f32, ly: f32) -> Hit {
        if dist(lx, ly, CLOSE_CX, CLOSE_CY) <= CLOSE_R + 2.0 {
            return Hit::Close;
        }
        if dist(lx, ly, ACT_CX, ACT_CY) <= ACT_R + 1.0 {
            return Hit::Action;
        }
        if dist(lx, ly, CONTINUE_CX, CONTINUE_CY) <= CONTINUE_R + 1.0 {
            return Hit::Continue;
        }
        if dist(lx, ly, MIC_CX, MIC_CY) <= MIC_R + 1.0 {
            return Hit::Mic;
        }
        if dist(lx, ly, PANEL_CX, PANEL_CY) <= PANEL_R + 1.0 {
            return Hit::Panel;
        }
        if matches!(self.phase, UiPhase::Error(_)) && self.retry_rect.contains(lx, ly) {
            return Hit::Retry;
        }
        if self.status_rect.w > 0.0 && self.status_rect.contains(lx, ly) {
            return Hit::StatusBar;
        }
        if sd_rounded_box(
            lx - (TOP_X + TOP_W * 0.5),
            ly - (TOP_Y + TOP_H * 0.5),
            TOP_W * 0.5,
            TOP_H * 0.5,
            TOP_R,
        ) <= 0.0
        {
            return Hit::Drag;
        }
        Hit::None
    }

    fn hit_test(&self, lx: f32, ly: f32) -> Hit {
        if self.is_collapsed() {
            if dist(lx, ly, MINI_CLOSE_CX, MINI_CLOSE_CY) <= CLOSE_R + 2.0 {
                return Hit::Close;
            }
            if dist(lx, ly, ACT_CX, ACT_CY) <= ACT_R + 1.0 {
                return Hit::Action;
            }
            if sd_rounded_box(
                lx - (MINI_X + MINI_W * 0.5),
                ly - (MINI_Y + MINI_H * 0.5),
                MINI_W * 0.5,
                MINI_H * 0.5,
                MINI_R,
            ) <= 0.0
            {
                return Hit::Drag;
            }
            return Hit::None;
        }
        self.hit_test_expanded(lx, ly)
    }

    fn sync_edit_visibility(&mut self) {
        if self.edit_hwnd.is_null() {
            return;
        }
        let should_show = !self.is_collapsed();
        if should_show == self.edit_visible {
            return;
        }
        unsafe {
            if should_show {
                self.edit_visible = true;
                self.sync_edit_position();
                win32::ShowWindow(self.edit_hwnd, win32::SW_SHOWNOACTIVATE);
            } else {
                if win32::GetFocus() == self.edit_hwnd {
                    win32::SetFocus(ptr::null_mut());
                }
                win32::ShowWindow(self.edit_hwnd, win32::SW_HIDE);
                self.edit_visible = false;
            }
        }
    }

    fn update_hover_collapse_state(&mut self) {
        if !self.is_active() {
            if self.hover_expanded {
                self.hover_expanded = false;
            }
            self.sync_edit_visibility();
            return;
        }
        if !self.hover_expanded || self.dragging {
            self.sync_edit_visibility();
            return;
        }
        unsafe {
            // Keep expanded while user is typing in the input box.
            if !self.edit_hwnd.is_null() && win32::GetFocus() == self.edit_hwnd {
                return;
            }
            let mut pt = win32::POINT::default();
            if win32::GetCursorPos(&mut pt) == 0 {
                return;
            }
            let lx = (pt.x - self.win_x) as f32 / self.scale;
            let ly = (pt.y - self.win_y) as f32 / self.scale;
            let in_edit = lx >= EDIT_X - 4.0
                && lx <= EDIT_X + EDIT_W + 4.0
                && ly >= EDIT_Y - 4.0
                && ly <= EDIT_Y + EDIT_H + 4.0;
            if in_edit || self.hit_test_expanded(lx, ly) != Hit::None {
                return;
            }
        }
        self.hover_expanded = false;
        self.hover = Hit::None;
        self.sync_edit_visibility();
        self.dirty = true;
    }

    fn read_edit_text(&self) -> String {
        unsafe {
            let mut buf = [0u16; 1024];
            let n = win32::GetWindowTextW(self.edit_hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if n <= 0 {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..n as usize])
                .trim()
                .to_string()
        }
    }

    fn clear_edit_text(&self) {
        unsafe {
            let empty = win32::wide("");
            win32::SetWindowTextW(self.edit_hwnd, empty.as_ptr());
        }
    }

    fn start_session(&mut self, prompt: String) {
        let cid = self.shared.current_conversation_id();
        self.start_session_for(cid, prompt, None, None);
    }

    fn start_session_for(
        &mut self,
        conversation_id: String,
        prompt: String,
        record_override: Option<bool>,
        auto_continue_override: Option<bool>,
    ) {
        self.start_session_with_history(
            conversation_id,
            prompt,
            Vec::new(),
            record_override,
            auto_continue_override,
        );
    }

    fn start_session_with_history(
        &mut self,
        conversation_id: String,
        prompt: String,
        prior_history: Vec<crate::core::accounts::AgentChatMessage>,
        record_override: Option<bool>,
        auto_continue_override: Option<bool>,
    ) {
        self.start_session_with_summary(
            conversation_id,
            prompt,
            prior_history,
            None,
            0,
            record_override,
            auto_continue_override,
        );
    }

    fn start_session_with_summary(
        &mut self,
        conversation_id: String,
        prompt: String,
        prior_history: Vec<crate::core::accounts::AgentChatMessage>,
        precomputed_summary: Option<String>,
        reconnect_attempt: u32,
        record_override: Option<bool>,
        auto_continue_override: Option<bool>,
    ) {
        // Stop any previous run of this same logical conversation and clear stale frames.
        self.stop_session_for(&conversation_id);
        self.shared.clear_latest_frame_for(&conversation_id);

        let bound = self.shared.target.current_for(&conversation_id);
        let target_binding = bound
            .as_ref()
            .map(|b| crate::core::target::TargetBindingKey {
                hwnd: b.hwnd,
                mode: b.mode,
            });
        let target_label = self.shared.target.describe_binding_for(&conversation_id);
        let is_desktop = bound.is_none() && self.opts.window_title.is_none();
        if is_desktop {
            // Only one foreground desktop session may control the physical mouse at a time;
            // keep all other background bound-window sessions running concurrently!
            let desktop_ids: Vec<String> = self
                .sessions
                .iter()
                .filter(|(_, rs)| rs.is_desktop)
                .map(|(id, _)| id.clone())
                .collect();
            for old_id in desktop_ids {
                self.stop_session_for(&old_id);
            }
        }

        self.last_prompt = prompt.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mic_enabled = self.mic_enabled.clone();
        let mic_level = self.mic_level.clone();
        let (steer_tx, steer_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();

        let settings = self.shared.store.lock().unwrap().settings();
        let cfg = SessionConfig {
            conversation_id: conversation_id.clone(),
            prompt,
            model: self.opts.model.clone().unwrap_or(settings.model),
            reasoning: self.opts.reasoning.clone().unwrap_or(settings.reasoning),
            fps: self.opts.fps.unwrap_or(settings.fps).clamp(1, 30),
            width: 1280,
            height: 720,
            window_title: self.opts.window_title.clone(),
            proof_file: None,
            save_frame: None,
            timeout_secs: None,
            enable_mic: !self.opts.force_no_mic && settings.enable_mic && is_desktop,
            proxy_override: settings.proxy_override,
            debug_mode: self.opts.debug_mode || settings.debug_mode,
            debug_dir: self.opts.debug_dir.clone().or(settings.debug_dir),
            record_override,
            auto_continue_override,
            idle_continue_secs: settings.idle_continue_secs,
            idle_stop_secs: settings.idle_stop_secs,
            prior_history,
            precomputed_summary,
            reconnect_attempt,
        };

        let connecting_label = if let Some(b) = bound {
            logx::info(
                "UI",
                &format!(
                    "Launching concurrent background session {} targeting '{}' [{}] (HWND 0x{:X}, {}x{})",
                    conversation_id, b.title, b.exe_name, b.hwnd, b.client_w, b.client_h
                ),
            );
            format!("Connecting [{}]…", b.title)
        } else {
            logx::info(
                "UI",
                &format!(
                    "Launching foreground desktop session {}",
                    conversation_id
                ),
            );
            "Connecting to Skydive…".to_string()
        };

        let init_phase = UiPhase::Connecting(connecting_label);
        self.hover_expanded = false;
        self.sessions.insert(
            conversation_id.clone(),
            RunningSession {
                handle: SessionHandle {
                    stop_flag: stop_flag.clone(),
                    steer_tx,
                },
                ui_rx,
                is_desktop,
                target_binding,
                target_label,
                phase: init_phase.clone(),
                record_override,
                auto_continue_override,
            },
        );
        self.sync_pill_phase();
        self.sync_edit_visibility();

        let shared = self.shared.clone();
        self.rt.spawn(async move {
            let _ = session::run_session(
                cfg,
                shared,
                stop_flag,
                mic_enabled,
                mic_level,
                steer_rx,
                ui_tx,
            )
            .await;
        });
        self.render();
    }

    fn sync_pill_phase(&mut self) {
        let cur_id = self.shared.current_conversation_id();
        if let Some(rs) = self.sessions.get(&cur_id) {
            self.phase = rs.phase.clone();
        } else if let Some(rs) = self.sessions.values().next() {
            if self.sessions.len() > 1 {
                self.phase = UiPhase::Live {
                    status: format!("{} 个后台会话运行中", self.sessions.len()),
                    action: String::new(),
                    ai_message: String::new(),
                    rtt_ms: 0.0,
                };
            } else {
                self.phase = rs.phase.clone();
            }
        }
        self.dirty = true;
    }

    fn on_open_panel(&self) {
        if let Some(url) = self.shared.panel_url() {
            logx::info("UI", &format!("Opening management panel: {}", url));
            web::open_in_browser(&url);
        }
    }

    fn stop_session_for(&mut self, conversation_id: &str) {
        if let Some(rs) = self.sessions.remove(conversation_id) {
            rs.handle.stop();
        }
        if self.sessions.is_empty() {
            self.mic_level.store(0.0f32.to_bits(), Ordering::Relaxed);
            self.hover_expanded = false;
            self.sync_edit_visibility();
        }
    }

    fn stop_session_internal(&mut self) {
        for (_, rs) in self.sessions.drain() {
            rs.handle.stop();
        }
        self.mic_level.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.hover_expanded = false;
        self.sync_edit_visibility();
    }

    fn on_submit(&mut self) {
        let text = self.read_edit_text();
        let cur_id = self.shared.current_conversation_id();
        if let Some(rs) = self.sessions.get(&cur_id) {
            if !text.is_empty() {
                let now_binding = self.shared.target.binding_key_for(&cur_id);
                if self.opts.window_title.is_none() && now_binding != rs.target_binding {
                    let old_label = rs.target_label.clone();
                    let new_label = self.shared.target.describe_binding_for(&cur_id);
                    let rec_ov = rs.record_override;
                    let ac_ov = rs.auto_continue_override;
                    self.clear_edit_text();
                    self.shared.push_agent_message_for(&cur_id, "user", text.clone());
                    self.shared.push_agent_message_for(
                        &cur_id,
                        "system",
                        format!(
                            "检测到绑定方式已变更（{} → {}），已切换目标并重启会话",
                            old_label, new_label
                        ),
                    );
                    let mut prior_history: Vec<_> = self
                        .shared
                        .agent_history()
                        .into_iter()
                        .filter(|item| item.conversation_id == cur_id && item.role != "recording")
                        .collect();
                    if prior_history
                        .last()
                        .is_some_and(|m| m.role == "system" && m.text.starts_with("检测到绑定方式已变更"))
                    {
                        prior_history.pop();
                    }
                    if prior_history
                        .last()
                        .is_some_and(|m| m.role == "user" && m.text == text)
                    {
                        prior_history.pop();
                    }
                    self.start_session_with_history(cur_id, text, prior_history, rec_ov, ac_ov);
                    return;
                }
                rs.handle.steer(text);
                self.clear_edit_text();
            }
        } else {
            let prompt = if text.is_empty() {
                String::new()
            } else {
                self.clear_edit_text();
                self.context_notes.clear();
                text
            };
            self.start_session(prompt);
        }
    }

    fn on_action_button(&mut self) {
        if self.is_active() {
            let active_ids: Vec<String> = self.sessions.keys().cloned().collect();
            self.stop_session_internal();
            for cid in active_ids {
                self.shared
                    .push_agent_message_for(&cid, "system", "已手动停止当前会话".to_string());
            }
            self.phase = UiPhase::Finished("Stopped".to_string());
            self.dirty = true;
            self.render();
        } else {
            let text = self.read_edit_text();
            if !text.is_empty() {
                self.clear_edit_text();
                self.context_notes.clear();
            }
            self.start_session(text);
        }
    }

    fn on_retry(&mut self) {
        let prompt = self.last_prompt.clone();
        self.start_session(prompt);
    }

    /// True when there is a previous session we can resume (task prompt and/or notes).
    fn has_continue_context(&self) -> bool {
        !self.is_active() && (!self.last_prompt.trim().is_empty() || !self.context_notes.is_empty())
    }

    /// Build the prompt for the Continue button: original task + the last notes from the
    /// previous session, so the new connection picks up where the old one stopped.
    fn build_continue_prompt(&self) -> String {
        let mut s = String::new();
        let base = self.last_prompt.trim();
        if !base.is_empty() {
            s.push_str("继续上一次会话中未完成的任务，不要重新开始。\n\n【原任务】\n");
            s.push_str(base);
            s.push('\n');
        }
        if !self.context_notes.is_empty() {
            s.push_str("\n【上一次会话的最后进展】\n");
            for note in self
                .context_notes
                .iter()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .iter()
                .rev()
            {
                s.push_str("- ");
                s.push_str(note.trim());
                s.push('\n');
            }
        }
        s.push_str("\n请从中断处继续完成任务。");
        s
    }

    fn on_continue_button(&mut self) {
        if self.is_active() {
            return;
        }
        if !self.has_continue_context() {
            // Nothing to resume: fall back to whatever is typed in the edit box.
            let text = self.read_edit_text();
            if !text.is_empty() {
                self.clear_edit_text();
                self.start_session(text);
            }
            return;
        }
        let base_prompt = self.last_prompt.clone();
        let prompt = self.build_continue_prompt();
        // The previous notes are now folded into the prompt; start fresh for the new session.
        self.context_notes.clear();
        self.start_session(prompt);
        // Keep the original task prompt so Retry still re-sends the real task.
        self.last_prompt = base_prompt;
    }

    fn on_toggle_mic(&mut self) {
        let next = !self.mic_enabled.load(Ordering::Relaxed);
        self.mic_enabled.store(next, Ordering::Relaxed);
        if !next {
            self.mic_level.store(0.0f32.to_bits(), Ordering::Relaxed);
        }
        logx::info(
            "UI",
            &format!("Microphone {}", if next { "ON" } else { "MUTED" }),
        );
        self.dirty = true;
        self.render();
    }

    fn poll_events(&mut self) {
        for stop_target in self.shared.take_web_stop_requests() {
            match stop_target {
                Some(cid) => {
                    let was_running = self.sessions.contains_key(&cid);
                    self.stop_session_for(&cid);
                    if was_running {
                        self.shared.push_agent_message_for(
                            &cid,
                            "system",
                            "已手动停止当前会话".to_string(),
                        );
                    }
                }
                None => {
                    let active_ids: Vec<String> = self.sessions.keys().cloned().collect();
                    self.stop_session_internal();
                    for cid in active_ids {
                        self.shared.push_agent_message_for(
                            &cid,
                            "system",
                            "已手动停止当前会话".to_string(),
                        );
                    }
                }
            }
            if self.sessions.is_empty() {
                self.phase = UiPhase::Finished("Stopped".to_string());
                self.dirty = true;
            } else {
                self.sync_pill_phase();
            }
        }
        for cmd in self.shared.take_web_commands() {
            let conversation_id = cmd.conversation_id;
            let text = cmd.text;
            let record = cmd.record;
            let mut auto_continue = cmd.auto_continue;
            let mut record_override = if record { Some(true) } else { None };
            let reset = cmd.reset;
            let now_binding = self.shared.target.binding_key_for(&conversation_id);
            if !reset {
                let binding_changed = self
                    .sessions
                    .get(&conversation_id)
                    .map(|rs| self.opts.window_title.is_none() && now_binding != rs.target_binding)
                    .unwrap_or(false);
                if binding_changed {
                    let (old_label, prev_rec, prev_ac) = self
                        .sessions
                        .get(&conversation_id)
                        .map(|rs| {
                            (
                                rs.target_label.clone(),
                                rs.record_override,
                                rs.auto_continue_override,
                            )
                        })
                        .unwrap_or_else(|| ("未知模式".to_string(), None, None));
                    let new_label = self.shared.target.describe_binding_for(&conversation_id);
                    if record_override.is_none() {
                        record_override = prev_rec;
                    }
                    if auto_continue.is_none() {
                        auto_continue = prev_ac;
                    }
                    self.stop_session_for(&conversation_id);
                    self.shared.push_agent_message_for(
                        &conversation_id,
                        "system",
                        format!(
                            "检测到绑定方式已变更（{} → {}），已切换目标并重启会话",
                            old_label, new_label
                        ),
                    );
                    logx::info(
                        "WEB",
                        &format!(
                            "Binding changed on user input for live session {} ({} -> {}); restarting session to apply new target",
                            conversation_id, old_label, new_label
                        ),
                    );
                } else if let Some(rs) = self.sessions.get_mut(&conversation_id) {
                    rs.record_override = if record { Some(true) } else { rs.record_override };
                    if auto_continue.is_some() {
                        rs.auto_continue_override = auto_continue;
                    }
                    if rs
                        .handle
                        .steer_with_options(text.clone(), record, auto_continue)
                    {
                        logx::info(
                            "WEB",
                            &format!(
                                "Agent message sent to active session {} ({} chars, record={}, auto_continue={:?})",
                                conversation_id,
                                text.chars().count(),
                                record,
                                auto_continue
                            ),
                        );
                    }
                    continue;
                }
            } else if self.sessions.contains_key(&conversation_id) {
                self.stop_session_for(&conversation_id);
                logx::info(
                    "WEB",
                    &format!(
                        "Resetting live session {} (preserving chat history for gpt-6.3-astra low summary)",
                        conversation_id
                    ),
                );
            }

            if let Ok(mut active) = self.shared.active_conversation_id.lock() {
                *active = Some(conversation_id.clone());
            }
            let history = self.shared.agent_history();
            let mut session_history: Vec<_> = history
                .into_iter()
                .filter(|item| item.conversation_id == conversation_id && item.role != "recording")
                .collect();
            // Exclude any trailing binding-switch system notice + the just-enqueued latest user
            // message so `prior_history` contains only earlier turns to summarize.
            if session_history
                .last()
                .is_some_and(|m| m.role == "system" && m.text.starts_with("检测到绑定方式已变更"))
            {
                session_history.pop();
            }
            if !text.trim().is_empty()
                && session_history
                    .last()
                    .is_some_and(|m| m.role == "user" && m.text == text)
            {
                session_history.pop();
            }
            logx::info(
                "WEB",
                &format!(
                    "Starting agent session {} from WebUI ({} chars, reset={}, prior_msgs={}, record={}, auto_continue={:?}, concurrent_total={})",
                    conversation_id,
                    text.chars().count(),
                    reset,
                    session_history.len(),
                    record,
                    auto_continue,
                    self.sessions.len() + 1
                ),
            );
            self.start_session_with_history(
                conversation_id,
                text,
                session_history,
                record_override,
                auto_continue,
            );
        }

        let mut drained: Vec<(String, UiEvent)> = Vec::new();
        for (cid, rs) in &mut self.sessions {
            while let Ok(ev) = rs.ui_rx.try_recv() {
                drained.push((cid.clone(), ev));
            }
        }
        let mut finished_ids: Vec<(String, UiPhase)> = Vec::new();
        let mut auto_reset_ids: Vec<(String, String, Option<String>, u32)> = Vec::new();
        for (cid, ev) in drained {
            match ev {
                UiEvent::Connecting(msg) => {
                    if let Some(rs) = self.sessions.get_mut(&cid) {
                        rs.phase = UiPhase::Connecting(msg);
                    }
                    self.sync_pill_phase();
                }
                UiEvent::Live { status, session_id } => {
                    self.shared.bind_pending_agent_messages_for(&cid, &session_id);
                    if let Some(rs) = self.sessions.get_mut(&cid) {
                        rs.phase = UiPhase::Live {
                            status,
                            action: String::new(),
                            ai_message: String::new(),
                            rtt_ms: 0.0,
                        };
                    }
                    self.sync_pill_phase();
                }
                UiEvent::ActionUpdate(act) => {
                    self.shared
                        .push_agent_message_for(&cid, "agent", format!("执行：{act}"));
                    if let Some(rs) = self.sessions.get_mut(&cid) {
                        if let UiPhase::Live {
                            action, ai_message, ..
                        } = &mut rs.phase
                        {
                            if !act.starts_with("move(") {
                                ai_message.clear();
                            }
                            *action = act;
                        }
                    }
                    self.sync_pill_phase();
                }
                UiEvent::AutoContinue {
                    count,
                    text,
                    reason,
                } => {
                    self.shared.push_agent_message_for(
                        &cid,
                        "auto",
                        format!("{}（自动继续 #{} · {}）", text, count, reason),
                    );
                    if let Some(rs) = self.sessions.get_mut(&cid) {
                        if let UiPhase::Live { action, .. } = &mut rs.phase {
                            *action = format!("Auto-continue #{}", count);
                        }
                    }
                    self.sync_pill_phase();
                }
                UiEvent::AiMessage(msg) => {
                    self.shared.push_agent_message_for(&cid, "agent", msg.clone());
                    if let Some(rs) = self.sessions.get_mut(&cid) {
                        if let UiPhase::Live { ai_message, .. } = &mut rs.phase {
                            *ai_message = msg.clone();
                        }
                    }
                    let t = msg.trim();
                    if !t.is_empty()
                        && self
                            .context_notes
                            .last()
                            .map(|l| l.trim() != t)
                            .unwrap_or(true)
                    {
                        self.context_notes.push(t.to_string());
                        if self.context_notes.len() > 24 {
                            self.context_notes.remove(0);
                        }
                    }
                    self.sync_pill_phase();
                }
                UiEvent::Stats { rtt_ms: rtt, .. } => {
                    if let Some(rs) = self.sessions.get_mut(&cid) {
                        if let UiPhase::Live { rtt_ms, .. } = &mut rs.phase {
                            *rtt_ms = rtt;
                        }
                    }
                    self.sync_pill_phase();
                }
                UiEvent::AutoReset {
                    reason,
                    precomputed_summary,
                    reconnect_attempt,
                } => {
                    auto_reset_ids.push((cid, reason, precomputed_summary, reconnect_attempt));
                }
                UiEvent::Finished(msg) => {
                    let display_notice = match msg.trim() {
                        "" | "Cancelled" => None,
                        "Done" => Some("任务已完成（Done）".to_string()),
                        "Stopped" => Some("会话已停止".to_string()),
                        "Disconnected" => {
                            Some("连接已断开（WebRTC DataChannel closed）".to_string())
                        }
                        other => Some(other.to_string()),
                    };
                    if let Some(notice) = display_notice {
                        self.shared.push_agent_message_for(&cid, "system", notice);
                    }
                    finished_ids.push((cid, UiPhase::Finished(msg)));
                }
                UiEvent::Error(msg) => {
                    self.shared
                        .push_agent_message_for(&cid, "system", format!("错误：{}", msg));
                    finished_ids.push((cid, UiPhase::Error(msg)));
                }
            }
        }
        for (cid, _reason, precomputed_summary, reconnect_attempt) in auto_reset_ids {
            let (rec_ov, ac_ov, old_binding, old_label) = self
                .sessions
                .remove(&cid)
                .map(|rs| {
                    (
                        rs.record_override,
                        rs.auto_continue_override,
                        rs.target_binding,
                        rs.target_label,
                    )
                })
                .unwrap_or((None, None, None, "前台模式（全屏桌面）".to_string()));
            let now_binding = self.shared.target.binding_key_for(&cid);
            if self.opts.window_title.is_none() && now_binding != old_binding {
                let new_label = self.shared.target.describe_binding_for(&cid);
                logx::info(
                    "UI",
                    &format!(
                        "Auto-reset detected binding change for session {} ({} -> {}); switching target",
                        cid, old_label, new_label
                    ),
                );
                self.shared.push_agent_message_for(
                    &cid,
                    "system",
                    format!(
                        "自动重置检测到绑定方式已变更（{} → {}），已切换目标继续运行",
                        old_label, new_label
                    ),
                );
            }
            let prior_history: Vec<_> = self
                .shared
                .agent_history()
                .into_iter()
                .filter(|item| item.conversation_id == cid && item.role != "recording")
                .collect();
            self.start_session_with_summary(
                cid,
                String::new(),
                prior_history,
                precomputed_summary,
                reconnect_attempt,
                rec_ov,
                ac_ov,
            );
        }
        if !finished_ids.is_empty() {
            let cur_id = self.shared.current_conversation_id();
            for (cid, final_phase) in finished_ids {
                self.sessions.remove(&cid);
                if cid == cur_id || self.sessions.is_empty() {
                    self.phase = final_phase;
                }
            }
            if !self.sessions.is_empty() {
                self.sync_pill_phase();
            } else {
                self.hover_expanded = false;
                self.sync_edit_visibility();
                self.dirty = true;
            }
        }
        self.update_hover_collapse_state();
    }

    fn sync_edit_position(&self) {
        if self.edit_hwnd.is_null() {
            return;
        }
        let flags = if self.is_collapsed() {
            win32::SWP_NOACTIVATE | win32::SWP_HIDEWINDOW
        } else {
            win32::SWP_NOACTIVATE | win32::SWP_SHOWWINDOW
        };
        unsafe {
            win32::SetWindowPos(
                self.edit_hwnd,
                win32::HWND_TOPMOST,
                self.win_x + self.px(EDIT_X),
                self.win_y + self.px(EDIT_Y),
                self.px(EDIT_W),
                self.px(EDIT_H),
                flags,
            );
        }
    }

    fn render(&mut self) {
        self.sync_edit_visibility();
        let w = self.win_w as usize;
        let h = self.win_h as usize;
        if self.canvas.len() != w * h {
            self.canvas.resize(w * h, 0);
        } else {
            self.canvas.fill(0);
        }

        let s = self.scale;

        if self.is_collapsed() {
            self.status_rect = RectF::default();
            self.retry_rect = RectF::default();

            // Compact mini pill: only Stop button + top-right Close button
            draw_shadow_pill(
                &mut self.canvas,
                w,
                h,
                MINI_X * s,
                MINI_Y * s,
                MINI_W * s,
                MINI_H * s,
                MINI_R * s,
                3.0 * s,
                9.0 * s,
                0.15,
            );
            draw_fill_stroke_pill(
                &mut self.canvas,
                w,
                h,
                MINI_X * s,
                MINI_Y * s,
                MINI_W * s,
                MINI_H * s,
                MINI_R * s,
                (255, 255, 255),
                (221, 225, 230),
                1.0 * s,
            );

            // Subtle live pulse halo around Stop button
            let acx = ACT_CX * s;
            let acy = ACT_CY * s;
            let pulse = 0.5 + 0.5 * ((self.anim_tick as f32) * 0.22).sin();
            draw_circle_aa(
                &mut self.canvas,
                w,
                h,
                acx,
                acy,
                (ACT_R + 2.0 + pulse * 1.8) * s,
                239,
                68,
                68,
                0.16 + pulse * 0.12,
            );

            let act_col = if self.hover == Hit::Action {
                (18, 18, 20)
            } else {
                (38, 38, 40)
            };
            draw_circle_aa(
                &mut self.canvas,
                w,
                h,
                acx,
                acy,
                ACT_R * s,
                act_col.0,
                act_col.1,
                act_col.2,
                1.0,
            );
            let sq = 6.2 * s;
            draw_rounded_rect_aa(
                &mut self.canvas,
                w,
                h,
                acx,
                acy,
                sq,
                sq,
                2.2 * s,
                255,
                255,
                255,
                1.0,
            );

            // Compact top-right × Close button
            let ccx = MINI_CLOSE_CX * s;
            let ccy = MINI_CLOSE_CY * s;
            draw_shadow_pill(
                &mut self.canvas,
                w,
                h,
                (MINI_CLOSE_CX - CLOSE_R) * s,
                (MINI_CLOSE_CY - CLOSE_R) * s,
                CLOSE_R * 2.0 * s,
                CLOSE_R * 2.0 * s,
                CLOSE_R * s,
                1.5 * s,
                4.5 * s,
                0.14,
            );
            let close_bg = if self.hover == Hit::Close {
                (243, 244, 246)
            } else {
                (255, 255, 255)
            };
            draw_fill_stroke_pill(
                &mut self.canvas,
                w,
                h,
                (MINI_CLOSE_CX - CLOSE_R) * s,
                (MINI_CLOSE_CY - CLOSE_R) * s,
                CLOSE_R * 2.0 * s,
                CLOSE_R * 2.0 * s,
                CLOSE_R * s,
                close_bg,
                (221, 225, 230),
                1.0 * s,
            );
            let xr = 4.0 * s;
            let xw = 1.45 * s;
            draw_segment_aa(
                &mut self.canvas,
                w,
                h,
                ccx - xr,
                ccy - xr,
                ccx + xr,
                ccy + xr,
                xw,
                (43, 47, 54),
            );
            draw_segment_aa(
                &mut self.canvas,
                w,
                h,
                ccx + xr,
                ccy - xr,
                ccx - xr,
                ccy + xr,
                xw,
                (43, 47, 54),
            );

            self.present_layered_canvas();
            self.dirty = false;
            return;
        }

        let mic_on = self.mic_enabled.load(Ordering::Relaxed);
        let mic_lvl = f32::from_bits(self.mic_level.load(Ordering::Relaxed)).clamp(0.0, 1.0);

        let status_text_opt = self.status_display_text();
        let mut retry_rect = RectF::default();
        let mut status_rect = RectF::default();
        let mut text_rect_px = win32::RECT::default();
        let mut btn_rect_px = win32::RECT::default();

        if let Some((ref st_text, is_err)) = status_text_opt {
            let retry_w = if is_err { 64.0 } else { 0.0 };
            let icon_space = 32.0;
            let right_pad = if is_err { 8.0 } else { 18.0 };
            let gap = if is_err { 10.0 } else { 0.0 };
            let max_pill_w = LOGICAL_W - 28.0;
            let max_text_w = max_pill_w - icon_space - gap - retry_w - right_pad;

            let measured_w_px = measure_text_width(self.text_font, st_text);
            let text_w = (measured_w_px as f32 / s).min(max_text_w).max(52.0);
            let pill_w = (icon_space + text_w + gap + retry_w + right_pad).min(max_pill_w);
            let pill_x = TOP_X + (TOP_W - pill_w) * 0.5;

            status_rect = RectF {
                x: pill_x,
                y: BOT_Y,
                w: pill_w,
                h: BOT_H,
            };
            text_rect_px = win32::RECT {
                left: ((pill_x + icon_space) * s).round() as i32,
                top: (BOT_Y * s).round() as i32,
                right: ((pill_x + icon_space + text_w + 2.0) * s).round() as i32,
                bottom: ((BOT_Y + BOT_H) * s).round() as i32,
            };

            if is_err {
                let bh = 26.0;
                let bx = pill_x + pill_w - right_pad - retry_w;
                let by = BOT_Y + (BOT_H - bh) * 0.5;
                retry_rect = RectF {
                    x: bx,
                    y: by,
                    w: retry_w,
                    h: bh,
                };
                btn_rect_px = win32::RECT {
                    left: (bx * s).round() as i32,
                    top: (by * s).round() as i32,
                    right: ((bx + retry_w) * s).round() as i32,
                    bottom: ((by + bh) * s).round() as i32,
                };
            }
        }
        self.status_rect = status_rect;
        self.retry_rect = retry_rect;

        // 1. Bottom status pill
        if status_rect.w > 0.0 {
            draw_shadow_pill(
                &mut self.canvas,
                w,
                h,
                status_rect.x * s,
                status_rect.y * s,
                status_rect.w * s,
                status_rect.h * s,
                BOT_R * s,
                2.5 * s,
                7.0 * s,
                0.11,
            );
            draw_fill_stroke_pill(
                &mut self.canvas,
                w,
                h,
                status_rect.x * s,
                status_rect.y * s,
                status_rect.w * s,
                status_rect.h * s,
                BOT_R * s,
                (255, 255, 255),
                (224, 228, 234),
                1.0 * s,
            );

            let icx = (status_rect.x + 19.0) * s;
            let icy = (status_rect.y + status_rect.h * 0.5) * s;
            match &self.phase {
                UiPhase::Error(_) => draw_wifi_alert_icon(&mut self.canvas, w, h, icx, icy, s),
                UiPhase::Connecting(_) => {
                    let angle = (self.anim_tick as f32) * 0.35;
                    draw_spinner_arc(&mut self.canvas, w, h, icx, icy, 6.2 * s, 1.9 * s, angle);
                }
                UiPhase::Live { .. } => {
                    let pulse = 0.5 + 0.5 * ((self.anim_tick as f32) * 0.22).sin();
                    draw_circle_aa(
                        &mut self.canvas,
                        w,
                        h,
                        icx,
                        icy,
                        (5.6 + pulse * 1.4) * s,
                        16,
                        185,
                        129,
                        0.22,
                    );
                    draw_circle_aa(&mut self.canvas, w, h, icx, icy, 4.2 * s, 16, 185, 129, 1.0);
                }
                UiPhase::Finished(_) => {
                    draw_circle_aa(
                        &mut self.canvas,
                        w,
                        h,
                        icx,
                        icy,
                        4.0 * s,
                        120,
                        128,
                        140,
                        1.0,
                    );
                }
                UiPhase::Idle => {}
            }

            if retry_rect.w > 0.0 {
                let bg = if self.hover == Hit::Retry {
                    (23, 82, 156)
                } else {
                    (29, 99, 184)
                };
                draw_fill_stroke_pill(
                    &mut self.canvas,
                    w,
                    h,
                    retry_rect.x * s,
                    retry_rect.y * s,
                    retry_rect.w * s,
                    retry_rect.h * s,
                    13.0 * s,
                    bg,
                    bg,
                    0.0,
                );
            }
        }

        // 2. Top floating capsule
        draw_shadow_pill(
            &mut self.canvas,
            w,
            h,
            TOP_X * s,
            TOP_Y * s,
            TOP_W * s,
            TOP_H * s,
            TOP_R * s,
            3.5 * s,
            10.0 * s,
            0.13,
        );
        draw_fill_stroke_pill(
            &mut self.canvas,
            w,
            h,
            TOP_X * s,
            TOP_Y * s,
            TOP_W * s,
            TOP_H * s,
            TOP_R * s,
            (255, 255, 255),
            (221, 225, 230),
            1.0 * s,
        );

        // 2.5 Management Panel sliders button
        let pcx = PANEL_CX * s;
        let pcy = PANEL_CY * s;
        let panel_bg = if self.hover == Hit::Panel {
            (229, 231, 235)
        } else {
            (243, 244, 246)
        };
        let panel_fg = if self.hover == Hit::Panel {
            (29, 99, 184)
        } else {
            (92, 100, 114)
        };
        draw_circle_aa(
            &mut self.canvas,
            w,
            h,
            pcx,
            pcy,
            PANEL_R * s,
            panel_bg.0,
            panel_bg.1,
            panel_bg.2,
            1.0,
        );
        draw_sliders_icon(&mut self.canvas, w, h, pcx, pcy, s, panel_fg);

        // 3. Mic toggle button
        let mcx = MIC_CX * s;
        let mcy = MIC_CY * s;
        if mic_on && self.is_active() && mic_lvl > 0.02 {
            draw_circle_aa(
                &mut self.canvas,
                w,
                h,
                mcx,
                mcy,
                (MIC_R + 1.5 + mic_lvl * 5.0) * s,
                29,
                99,
                184,
                0.18 + mic_lvl * 0.25,
            );
        }
        let mic_bg = if mic_on {
            if self.hover == Hit::Mic {
                (219, 234, 254)
            } else {
                (234, 243, 255)
            }
        } else if self.hover == Hit::Mic {
            (229, 231, 235)
        } else {
            (243, 244, 246)
        };
        let mic_fg = if mic_on {
            (29, 99, 184)
        } else {
            (107, 114, 128)
        };
        draw_circle_aa(
            &mut self.canvas,
            w,
            h,
            mcx,
            mcy,
            MIC_R * s,
            mic_bg.0,
            mic_bg.1,
            mic_bg.2,
            1.0,
        );
        draw_mic_icon(&mut self.canvas, w, h, mcx, mcy, s, mic_fg, !mic_on);

        // 4. Primary Start/Stop circular button
        let acx = ACT_CX * s;
        let acy = ACT_CY * s;
        let act_col = if self.hover == Hit::Action {
            (18, 18, 20)
        } else {
            (38, 38, 40)
        };
        draw_circle_aa(
            &mut self.canvas,
            w,
            h,
            acx,
            acy,
            ACT_R * s,
            act_col.0,
            act_col.1,
            act_col.2,
            1.0,
        );
        if self.is_active() {
            let sq = 6.2 * s;
            draw_rounded_rect_aa(
                &mut self.canvas,
                w,
                h,
                acx,
                acy,
                sq,
                sq,
                2.2 * s,
                255,
                255,
                255,
                1.0,
            );
        } else {
            draw_play_triangle(
                &mut self.canvas,
                w,
                h,
                acx + 1.0 * s,
                acy,
                6.8 * s,
                (255, 255, 255),
            );
        }

        // 4.5 Continue previous session button (right of the play/stop button)
        {
            let kcx = CONTINUE_CX * s;
            let kcy = CONTINUE_CY * s;
            let has_ctx = self.has_continue_context();
            let k_bg = if !has_ctx {
                (250, 250, 251)
            } else if self.hover == Hit::Continue {
                (219, 234, 254)
            } else {
                (243, 244, 246)
            };
            let k_fg = if !has_ctx {
                (188, 193, 201)
            } else if self.hover == Hit::Continue {
                (29, 99, 184)
            } else {
                (92, 100, 114)
            };
            draw_circle_aa(
                &mut self.canvas,
                w,
                h,
                kcx,
                kcy,
                CONTINUE_R * s,
                k_bg.0,
                k_bg.1,
                k_bg.2,
                1.0,
            );
            draw_continue_icon(&mut self.canvas, w, h, kcx, kcy, 5.0 * s, k_fg);
        }

        // 5. Overlapping top-right × Close button
        let ccx = CLOSE_CX * s;
        let ccy = CLOSE_CY * s;
        draw_shadow_pill(
            &mut self.canvas,
            w,
            h,
            (CLOSE_CX - CLOSE_R) * s,
            (CLOSE_CY - CLOSE_R) * s,
            CLOSE_R * 2.0 * s,
            CLOSE_R * 2.0 * s,
            CLOSE_R * s,
            1.5 * s,
            4.5 * s,
            0.14,
        );
        let close_bg = if self.hover == Hit::Close {
            (243, 244, 246)
        } else {
            (255, 255, 255)
        };
        draw_fill_stroke_pill(
            &mut self.canvas,
            w,
            h,
            (CLOSE_CX - CLOSE_R) * s,
            (CLOSE_CY - CLOSE_R) * s,
            CLOSE_R * 2.0 * s,
            CLOSE_R * 2.0 * s,
            CLOSE_R * s,
            close_bg,
            (221, 225, 230),
            1.0 * s,
        );
        let xr = 4.0 * s;
        let xw = 1.45 * s;
        draw_segment_aa(
            &mut self.canvas,
            w,
            h,
            ccx - xr,
            ccy - xr,
            ccx + xr,
            ccy + xr,
            xw,
            (43, 47, 54),
        );
        draw_segment_aa(
            &mut self.canvas,
            w,
            h,
            ccx + xr,
            ccy - xr,
            ccx - xr,
            ccy + xr,
            xw,
            (43, 47, 54),
        );

        // 6. Status text & Retry label
        if let Some((ref st_text, is_err)) = status_text_opt {
            blend_gdi_text(
                &mut self.canvas,
                w,
                h,
                self.text_font,
                st_text,
                text_rect_px,
                win32::DT_LEFT
                    | win32::DT_VCENTER
                    | win32::DT_SINGLELINE
                    | win32::DT_END_ELLIPSIS
                    | win32::DT_NOPREFIX,
                (31, 41, 55),
            );
            if is_err && retry_rect.w > 0.0 {
                blend_gdi_text(
                    &mut self.canvas,
                    w,
                    h,
                    self.btn_font,
                    "Retry",
                    btn_rect_px,
                    win32::DT_CENTER
                        | win32::DT_VCENTER
                        | win32::DT_SINGLELINE
                        | win32::DT_NOPREFIX,
                    (255, 255, 255),
                );
            }
        }

        // 7. Present premultiplied ARGB buffer via UpdateLayeredWindow
        self.present_layered_canvas();
        self.dirty = false;
    }

    fn present_layered_canvas(&self) {
        unsafe {
            let hdc_screen = win32::GetDC(ptr::null_mut());
            let hdc_mem = win32::CreateCompatibleDC(hdc_screen);
            let mut bmi = win32::BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<win32::BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = self.win_w;
            bmi.bmiHeader.biHeight = -self.win_h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = win32::BI_RGB;

            let mut bits: *mut std::ffi::c_void = ptr::null_mut();
            let hbm = win32::CreateDIBSection(
                hdc_mem,
                &bmi,
                win32::DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut(),
                0,
            );
            if !hbm.is_null() && !bits.is_null() {
                ptr::copy_nonoverlapping(self.canvas.as_ptr(), bits as *mut u32, self.canvas.len());
                let old = win32::SelectObject(hdc_mem, hbm);
                let pt_dst = win32::POINT {
                    x: self.win_x,
                    y: self.win_y,
                };
                let sz = win32::SIZE {
                    cx: self.win_w,
                    cy: self.win_h,
                };
                let pt_src = win32::POINT { x: 0, y: 0 };
                let blend = win32::BLENDFUNCTION {
                    BlendOp: win32::AC_SRC_OVER,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: win32::AC_SRC_ALPHA,
                };
                win32::UpdateLayeredWindow(
                    self.hwnd,
                    hdc_screen,
                    &pt_dst,
                    &sz,
                    hdc_mem,
                    &pt_src,
                    0,
                    &blend,
                    win32::ULW_ALPHA,
                );
                win32::SelectObject(hdc_mem, old);
                win32::DeleteObject(hbm);
            }
            win32::DeleteDC(hdc_mem);
            win32::ReleaseDC(ptr::null_mut(), hdc_screen);
        }
    }

    fn save_ui_screenshot(&self, path: &str) {
        let w = self.win_w as usize;
        let h = self.win_h as usize;
        let mut comp = self.canvas.clone();
        let edit_r = win32::RECT {
            left: self.px(EDIT_X),
            top: self.px(EDIT_Y),
            right: self.px(EDIT_X + EDIT_W),
            bottom: self.px(EDIT_Y + EDIT_H),
        };
        let prompt = self.read_edit_text();
        let (label, col) = if prompt.is_empty() {
            ("Control computer", (118, 124, 134))
        } else {
            (prompt.as_str(), (31, 41, 55))
        };
        blend_gdi_text(
            &mut comp,
            w,
            h,
            self.edit_font,
            label,
            edit_r,
            win32::DT_LEFT
                | win32::DT_VCENTER
                | win32::DT_SINGLELINE
                | win32::DT_END_ELLIPSIS
                | win32::DT_NOPREFIX,
            col,
        );
        match capture::save_bgra_composited_png(path, &comp, w, h, (248, 249, 251)) {
            Ok(_) => logx::info("UI", &format!("Saved UI screenshot -> {}", path)),
            Err(e) => logx::warn("UI", &format!("Failed saving UI screenshot: {}", e)),
        }
    }
}

pub fn run_floating_ui(opts: UiOptions, shared: Arc<SharedAppState>) -> i32 {
    win32::enable_dpi_awareness();
    unsafe {
        let hinst = win32::GetModuleHandleW(ptr::null());
        let hdc = win32::GetDC(ptr::null_mut());
        let dpi = win32::GetDeviceCaps(hdc, win32::LOGPIXELSX).max(96);
        win32::ReleaseDC(ptr::null_mut(), hdc);
        let scale = (dpi as f32 / 96.0).clamp(1.0, 2.0);

        let win_w = (LOGICAL_W * scale).round() as i32;
        let win_h = (LOGICAL_H * scale).round() as i32;
        let scr_w = win32::GetSystemMetrics(win32::SM_CXSCREEN).max(800);
        let win_x = ((scr_w - win_w) / 2).max(20);
        let win_y = (36.0 * scale).round() as i32;

        let class_name = win32::wide("OpenDiveFloatingPill");
        let wc = win32::WNDCLASSEXW {
            cbSize: std::mem::size_of::<win32::WNDCLASSEXW>() as u32,
            style: win32::CS_DBLCLKS,
            lpfnWndProc: Some(main_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: win32::LoadCursorW(ptr::null_mut(), win32::IDC_ARROW),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: ptr::null_mut(),
        };
        win32::RegisterClassExW(&wc);

        let title = win32::wide("OpenDive");
        let hwnd = win32::CreateWindowExW(
            win32::WS_EX_TOPMOST | win32::WS_EX_LAYERED | win32::WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            win32::WS_POPUP | win32::WS_VISIBLE,
            win_x,
            win_y,
            win_w,
            win_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if hwnd.is_null() {
            logx::error("UI", "Failed creating floating pill window");
            return 1;
        }

        let edit_class = win32::wide("EDIT");
        let edit_hwnd = win32::CreateWindowExW(
            win32::WS_EX_TOPMOST | win32::WS_EX_TOOLWINDOW,
            edit_class.as_ptr(),
            ptr::null(),
            win32::WS_POPUP | win32::WS_VISIBLE | win32::ES_LEFT | win32::ES_AUTOHSCROLL,
            win_x + (EDIT_X * scale).round() as i32,
            win_y + (EDIT_Y * scale).round() as i32,
            (EDIT_W * scale).round() as i32,
            (EDIT_H * scale).round() as i32,
            hwnd,
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );

        let font_face = win32::wide("Segoe UI");
        let edit_font = win32::CreateFontW(
            -(15.5 * scale).round() as i32,
            0,
            0,
            0,
            win32::FW_NORMAL,
            0,
            0,
            0,
            win32::DEFAULT_CHARSET,
            0,
            0,
            win32::CLEARTYPE_QUALITY,
            0,
            font_face.as_ptr(),
        );
        let text_font = win32::CreateFontW(
            -(13.5 * scale).round() as i32,
            0,
            0,
            0,
            win32::FW_NORMAL,
            0,
            0,
            0,
            win32::DEFAULT_CHARSET,
            0,
            0,
            win32::ANTIALIASED_QUALITY,
            0,
            font_face.as_ptr(),
        );
        let btn_font = win32::CreateFontW(
            -(12.5 * scale).round() as i32,
            0,
            0,
            0,
            win32::FW_SEMIBOLD,
            0,
            0,
            0,
            win32::DEFAULT_CHARSET,
            0,
            0,
            win32::ANTIALIASED_QUALITY,
            0,
            font_face.as_ptr(),
        );

        win32::SendMessageW(edit_hwnd, win32::WM_SETFONT, edit_font as usize, 1);
        let cue = win32::wide("Control computer");
        win32::SendMessageW(edit_hwnd, win32::EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        if !opts.initial_prompt.is_empty() {
            let init_w = win32::wide(&opts.initial_prompt);
            win32::SetWindowTextW(edit_hwnd, init_w.as_ptr());
        }

        let orig_proc_raw = win32::SetWindowLongPtrW(
            edit_hwnd,
            win32::GWLP_WNDPROC,
            edit_subclass_proc as *const () as isize,
        );
        let orig_edit_proc: win32::WNDPROC = if orig_proc_raw != 0 {
            Some(std::mem::transmute::<
                isize,
                unsafe extern "system" fn(
                    win32::HWND,
                    win32::UINT,
                    win32::WPARAM,
                    win32::LPARAM,
                ) -> win32::LRESULT,
            >(orig_proc_raw))
        } else {
            None
        };

        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                logx::error("UI", &format!("Failed starting Tokio runtime: {}", e));
                return 1;
            }
        };

        let init_settings = shared.store.lock().unwrap().settings();
        let panel_bind = opts
            .panel_bind
            .clone()
            .unwrap_or_else(|| init_settings.panel_bind.clone());
        let panel_port = opts.panel_port.unwrap_or(init_settings.panel_port);
        let init_mic = !opts.force_no_mic && init_settings.enable_mic;

        if opts.smoke_ui_ms.is_none() {
            match rt.block_on(web::start_panel_server(shared.clone(), &panel_bind, panel_port)) {
                Ok(url) => {
                    if opts.open_panel_on_start {
                        web::open_in_browser(&url);
                    }
                }
                Err(e) => {
                    logx::warn("WEB", &format!("Failed starting panel server: {}", e));
                }
            }
        }

        let phase = if let Some(ref err_msg) = opts.preview_error {
            UiPhase::Error(err_msg.clone())
        } else {
            UiPhase::Idle
        };

        let mut state = Box::new(AppState {
            hwnd,
            edit_hwnd,
            orig_edit_proc,
            edit_bg_brush: win32::CreateSolidBrush(0x00FF_FFFF),
            edit_font,
            text_font,
            btn_font,
            scale,
            win_w,
            win_h,
            win_x,
            win_y,
            mic_enabled: Arc::new(AtomicBool::new(init_mic)),
            mic_level: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            last_prompt: opts.initial_prompt.clone(),
            context_notes: Vec::new(),
            opts,
            shared,
            phase,
            sessions: HashMap::new(),
            rt,
            hover: Hit::None,
            hover_expanded: false,
            edit_visible: true,
            dragging: false,
            drag_start_cursor: win32::POINT::default(),
            drag_start_win: win32::POINT::default(),
            tracking_leave: false,
            anim_tick: 0,
            status_rect: RectF::default(),
            retry_rect: RectF::default(),
            dirty: true,
            canvas: Vec::new(),
        });

        state.render();
        state.sync_edit_position();
        if let Some(ref shot_path) = state.opts.ui_screenshot.clone() {
            state.save_ui_screenshot(shot_path);
        }

        let state_ptr = Box::into_raw(state);
        win32::SetWindowLongPtrW(hwnd, win32::GWLP_USERDATA, state_ptr as isize);
        win32::SetWindowLongPtrW(edit_hwnd, win32::GWLP_USERDATA, state_ptr as isize);

        win32::SetTimer(hwnd, TIMER_ID, 50, ptr::null());
        if let Some(ms) = (*state_ptr).opts.smoke_ui_ms {
            win32::SetTimer(hwnd, SMOKE_TIMER_ID, ms.max(100) as u32, ptr::null());
        }

        win32::ShowWindow(hwnd, win32::SW_SHOW);
        win32::ShowWindow(edit_hwnd, win32::SW_SHOW);
        logx::info(
            "UI",
            &format!(
                "Floating pill ready ({}x{} px @ {:.0}% DPI, pos={},{}). Double-click status bar to view logs.",
                win_w,
                win_h,
                scale * 100.0,
                win_x,
                win_y
            ),
        );

        let mut msg = win32::MSG::default();
        while win32::GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            win32::TranslateMessage(&msg);
            win32::DispatchMessageW(&msg);
        }

        let ptr_after = win32::GetWindowLongPtrW(hwnd, win32::GWLP_USERDATA) as *mut AppState;
        if !ptr_after.is_null() {
            let mut st = Box::from_raw(ptr_after);
            st.stop_session_internal();
            win32::DeleteObject(st.edit_bg_brush);
            win32::DeleteObject(st.edit_font);
            win32::DeleteObject(st.text_font);
            win32::DeleteObject(st.btn_font);
            win32::SetWindowLongPtrW(hwnd, win32::GWLP_USERDATA, 0);
        }
        0
    }
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: win32::HWND,
    msg: win32::UINT,
    wparam: win32::WPARAM,
    lparam: win32::LPARAM,
) -> win32::LRESULT {
    let ptr = win32::GetWindowLongPtrW(hwnd, win32::GWLP_USERDATA) as *mut AppState;
    if ptr.is_null() {
        return win32::DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        win32::WM_KEYDOWN => {
            if wparam == win32::VK_RETURN {
                st.on_submit();
                return 0;
            }
            if wparam == win32::VK_ESCAPE {
                if !st.read_edit_text().is_empty() {
                    st.clear_edit_text();
                } else if st.is_active() {
                    st.on_action_button();
                }
                return 0;
            }
        }
        win32::WM_CHAR if wparam == win32::VK_RETURN => {
            return 0;
        }
        _ => {}
    }
    win32::CallWindowProcW(st.orig_edit_proc, hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: win32::HWND,
    msg: win32::UINT,
    wparam: win32::WPARAM,
    lparam: win32::LPARAM,
) -> win32::LRESULT {
    let ptr = win32::GetWindowLongPtrW(hwnd, win32::GWLP_USERDATA) as *mut AppState;
    if ptr.is_null() {
        return win32::DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;

    match msg {
        win32::WM_CTLCOLOREDIT => {
            let hdc = wparam as win32::HDC;
            win32::SetTextColor(hdc, 0x0037_291F);
            win32::SetBkColor(hdc, 0x00FF_FFFF);
            return st.edit_bg_brush as isize;
        }
        win32::WM_TIMER => {
            if wparam == SMOKE_TIMER_ID {
                win32::KillTimer(hwnd, SMOKE_TIMER_ID);
                win32::PostMessageW(hwnd, win32::WM_CLOSE, 0, 0);
                return 0;
            }
            st.poll_events();
            st.anim_tick = st.anim_tick.wrapping_add(1);
            let need_anim = matches!(st.phase, UiPhase::Connecting(_) | UiPhase::Live { .. });
            if st.dirty || need_anim {
                st.render();
            }
            return 0;
        }
        win32::WM_MOUSEMOVE => {
            if !st.tracking_leave {
                let mut tme = win32::TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<win32::TRACKMOUSEEVENT>() as u32,
                    dwFlags: win32::TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                win32::TrackMouseEvent(&mut tme);
                st.tracking_leave = true;
            }
            if st.dragging {
                let mut pt = win32::POINT::default();
                win32::GetCursorPos(&mut pt);
                st.win_x = st.drag_start_win.x + (pt.x - st.drag_start_cursor.x);
                st.win_y = st.drag_start_win.y + (pt.y - st.drag_start_cursor.y);
                win32::SetWindowPos(
                    hwnd,
                    win32::HWND_TOPMOST,
                    st.win_x,
                    st.win_y,
                    0,
                    0,
                    win32::SWP_NOSIZE | win32::SWP_NOACTIVATE,
                );
                st.sync_edit_position();
                return 0;
            }
            let lx = (lparam & 0xFFFF) as i16 as f32 / st.scale;
            let ly = ((lparam >> 16) & 0xFFFF) as i16 as f32 / st.scale;
            let hit = st.hit_test(lx, ly);
            let mut expanded_now = false;
            if st.is_collapsed() && hit == Hit::Action {
                st.hover_expanded = true;
                st.sync_edit_visibility();
                expanded_now = true;
            }
            if hit != st.hover || expanded_now {
                st.hover = hit;
                st.render();
            }
            let cursor = match hit {
                Hit::Panel | Hit::Mic | Hit::Action | Hit::Continue | Hit::Close | Hit::Retry => {
                    win32::IDC_HAND
                }
                _ => win32::IDC_ARROW,
            };
            win32::SetCursor(win32::LoadCursorW(ptr::null_mut(), cursor));
            return 0;
        }
        win32::WM_MOUSELEAVE => {
            st.tracking_leave = false;
            st.update_hover_collapse_state();
            if st.hover != Hit::None || st.dirty {
                st.hover = Hit::None;
                st.render();
            }
            return 0;
        }
        win32::WM_LBUTTONDOWN => {
            let lx = (lparam & 0xFFFF) as i16 as f32 / st.scale;
            let ly = ((lparam >> 16) & 0xFFFF) as i16 as f32 / st.scale;
            match st.hit_test(lx, ly) {
                Hit::Close => {
                    win32::PostMessageW(hwnd, win32::WM_CLOSE, 0, 0);
                }
                Hit::Action => {
                    st.on_action_button();
                }
                Hit::Continue => {
                    st.on_continue_button();
                }
                Hit::Panel => {
                    st.on_open_panel();
                }
                Hit::Mic => {
                    st.on_toggle_mic();
                }
                Hit::Retry => {
                    st.on_retry();
                }
                Hit::Drag | Hit::StatusBar => {
                    st.dragging = true;
                    win32::GetCursorPos(&mut st.drag_start_cursor);
                    st.drag_start_win = win32::POINT {
                        x: st.win_x,
                        y: st.win_y,
                    };
                    win32::SetCapture(hwnd);
                }
                Hit::None => {}
            }
            return 0;
        }
        win32::WM_LBUTTONUP => {
            if st.dragging {
                st.dragging = false;
                win32::ReleaseCapture();
            }
            return 0;
        }
        win32::WM_RBUTTONUP => {
            st.on_open_panel();
            return 0;
        }
        win32::WM_LBUTTONDBLCLK => {
            let lx = (lparam & 0xFFFF) as i16 as f32 / st.scale;
            let ly = ((lparam >> 16) & 0xFFFF) as i16 as f32 / st.scale;
            if st.hit_test(lx, ly) == Hit::StatusBar {
                let _ = Command::new("notepad.exe").arg(logx::log_path()).spawn();
            }
            return 0;
        }
        win32::WM_CLOSE => {
            win32::KillTimer(hwnd, TIMER_ID);
            st.stop_session_internal();
            if !st.edit_hwnd.is_null() {
                win32::DestroyWindow(st.edit_hwnd);
                st.edit_hwnd = ptr::null_mut();
            }
            win32::DestroyWindow(hwnd);
            return 0;
        }
        win32::WM_DESTROY => {
            win32::PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }

    win32::DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn shorten_error(msg: &str) -> String {
    let first_line = msg.lines().next().unwrap_or(msg).trim();
    if first_line.chars().count() > 42 {
        let mut s: String = first_line.chars().take(40).collect();
        s.push('…');
        s
    } else {
        first_line.to_string()
    }
}
