//! Async session orchestrator tying together Multi-Account CPA/Codex Pool (with auto-refresh & failover)
//! -> SkydiveRTC -> rustls Signaling -> Live Video/Audio Streaming -> Serial computer.commands Executor
//! -> Closed-loop NTP feedback.

use crate::core::accounts::{refresh_oauth_token, AgentChatMessage, SharedAppState, StoredAccount};
use crate::core::auth::CodexAuth;
use crate::core::recorder::{LiveRecorder, SessionMeta, SessionRecorder};
use crate::core::{auth, logx};
use crate::input::{
    build_command_results_json, now_ntp_ms, CommandAccumulator, CommandExecutor, CommandResult,
    ReadyCommand,
};
use crate::media::audio::MicStreamer;
use crate::media::capture::{self, CapturePipeline};
use crate::net::rtc::{RtcEvent, RtcPeer, RtcStats};
use crate::net::signaling::{self, SignalingError};
use crate::platform::win32;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum UiEvent {
    Connecting(String),
    Live {
        session_id: String,
        status: String,
    },
    ActionUpdate(String),
    AiMessage(String),
    AutoContinue {
        count: u32,
        text: String,
        reason: String,
    },
    Stats {
        rtt_ms: f64,
        frames_sent: u64,
        bytes_sent: u64,
    },
    /// Current Skydive WebRTC session reached `AUTO_RESET_MESSAGE_LIMIT` (300) items, detected a
    /// live target-binding change, or hit an unexpected WebRTC disconnect while `auto_continue` is
    /// enabled; tear down old RTC session while keeping all UI history intact, and launch a fresh
    /// WebRTC session immediately using `precomputed_summary` when already ready.
    AutoReset {
        reason: String,
        precomputed_summary: Option<String>,
        reconnect_attempt: u32,
    },
    Finished(String),
    Error(String),
}

/// Automatically reset and compact Skydive WebRTC context after this many executed commands /
/// AI messages / auto-continues within a single live WebRTC session (UI history is never cleared).
pub const AUTO_RESET_MESSAGE_LIMIT: usize = 300;

/// Maximum consecutive auto-reconnect attempts on unexpected WebRTC disconnect when no new
/// commands/replies were received (resets to 0 whenever a session makes real progress).
pub const MAX_DISCONNECT_RECONNECTS: u32 = 3;

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub conversation_id: String,
    pub prompt: String,
    pub model: String,
    pub reasoning: String,
    pub fps: u32,
    pub width: i32,
    pub height: i32,
    pub window_title: Option<String>,
    pub proof_file: Option<String>,
    pub save_frame: Option<String>,
    pub timeout_secs: Option<u64>,
    pub enable_mic: bool,
    pub proxy_override: Option<String>,
    pub debug_mode: bool,
    pub debug_dir: Option<String>,
    /// Per-session recording override from WebUI chat checkbox (`Some(true)` forces recording).
    pub record_override: Option<bool>,
    /// Per-session auto-continue override from WebUI chat checkbox (`Some(false)` disables auto-continue).
    pub auto_continue_override: Option<bool>,
    /// Idle time before asking the cheap classifier whether to auto-continue (0 = disabled).
    pub idle_continue_secs: u64,
    /// Hard idle ceiling: stop even when the classifier is unavailable (0 = disabled).
    pub idle_stop_secs: u64,
    /// Optional prior messages from the same logical conversation; when non-empty, `run_session`
    /// summarizes them asynchronously with `gpt-6.3-astra` (`low`) via the account pool and uses
    /// that concise summary as the first prompt of the fresh WebRTC session (history is never cleared).
    pub prior_history: Vec<AgentChatMessage>,
    /// Optional precomputed `gpt-6.3-astra (low)` summary generated in the background while the
    /// previous live session kept operating (eliminates multi-second game freeze during 300-step reset).
    pub precomputed_summary: Option<String>,
    /// Consecutive unexpected-disconnect auto-reconnect count (0 for normal/progressing sessions).
    pub reconnect_attempt: u32,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            conversation_id: crate::core::target::DEFAULT_SESSION_KEY.to_string(),
            prompt: String::new(),
            model: "sd-fast".to_string(),
            reasoning: "low".to_string(),
            fps: 8,
            width: 1280,
            height: 720,
            window_title: None,
            proof_file: None,
            save_frame: None,
            timeout_secs: None,
            enable_mic: true,
            proxy_override: None,
            debug_mode: false,
            debug_dir: None,
            record_override: None,
            auto_continue_override: None,
            idle_continue_secs: 15,
            idle_stop_secs: 60,
            prior_history: Vec::new(),
            precomputed_summary: None,
            reconnect_attempt: 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionSummary {
    pub session_id: Option<String>,
    pub elapsed_s: f64,
    pub frames_pushed: u64,
    pub keyframes_pushed: u64,
    pub pli_requests: u64,
    pub rtc_stats: RtcStats,
    pub commands_executed: usize,
    pub finished: bool,
    pub error: Option<String>,
    pub debug_record_dir: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SteerCommand {
    pub text: String,
    /// `Some(true)`: stop previous recording (if any) and start a new recording;
    /// `Some(false)`: stop temporary recording when global debug_mode is off;
    /// `None`: keep current recording untouched.
    pub record: Option<bool>,
    /// `Some(true/false)`: hot-toggle auto-continue watchdog for the live session.
    pub auto_continue: Option<bool>,
}

pub struct SessionHandle {
    pub stop_flag: Arc<AtomicBool>,
    pub steer_tx: mpsc::UnboundedSender<SteerCommand>,
}

impl SessionHandle {
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    pub fn steer(&self, text: String) -> bool {
        self.steer_tx
            .send(SteerCommand {
                text,
                record: None,
                auto_continue: None,
            })
            .is_ok()
    }

    pub fn steer_with_options(
        &self,
        text: String,
        record: bool,
        auto_continue: Option<bool>,
    ) -> bool {
        self.steer_tx
            .send(SteerCommand {
                text,
                record: Some(record),
                auto_continue,
            })
            .is_ok()
    }
}

/// Skydive rejects `session.input` payloads exceeding 2048 UTF-8 bytes.
/// Keep each bootstrap / `input.text.append` chunk well under that ceiling so
/// attached Skills and multi-turn transcripts never fail session creation.
const MAX_PROMPT_CHUNK_BYTES: usize = 1600;

fn split_utf8_chunks(text: &str, max_bytes: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.len() <= max_bytes {
        return vec![trimmed.to_string()];
    }
    let limit = max_bytes.max(64);
    let mut chunks = Vec::new();
    let mut rest = trimmed;
    while !rest.is_empty() {
        if rest.len() <= limit {
            chunks.push(rest.to_string());
            break;
        }
        let mut end = limit;
        while end > 0 && !rest.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            end = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(rest.len());
        }
        let slice = &rest[..end];
        let cut = slice
            .rfind("\n\n")
            .filter(|&p| p >= end / 2)
            .or_else(|| slice.rfind('\n').filter(|&p| p >= end / 2))
            .unwrap_or(end);
        let piece = rest[..cut].trim();
        if !piece.is_empty() {
            chunks.push(piece.to_string());
        }
        rest = rest[cut..].trim_start();
    }
    chunks
}

fn prepare_prompt_chunks(prompt: &str) -> (String, Vec<String>) {
    let raw = split_utf8_chunks(prompt, MAX_PROMPT_CHUNK_BYTES);
    if raw.len() <= 1 {
        return (raw.into_iter().next().unwrap_or_default(), Vec::new());
    }
    let total = raw.len();
    let mut tagged: Vec<String> = raw
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            if i + 1 < total {
                format!(
                    "[Part {}/{} — more instructions follow, wait for the final part before acting]\n{}",
                    i + 1,
                    total,
                    body
                )
            } else {
                format!("[Part {}/{} — final part, now execute the task]\n{}", i + 1, total, body)
            }
        })
        .collect();
    let first = tagged.remove(0);
    (first, tagged)
}

fn push_recording_chat_notice(
    shared_state: &SharedAppState,
    conversation_id: &str,
    dir: &std::path::Path,
) {
    let mp4_path = dir.join("recording.mp4");
    let h264_path = dir.join("video.h264");
    let mp4_bytes = mp4_path.metadata().map(|m| m.len()).unwrap_or(0);
    let h264_bytes = h264_path.metadata().map(|m| m.len()).unwrap_or(0);
    if mp4_bytes == 0 && h264_bytes == 0 {
        return;
    }
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let payload = json!({
        "name": name,
        "dir": dir.to_string_lossy(),
        "has_mp4": mp4_bytes > 0,
        "mp4_bytes": mp4_bytes,
        "h264_bytes": h264_bytes,
    });
    shared_state.push_agent_message_for(conversation_id, "recording", payload.to_string());
}

pub async fn run_session(
    cfg: SessionConfig,
    shared_state: Arc<SharedAppState>,
    stop_flag: Arc<AtomicBool>,
    mic_enabled: Arc<AtomicBool>,
    mic_level: Arc<std::sync::atomic::AtomicU32>,
    mut steer_rx: mpsc::UnboundedReceiver<SteerCommand>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
) -> SessionSummary {
    let t_start = Instant::now();
    let mut summary = SessionSummary::default();
    let conv_id = if cfg.conversation_id.trim().is_empty() {
        shared_state.current_conversation_id()
    } else {
        cfg.conversation_id.clone()
    };
    let run_gen = shared_state.begin_session_run(&conv_id);

    let emit = |ev: UiEvent| {
        let _ = ui_tx.send(ev);
    };

    emit(UiEvent::Connecting("Loading account pool…".to_string()));
    shared_state.set_live_status_for(&conv_id, "Connecting", None, None);

    // Pull remote CPA config or candidate accounts from the local pool (or ~/.codex/auth.json)
    let (remote_cpa, candidates, auto_refresh, proxy_override): (
        Option<crate::core::cpa_relay::RemoteCpaConfig>,
        Vec<StoredAccount>,
        bool,
        Option<String>,
    ) = {
        let mut store = shared_state.store.lock().unwrap();
        let settings = store.settings();
        let remote = settings.remote_cpa_config();
        let list = if remote.is_some() {
            Vec::new()
        } else {
            store.select_candidates()
        };
        let px = cfg.proxy_override.clone().or(settings.proxy_override);
        (remote, list, settings.auto_refresh, px)
    };

    let fallback_auth = if remote_cpa.is_none() && candidates.is_empty() {
        match auth::load_codex_auth() {
            Ok(a) => {
                if a.is_expiring_soon(30) {
                    logx::warn("AUTH", "Codex token appears expired or expiring soon");
                }
                logx::info(
                    "AUTH",
                    &format!(
                        "Loaded ~/.codex/auth.json fallback (plan={:?})",
                        a.plan_type.as_deref().unwrap_or("unknown")
                    ),
                );
                Some(a)
            }
            Err(e) => {
                logx::error("AUTH", &e);
                emit(UiEvent::Error(e.clone()));
                shared_state.set_live_status_for(&conv_id, "Error", None, None);
                summary.error = Some(e);
                return summary;
            }
        }
    } else {
        None
    };

    // Target window resolution: explicit CLI `--window-title` takes precedence, otherwise
    // automatically use any window currently bound via `SharedAppState.target`.
    let (target_hwnd, initial_binding, src_ox, src_oy, src_w, src_h, effective_window_title) =
        if let Some(ref title) = cfg.window_title {
            let wtitle = win32::wide(title);
            let hwnd = unsafe { win32::FindWindowW(std::ptr::null(), wtitle.as_ptr()) };
            if hwnd.is_null() {
                let msg = format!("Target window not found: {}", title);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status_for(&conv_id, "Error", None, None);
                summary.error = Some(msg);
                return summary;
            }
            let mut cr = win32::RECT::default();
            let (ww, hh) = if unsafe { win32::GetClientRect(hwnd, &mut cr) } != 0
                && (cr.right - cr.left) > 0
                && (cr.bottom - cr.top) > 0
            {
                ((cr.right - cr.left).max(1), (cr.bottom - cr.top).max(1))
            } else {
                let mut r = win32::RECT::default();
                unsafe {
                    win32::GetWindowRect(hwnd, &mut r);
                }
                ((r.right - r.left).max(1), (r.bottom - r.top).max(1))
            };
            logx::info(
                "WIN",
                &format!("Attached HWND {:p} '{}' ({}x{})", hwnd, title, ww, hh),
            );
            (Some(hwnd as usize), None, 0, 0, ww, hh, Some(title.clone()))
        } else if let Some(bound) = shared_state.target.current_for(&conv_id) {
            let ww = bound.client_w.max(1);
            let hh = bound.client_h.max(1);
            let binding_key = crate::core::target::TargetBindingKey {
                hwnd: bound.hwnd,
                mode: bound.mode,
            };
            logx::info(
                "WIN",
                &format!(
                    "Session {} using bound target HWND 0x{:X} [{}] '{}' (client={}x{}, mode={}, effective={})",
                    conv_id,
                    bound.hwnd,
                    bound.exe_name,
                    bound.title,
                    ww,
                    hh,
                    bound.mode.as_str(),
                    bound.mode.effective_mode().as_str()
                ),
            );
            (
                Some(bound.hwnd),
                Some(binding_key),
                0,
                0,
                ww,
                hh,
                Some(bound.title),
            )
        } else {
            let geo = capture::primary_monitor_geometry();
            (None, None, geo.origin_x, geo.origin_y, geo.width, geo.height, None)
        };
    let binding_changed = || -> bool {
        if cfg.window_title.is_some() {
            return false;
        }
        shared_state.target.binding_key_for(&conv_id) != initial_binding
    };

    // Optional full-lifecycle Recorder (saves video.h264, recording.mp4, video_frames.jsonl, audio.wav, events.jsonl, manifest.json)
    let recordings_base_dir = shared_state.recordings_base_dir(cfg.debug_dir.as_deref());
    let build_meta = |prompt: String, session_id: Option<String>, account_label: Option<String>| {
        SessionMeta {
            prompt,
            model: cfg.model.clone(),
            reasoning: cfg.reasoning.clone(),
            fps: cfg.fps,
            frame_width: cfg.width,
            frame_height: cfg.height,
            screen_origin_x: src_ox,
            screen_origin_y: src_oy,
            screen_width: src_w,
            screen_height: src_h,
            window_title: effective_window_title.clone(),
            enable_mic: cfg.enable_mic,
            account_label,
            session_id,
        }
    };
    let should_record = cfg.record_override.unwrap_or(cfg.debug_mode);
    let initial_recorder: Option<Arc<SessionRecorder>> = if should_record {
        let meta = build_meta(cfg.prompt.clone(), None, None);
        match SessionRecorder::start(&recordings_base_dir, meta) {
            Ok(rec) => {
                let dir_str = rec.dir().to_string_lossy().to_string();
                summary.debug_record_dir = Some(dir_str.clone());
                shared_state.set_recording_status_for(&conv_id, Some(dir_str));
                rec.record_event(
                    "session.start",
                    json!({
                        "model": cfg.model,
                        "reasoning": cfg.reasoning,
                        "fps": cfg.fps,
                        "frame_size": [cfg.width, cfg.height],
                        "screen_geometry": [src_ox, src_oy, src_w, src_h],
                        "window_title": effective_window_title,
                        "prompt": cfg.prompt,
                        "enable_mic": cfg.enable_mic,
                    }),
                );
                Some(rec)
            }
            Err(e) => {
                logx::warn("REC", &format!("Recorder failed to start: {}", e));
                shared_state.set_recording_status_for(&conv_id, None);
                None
            }
        }
    } else {
        shared_state.set_recording_status_for(&conv_id, None);
        None
    };
    let recorder = LiveRecorder::new(initial_recorder);

    struct RecordingCleanupGuard {
        shared: Arc<SharedAppState>,
        conv_id: String,
        run_gen: u64,
        recorder: LiveRecorder,
    }
    impl Drop for RecordingCleanupGuard {
        fn drop(&mut self) {
            if self.recorder.is_active() {
                self.recorder
                    .finalize_sync(json!({ "interrupted": true }));
            }
            if self.shared.is_current_session_run(&self.conv_id, self.run_gen) {
                self.shared.set_recording_status_for(&self.conv_id, None);
            }
        }
    }
    let _rec_guard = RecordingCleanupGuard {
        shared: shared_state.clone(),
        conv_id: conv_id.clone(),
        run_gen,
        recorder: recorder.clone(),
    };

    emit(UiEvent::Connecting("Starting WebRTC…".to_string()));
    let (rtc_raw, mut rtc_rx) = match RtcPeer::new() {
        Ok(pair) => pair,
        Err(e) => {
            logx::error("RTC", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status_for(&conv_id, "Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };
    let rtc = Arc::new(rtc_raw);

    // Gather ICE candidates (trigger initial offer, wait up to 1.5s)
    let _ = rtc.offer_sdp();
    let t_gather = Instant::now();
    while !rtc.shared().gather_done.load(Ordering::SeqCst)
        && t_gather.elapsed() < Duration::from_millis(1500)
        && !stop_flag.load(Ordering::Relaxed)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let offer_sdp = match rtc.offer_sdp() {
        Ok(s) => s,
        Err(e) => {
            logx::error("RTC", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status_for(&conv_id, "Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };
    let cand_count = offer_sdp.matches("a=candidate:").count();
    logx::info(
        "RTC",
        &format!("Gathered offer ({} ICE candidates)", cand_count),
    );
    recorder.record_event(
        "signaling.offer",
        json!({ "ice_candidates": cand_count, "sdp_bytes": offer_sdp.len() }),
    );

    if stop_flag.load(Ordering::Relaxed) {
        emit(UiEvent::Finished("Cancelled".to_string()));
        shared_state.set_live_status_for(&conv_id, "Idle", None, None);
        return summary;
    }

    // If this logical conversation already has a precomputed summary (generated in the background
    // while the previous live session kept playing), use it immediately with ZERO extra wait.
    // Otherwise, summarize `prior_history` via `gpt-6.3-astra` (`reasoning.effort = "low"`).
    let effective_prompt = if let Some(summary_text) = cfg
        .precomputed_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        logx::info(
            "SUMMARY",
            &format!(
                "Using precomputed {} ({}) summary ({} chars) for zero-stall reset",
                crate::net::classifier::SUMMARY_MODEL,
                crate::net::classifier::SUMMARY_REASONING_EFFORT,
                summary_text.chars().count()
            ),
        );
        shared_state.push_agent_message_for(
            &conv_id,
            "system",
            format!(
                "{}{}",
                crate::net::classifier::SUMMARY_NOTICE_PREFIX,
                summary_text
            ),
        );
        let latest = cfg.prompt.trim();
        if latest.is_empty() {
            summary_text
        } else {
            format!("{}\n\n最新指令：{}", summary_text, latest)
        }
    } else if !cfg.prior_history.is_empty() {
        emit(UiEvent::Connecting(
            "正在用 gpt-6.3-astra (low) 总结前文上下文…".to_string(),
        ));
        shared_state.set_live_status_for(&conv_id, "Connecting", None, None);
        match crate::net::classifier::summarize_history_with_pool(&shared_state, &cfg.prior_history)
            .await
        {
            Ok(summary_text) => {
                shared_state.push_agent_message_for(
                    &conv_id,
                    "system",
                    format!(
                        "{}{}",
                        crate::net::classifier::SUMMARY_NOTICE_PREFIX,
                        summary_text
                    ),
                );
                let latest = cfg.prompt.trim();
                if latest.is_empty() {
                    // Pure reset: hand ONLY the concise gpt-6.3-astra (low) summary to the fresh session.
                    summary_text
                } else {
                    format!("{}\n\n最新指令：{}", summary_text, latest)
                }
            }
            Err(e) => {
                logx::warn(
                    "SUMMARY",
                    &format!(
                        "History summary via {} ({}) failed ({}); using clean non-action fallback",
                        crate::net::classifier::SUMMARY_MODEL,
                        crate::net::classifier::SUMMARY_REASONING_EFFORT,
                        e
                    ),
                );
                crate::net::classifier::build_fallback_resume_prompt(
                    &cfg.prior_history,
                    &cfg.prompt,
                )
            }
        }
    } else {
        cfg.prompt.clone()
    };

    if stop_flag.load(Ordering::Relaxed) {
        emit(UiEvent::Finished("Cancelled".to_string()));
        shared_state.set_live_status_for(&conv_id, "Idle", None, None);
        return summary;
    }

    // Skydive enforces a 2048 UTF-8 byte ceiling on `session.input`.
    // When Skills or prior chat history make the prompt longer, send Part 1 in
    // `session.input` and immediately flush the remaining parts via `input.text.append`
    // once `session.created` arrives.
    let (bootstrap_prompt, deferred_prompt_chunks) = prepare_prompt_chunks(&effective_prompt);
    if !deferred_prompt_chunks.is_empty() {
        logx::info(
            "SESSION",
            &format!(
                "Prompt is {} UTF-8 bytes (> {} limit); splitting into {} parts (1 bootstrap + {} appended)",
                effective_prompt.len(),
                MAX_PROMPT_CHUNK_BYTES,
                1 + deferred_prompt_chunks.len(),
                deferred_prompt_chunks.len()
            ),
        );
    }

    // Signaling via remote CPA backend OR local multi-account pool with automatic OAuth refresh & failover.
    // The auth that actually won is kept for the idle watchdog's classifier calls.
    let (answer, active_acct_label, active_auth) = if let Some(ref remote) = remote_cpa {
        let host = remote.display_host();
        emit(UiEvent::Connecting(format!("Connecting via CPA ({})…", host)));
        shared_state.set_live_status_for(&conv_id, "Connecting", Some(format!("remote:{}", host)), None);
        match crate::core::cpa_relay::remote_exchange_offer(
            remote,
            &bootstrap_prompt,
            &offer_sdp,
            &cfg.model,
            &cfg.reasoning,
        )
        .await
        {
            Ok((ans, label)) => (ans, label, None),
            Err(e) => {
                let msg = e.message().to_string();
                logx::error("CPA", &msg);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status_for(&conv_id, "Error", None, None);
                summary.error = Some(msg);
                return summary;
            }
        }
    } else if let Some(fb) = fallback_auth {
        emit(UiEvent::Connecting("Connecting to Skydive…".to_string()));
        match signaling::exchange_offer(
            &fb,
            &bootstrap_prompt,
            &offer_sdp,
            &cfg.model,
            &cfg.reasoning,
            proxy_override.as_deref(),
        )
        .await
        {
            Ok(ans) => (
                ans,
                fb.email
                    .clone()
                    .or(fb.plan_type.clone())
                    .unwrap_or_else(|| "codex-auth".to_string()),
                Some(fb),
            ),
            Err(e) => {
                let msg = e.message().to_string();
                logx::error("HTTP", &msg);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status_for(&conv_id, "Error", None, None);
                summary.error = Some(msg);
                return summary;
            }
        }
    } else {
        let mut chosen_ans = None;
        let mut chosen_label = String::new();
        let mut chosen_auth: Option<CodexAuth> = None;
        let mut last_err = "No enabled accounts available".to_string();
        let total = candidates.len();

        for (idx, mut acct) in candidates.into_iter().enumerate() {
            if stop_flag.load(Ordering::Relaxed) {
                emit(UiEvent::Finished("Cancelled".to_string()));
                shared_state.set_live_status_for(&conv_id, "Idle", None, None);
                return summary;
            }
            let label = acct.display_name();
            let now = auth::now_unix_secs();

            // Proactive OAuth refresh if token is expired or empty and refresh_token is available
            if auto_refresh && (acct.access_token.is_empty() || acct.is_expired(now)) {
                if let Some(ref rt) = acct.refresh_token.clone() {
                    emit(UiEvent::Connecting(format!("Refreshing {}…", label)));
                    match refresh_oauth_token(rt, proxy_override.as_deref()).await {
                        Ok((new_at, new_rt, new_id)) => {
                            if let Ok(mut store) = shared_state.store.lock() {
                                if let Ok(updated) =
                                    store.apply_refreshed_tokens(&acct.id, new_at, new_rt, new_id)
                                {
                                    acct = updated;
                                }
                            }
                        }
                        Err(re) => {
                            logx::warn(
                                "ACCT",
                                &format!("Pre-refresh failed for {}: {}", label, re),
                            );
                            if let Ok(mut store) = shared_state.store.lock() {
                                store.mark_error(&acct.id, &re);
                            }
                        }
                    }
                }
            }

            if acct.access_token.is_empty() {
                last_err = format!("Account {} has no usable access_token", label);
                continue;
            }

            let step_msg = if total > 1 {
                format!("Connecting ({}/{}: {})…", idx + 1, total, label)
            } else {
                format!("Connecting ({})…", label)
            };
            emit(UiEvent::Connecting(step_msg));
            shared_state.set_live_status_for(&conv_id, "Connecting", Some(label.clone()), None);

            let codex_auth = acct.to_codex_auth();
            match signaling::exchange_offer(
                &codex_auth,
                &bootstrap_prompt,
                &offer_sdp,
                &cfg.model,
                &cfg.reasoning,
                proxy_override.as_deref(),
            )
            .await
            {
                Ok(ans) => {
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_used(&acct.id);
                    }
                    chosen_ans = Some(ans);
                    chosen_label = label;
                    chosen_auth = Some(acct.to_codex_auth());
                    break;
                }
                Err(SignalingError::AuthExpired(msg)) => {
                    logx::warn("ACCT", &format!("{} returned 401: {}", label, msg));
                    // Reactive OAuth refresh retry once on 401
                    let mut retry_ok = None;
                    if auto_refresh {
                        if let Some(ref rt) = acct.refresh_token.clone() {
                            emit(UiEvent::Connecting(format!("Refreshing {}…", label)));
                            match refresh_oauth_token(rt, proxy_override.as_deref()).await {
                                Ok((new_at, new_rt, new_id)) => {
                                    if let Ok(mut store) = shared_state.store.lock() {
                                        if let Ok(updated) = store.apply_refreshed_tokens(
                                            &acct.id, new_at, new_rt, new_id,
                                        ) {
                                            acct = updated;
                                        }
                                    }
                                    if let Ok(ans2) = signaling::exchange_offer(
                                        &acct.to_codex_auth(),
                                        &bootstrap_prompt,
                                        &offer_sdp,
                                        &cfg.model,
                                        &cfg.reasoning,
                                        proxy_override.as_deref(),
                                    )
                                    .await
                                    {
                                        retry_ok = Some(ans2);
                                    }
                                }
                                Err(re) => {
                                    logx::warn(
                                        "ACCT",
                                        &format!("401 refresh failed for {}: {}", label, re),
                                    );
                                }
                            }
                        }
                    }
                    if let Some(ans2) = retry_ok {
                        if let Ok(mut store) = shared_state.store.lock() {
                            store.mark_used(&acct.id);
                        }
                        chosen_ans = Some(ans2);
                        chosen_label = label;
                        chosen_auth = Some(acct.to_codex_auth());
                        break;
                    }
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_error(&acct.id, &msg);
                    }
                    last_err = msg;
                }
                Err(SignalingError::RateLimited(msg)) => {
                    logx::warn(
                        "ACCT",
                        &format!("{} hit HTTP 429; cooling down & failing over", label),
                    );
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_rate_limited(&acct.id, &msg);
                    }
                    last_err = msg;
                }
                Err(SignalingError::Other(msg)) => {
                    logx::error("HTTP", &msg);
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_error(&acct.id, &msg);
                    }
                    last_err = msg;
                    break;
                }
            }
        }

        match chosen_ans {
            Some(ans) => (ans, chosen_label, chosen_auth),
            None => {
                emit(UiEvent::Error(last_err.clone()));
                shared_state.set_live_status_for(&conv_id, "Error", None, None);
                summary.error = Some(last_err);
                return summary;
            }
        }
    };

    recorder.update_meta(answer.session_id.clone(), Some(active_acct_label.clone()));
    recorder.record_event(
        "signaling.answer",
        json!({
            "session_id": answer.session_id,
            "account": active_acct_label,
            "sdp_bytes": answer.sdp.len(),
        }),
    );

    if let Err(e) = rtc.set_answer_sdp(&answer.sdp) {
        logx::error("RTC", &e);
        emit(UiEvent::Error(e.clone()));
        shared_state.set_live_status_for(&conv_id, "Error", Some(active_acct_label), None);
        summary.error = Some(e);
        return summary;
    }

    // Wait for WebRTC DataChannel session.created (up to 8s)
    let mut session_id = answer.session_id.clone();
    let mut session_created = false;
    let deadline_sc = Instant::now() + Duration::from_secs(8);
    while !session_created && Instant::now() < deadline_sc && !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(100), rtc_rx.recv()).await {
            Ok(Some(RtcEvent::DataMessage(txt))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    recorder.record_event("rtc.recv", v.clone());
                    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "session.created" => {
                            session_id = v
                                .get("session")
                                .and_then(|s| s.get("id"))
                                .and_then(|i| i.as_str())
                                .map(|s| s.to_string())
                                .or(session_id);
                            session_created = true;
                            logx::info(
                                "RTC",
                                &format!(
                                    "session.created id={} (account={})",
                                    session_id.as_deref().unwrap_or("?"),
                                    active_acct_label
                                ),
                            );
                        }
                        "error" => {
                            let em = v
                                .get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(|m| m.as_str())
                                .unwrap_or("Server error");
                            let msg = format!("Session error: {}", em);
                            logx::error("RTC", &msg);
                            emit(UiEvent::Error(msg.clone()));
                            shared_state.set_live_status_for(&conv_id, "Error", Some(active_acct_label), None);
                            summary.error = Some(msg);
                            return summary;
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(RtcEvent::DataChannelClosed)) | Ok(None) => {
                let msg = "WebRTC channel closed before session.created".to_string();
                logx::error("RTC", &msg);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status_for(&conv_id, "Error", Some(active_acct_label), None);
                summary.error = Some(msg);
                return summary;
            }
            Err(_) => {}
        }
    }
    if !session_created {
        let msg = "Timed out waiting for session.created".to_string();
        logx::error("RTC", &msg);
        emit(UiEvent::Error(msg.clone()));
        shared_state.set_live_status_for(&conv_id, "Error", Some(active_acct_label), None);
        summary.error = Some(msg);
        return summary;
    }

    summary.session_id = session_id.clone();
    recorder.update_meta(session_id.clone(), Some(active_acct_label.clone()));
    shared_state.set_live_status_for(
        &conv_id,
        "Live",
        Some(active_acct_label.clone()),
        session_id.clone(),
    );
    emit(UiEvent::Live {
        session_id: session_id.clone().unwrap_or_default(),
        status: format!("Live · {}", active_acct_label),
    });

    // Deliver any remaining prompt chunks (e.g. attached Skill instructions) right after session.created
    for (idx, chunk) in deferred_prompt_chunks.iter().enumerate() {
        let msg_val = json!({
            "type": "input.text.append",
            "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
            "source": "typed",
            "text": chunk,
        });
        let ok = rtc.send_json(&msg_val.to_string());
        recorder.record_event("rtc.send", json!({ "ok": ok, "payload": msg_val }));
        logx::info(
            "SESSION",
            &format!(
                "Sent deferred prompt part {}/{} ({} bytes, ok={})",
                idx + 2,
                1 + deferred_prompt_chunks.len(),
                chunk.len(),
                ok
            ),
        );
    }

    // Engage background hook input lock ONLY once Skydive session is live and starting to operate;
    // the RAII guard automatically releases all keys and unlocks the game whenever the session stops.
    let _session_input_lock = if target_hwnd.is_some() {
        shared_state.target.acquire_session_lock(&conv_id)
    } else {
        None
    };

    // Shared cursor tracking (used in PrintWindow test mode) + inspect keyframe flag
    let cursor_ax = Arc::new(AtomicI32::new(cfg.width / 2));
    let cursor_ay = Arc::new(AtomicI32::new(cfg.height / 2));
    let force_kf = Arc::new(AtomicBool::new(false));

    let mut video = match CapturePipeline::start(
        rtc.clone(),
        cfg.width,
        cfg.height,
        cfg.fps,
        src_ox,
        src_oy,
        src_w,
        src_h,
        target_hwnd.map(|a| a as win32::HWND),
        if target_hwnd.is_some() {
            Some((cursor_ax.clone(), cursor_ay.clone()))
        } else {
            None
        },
        force_kf.clone(),
        recorder.clone(),
        Some(shared_state.latest_frame_slot_for(&conv_id)),
    ) {
        Ok(v) => v,
        Err(e) => {
            logx::error("VIDEO", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status_for(&conv_id, "Error", Some(active_acct_label), None);
            summary.error = Some(e);
            return summary;
        }
    };

    let mut mic = if cfg.enable_mic {
        Some(MicStreamer::start(
            rtc.clone(),
            mic_enabled.clone(),
            mic_level.clone(),
            recorder.clone(),
        ))
    } else {
        None
    };

    // Dedicated executor worker thread so Win32 SendInput/sleeps never block the async runtime!
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Vec<ReadyCommand>>();
    let exec_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let exec_finished = Arc::new(AtomicBool::new(false));
    let exec_count_w = exec_count.clone();
    let exec_fin_w = exec_finished.clone();
    let rtc_w = rtc.clone();
    let ui_tx_w = ui_tx.clone();
    let stop_w = stop_flag.clone();
    let shared_w = shared_state.clone();
    let conv_id_w = conv_id.clone();
    let rec_exec = recorder.clone();
    let hwnd_addr = target_hwnd;
    let cax_w = cursor_ax.clone();
    let cay_w = cursor_ay.clone();
    let last_note = Arc::new(Mutex::new(None::<String>));
    let last_note_w = last_note.clone();
    let note_seq = Arc::new(AtomicU64::new(0));
    let note_seq_w = note_seq.clone();
    let (fw, fh) = (cfg.width, cfg.height);

    let exec_force_kf = force_kf.clone();
    let exec_thread = std::thread::spawn(move || {
        let mut executor = CommandExecutor::new(
            fw,
            fh,
            src_ox,
            src_oy,
            src_w,
            src_h,
            hwnd_addr.map(|a| a as win32::HWND),
            exec_force_kf,
            stop_w.clone(),
        );
        while let Ok(batch) = cmd_rx.recv() {
            let batch_hook = if hwnd_addr.is_some() {
                shared_w.target.current_hook_for(&conv_id_w)
            } else {
                None
            };
            executor.set_bg_hook(batch_hook);
            let mut results = Vec::with_capacity(batch.len());
            let mut batch_aborted = false;
            for rc in batch {
                if batch_aborted {
                    logx::info(
                        "CMD",
                        &format!(
                            "batch={} id={} -> skipped (earlier failure/interrupt)",
                            rc.batch_seq,
                            &rc.command_id[..rc.command_id.len().min(14)],
                        ),
                    );
                    rec_exec.record_event(
                        "cmd.exec",
                        json!({
                            "batch_seq": rc.batch_seq,
                            "command_id": rc.command_id,
                            "command": rc.command,
                            "status": "skipped",
                        }),
                    );
                    results.push(CommandResult {
                        command_id: rc.command_id,
                        status: "skipped",
                        timestamp: None,
                        code: None,
                        output: None,
                    });
                    continue;
                }
                let cursor_before = [executor.cur_x, executor.cur_y];
                let outcome = executor.execute(&rc.command);
                let cursor_after = [executor.cur_x, executor.cur_y];
                cax_w.store(executor.cur_x, Ordering::Relaxed);
                cay_w.store(executor.cur_y, Ordering::Relaxed);
                exec_count_w.fetch_add(1, Ordering::Relaxed);
                let ts = if outcome.status == "succeeded" {
                    Some(now_ntp_ms())
                } else {
                    None
                };
                logx::info(
                    "CMD",
                    &format!(
                        "batch={} id={} -> {} [{}]",
                        rc.batch_seq,
                        &rc.command_id[..rc.command_id.len().min(14)],
                        outcome.summary,
                        outcome.status
                    ),
                );
                rec_exec.record_event(
                    "cmd.exec",
                    json!({
                        "batch_seq": rc.batch_seq,
                        "command_id": rc.command_id,
                        "command": rc.command,
                        "cursor_before": cursor_before,
                        "cursor_after": cursor_after,
                        "status": outcome.status,
                        "summary": outcome.summary,
                        "code": outcome.code,
                        "output": outcome.output,
                        "timestamp_ntp_ms": ts,
                    }),
                );
                if let Some(note) = outcome.ui_note.clone() {
                    if let Ok(mut g) = last_note_w.lock() {
                        *g = Some(note.clone());
                    }
                    note_seq_w.fetch_add(1, Ordering::Relaxed);
                    shared_w.update_live_metrics_for(&conv_id_w, None, Some(note.clone()));
                    let _ = ui_tx_w.send(UiEvent::AiMessage(note));
                } else if !outcome.summary.ends_with("()") {
                    shared_w.update_live_metrics_for(&conv_id_w, None, Some(outcome.summary.clone()));
                    let _ = ui_tx_w.send(UiEvent::ActionUpdate(outcome.summary.clone()));
                }
                let failed_or_interrupted =
                    outcome.status == "failed" || outcome.status == "interrupted";
                results.push(CommandResult {
                    command_id: rc.command_id,
                    status: outcome.status,
                    timestamp: ts,
                    code: outcome.code,
                    output: outcome.output,
                });
                if failed_or_interrupted {
                    // Official Skydive contract: clear all held keys/buttons & skip remaining lines.
                    executor.release_all();
                    batch_aborted = true;
                    continue;
                }
                if outcome.finish {
                    exec_fin_w.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(55));
            }
            executor.set_bg_hook(None);
            if !results.is_empty() {
                let ack = build_command_results_json(&results);
                let ok = rtc_w.send_json(&ack);
                if let Ok(v) = serde_json::from_str::<Value>(&ack) {
                    rec_exec.record_event("rtc.send", json!({ "ok": ok, "payload": v }));
                }
                logx::info(
                    "RTC",
                    &format!(
                        "SENT computer.command.results ({} cmds, ok={})",
                        results.len(),
                        ok
                    ),
                );
            }
        }
        if hwnd_addr.is_some() {
            executor.set_bg_hook(shared_w.target.current_hook_for(&conv_id_w));
        }
        executor.release_all();
        executor.set_bg_hook(None);
    });

    let mut accumulator = CommandAccumulator::default();
    let mut stats_tick = tokio::time::interval(Duration::from_secs(2));
    stats_tick.tick().await;
    let deadline = cfg
        .timeout_secs
        .map(|s| Instant::now() + Duration::from_secs(s));

    // Idle watchdog: Skydive often ends a turn with a short message ("这关还差力量 S，星琼尚未领完")
    // and waits for the user instead of continuing the task. Before nudging it with "继续" we ask
    // the cheapest model whether that reply actually invites more work, then stop the session when
    // it stays silent for `idle_stop_secs`.
    let watchdog_auth = active_auth.clone();
    let watchdog_proxy = proxy_override.clone();
    let mut auto_continue_enabled = cfg
        .auto_continue_override
        .unwrap_or(cfg.idle_continue_secs > 0);
    let effective_continue_secs = if cfg.idle_continue_secs > 0 {
        cfg.idle_continue_secs
    } else {
        15
    };
    let idle_continue = Duration::from_secs(effective_continue_secs);
    let idle_stop = Duration::from_secs(cfg.idle_stop_secs);
    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
    idle_tick.tick().await;
    let mut last_activity = Instant::now();
    let mut last_continue: Option<Instant> = None;
    let mut auto_continues: u32 = 0;
    let mut last_auto_seq: u64 = 0;
    let mut auto_reset_reason: Option<String> = None;
    let mut precomputed_summary: Option<String> = None;
    let mut pending_summary_rx: Option<tokio::sync::oneshot::Receiver<String>> = None;
    let mut bg_summary_started = false;
    let mut explicit_finish_emitted = false;
    let mut unexpected_disconnect = false;

    while !stop_flag.load(Ordering::Relaxed)
        && !exec_finished.load(Ordering::Relaxed)
        && !rtc.shared().closed.load(Ordering::Relaxed)
    {
        let session_items = exec_count.load(Ordering::Relaxed)
            + note_seq.load(Ordering::Relaxed) as usize
            + auto_continues as usize;
        if session_items >= AUTO_RESET_MESSAGE_LIMIT && !bg_summary_started {
            bg_summary_started = true;
            let prior_snapshot: Vec<AgentChatMessage> = shared_state
                .agent_history()
                .into_iter()
                .filter(|item| item.conversation_id == conv_id && item.role != "recording")
                .collect();
            if let Some(reused) =
                crate::net::classifier::reusable_previous_summary(&prior_snapshot)
            {
                let reason = format!(
                    "单次 Skydive 会话已达 {} 条，本轮无新对话内容，直接沿用上一轮总结（0 耗时、0 额外额度）并立即重置",
                    session_items
                );
                logx::info("SESSION", &reason);
                precomputed_summary = Some(reused);
                auto_reset_reason = Some(reason);
                break;
            }
            logx::info(
                "SESSION",
                &format!(
                    "单次 Skydive 会话已达 {} 条（上限 {}）：保持 Skydive 持续运行，后台启动 {} ({}) 总结，总结完成后立即无缝重置",
                    session_items,
                    AUTO_RESET_MESSAGE_LIMIT,
                    crate::net::classifier::SUMMARY_MODEL,
                    crate::net::classifier::SUMMARY_REASONING_EFFORT
                ),
            );
            let shared_bg = shared_state.clone();
            let (tx, rx) = tokio::sync::oneshot::channel::<String>();
            pending_summary_rx = Some(rx);
            tokio::spawn(async move {
                let summary_text = match crate::net::classifier::summarize_history_with_pool(
                    &shared_bg,
                    &prior_snapshot,
                )
                .await
                {
                    Ok(text) => text,
                    Err(e) => {
                        logx::warn(
                            "SUMMARY",
                            &format!(
                                "Background pre-summary via {} ({}) failed ({}); falling back to clean non-action summary",
                                crate::net::classifier::SUMMARY_MODEL,
                                crate::net::classifier::SUMMARY_REASONING_EFFORT,
                                e
                            ),
                        );
                        crate::net::classifier::build_fallback_resume_prompt(&prior_snapshot, "")
                    }
                };
                let _ = tx.send(summary_text);
            });
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                logx::info("SESSION", "Timeout reached");
                emit(UiEvent::Finished("达到会话超时上限，已停止".to_string()));
                explicit_finish_emitted = true;
                break;
            }
        }

        // Optional automated proof check
        if let Some(ref pf) = cfg.proof_file {
            if let Ok(raw) = std::fs::read_to_string(pf) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v.get("verified").and_then(|b| b.as_bool()) == Some(true) {
                        logx::info("APP", "Proof verified=true! Observing final state for 2s…");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        exec_finished.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
        }

        tokio::select! {
            summary_res = async {
                match pending_summary_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            }, if pending_summary_rx.is_some() => {
                let total_items = exec_count.load(Ordering::Relaxed)
                    + note_seq.load(Ordering::Relaxed) as usize
                    + auto_continues as usize;
                match summary_res {
                    Ok(summary_text) => {
                        let reason = format!(
                            "后台 {} ({}) 总结已完成（当前累计 {} 条），立即无缝重置并切换新会话",
                            crate::net::classifier::SUMMARY_MODEL,
                            crate::net::classifier::SUMMARY_REASONING_EFFORT,
                            total_items
                        );
                        logx::info("SESSION", &reason);
                        precomputed_summary = Some(summary_text);
                        auto_reset_reason = Some(reason);
                        break;
                    }
                    Err(_) => {
                        let reason = format!(
                            "单次 Skydive 会话已达 {} 条，触发自动重置",
                            total_items
                        );
                        logx::warn("SESSION", &reason);
                        auto_reset_reason = Some(reason);
                        break;
                    }
                }
            }
            _ = idle_tick.tick() => {
                let idle = last_activity.elapsed();

                // Fast path: the model just sent a "paused mid-task" line (「还差力量 S」「下一个要肝哪个？」…).
                // The regex is precise enough that we can answer with 「继续」 without waiting for the
                // 15s idle timeout or paying for a classifier call. A 2s settle keeps us from cutting in
                // while the model is still streaming the rest of its turn.
                let seq = note_seq.load(Ordering::Relaxed);
                if auto_continue_enabled
                    && idle_continue.as_secs() > 0
                    && seq != last_auto_seq
                    && idle >= Duration::from_secs(2)
                {
                    let last_msg = last_note
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_default();
                    if crate::core::autocontinue::should_auto_continue(&last_msg) {
                        if binding_changed() {
                            let reason = format!(
                                "自动继续前检测到绑定方式已变更为 {}，自动重置并切换目标",
                                shared_state.target.describe_binding_for(&conv_id)
                            );
                            logx::info("SESSION", &reason);
                            auto_reset_reason = Some(reason);
                            break;
                        }
                        last_auto_seq = seq;
                        let msg_val = json!({
                            "type": "input.text.append",
                            "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
                            // The server only accepts the enum "typed" (or "spoken_summary" for voice).
                            "source": "typed",
                            "text": "继续",
                        });
                        let ok = rtc.send_json(&msg_val.to_string());
                        recorder.record_event("rtc.send", json!({ "ok": ok, "payload": msg_val }));
                        auto_continues += 1;
                        last_continue = Some(Instant::now());
                        logx::info(
                            "SESSION",
                            &format!(
                                "Pattern hit on {:?} -> auto-continue #{} (ok={})",
                                last_msg.chars().take(40).collect::<String>(),
                                auto_continues,
                                ok
                            ),
                        );
                        emit(UiEvent::AutoContinue {
                            count: auto_continues,
                            text: "继续".to_string(),
                            reason: "检测到阶段性汇报".to_string(),
                        });
                        continue;
                    }
                    last_auto_seq = seq;
                }

                if idle_stop.as_secs() > 0 && idle >= idle_stop {
                    let last_msg = last_note
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_default();
                    logx::info(
                        "SESSION",
                        &format!(
                            "Idle for {:.0}s (>= {}s) with no model activity: stopping session; last message: {}",
                            idle.as_secs_f64(),
                            idle_stop.as_secs(),
                            if last_msg.is_empty() { "<none>" } else { &last_msg }
                        ),
                    );
                    let stopped = if last_msg.is_empty() {
                        format!("Idle {}s, stopped", idle_stop.as_secs())
                    } else {
                        format!("Idle {}s, stopped: {}", idle_stop.as_secs(), last_msg)
                    };
                    emit(UiEvent::Finished(stopped));
                    explicit_finish_emitted = true;
                    break;
                }

                if auto_continue_enabled
                    && idle_continue.as_secs() > 0
                    && idle >= idle_continue
                    && last_continue.map(|t| t.elapsed() >= idle_continue).unwrap_or(true)
                {
                    // Ask the cheapest model whether the last reply actually invites more work.
                    // When the model went silent mid-task without sending any text message,
                    // nudge it directly instead of skipping auto-continue.
                    let last_msg = last_note
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_default();
                    let silent_stall = last_msg.trim().is_empty();
                    let verdict = if silent_stall {
                        Some(true)
                    } else if let Some(ref remote) = remote_cpa {
                        crate::net::classifier::should_auto_continue_remote(remote, &last_msg).await
                    } else {
                        match watchdog_auth.as_ref() {
                            Some(a) => {
                                crate::net::classifier::should_auto_continue(
                                    a,
                                    &last_msg,
                                    watchdog_proxy.as_deref(),
                                )
                                .await
                            }
                            None => None,
                        }
                    };

                    match verdict {
                        Some(true) => {
                            if binding_changed() {
                                let reason = format!(
                                    "闲置自动继续前检测到绑定方式已变更为 {}，自动重置并切换目标",
                                    shared_state.target.describe_binding_for(&conv_id)
                                );
                                logx::info("SESSION", &reason);
                                auto_reset_reason = Some(reason);
                                break;
                            }
                            let msg_val = json!({
                                "type": "input.text.append",
                                "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
                                // The server only accepts the enum "typed" (or "spoken_summary"
                                // for voice). A custom value like "auto" is rejected with
                                // "Expected a valid computer-profile event."
                                "source": "typed",
                                "text": "继续",
                            });
                            let msg = msg_val.to_string();
                            let ok = rtc.send_json(&msg);
                            recorder.record_event("rtc.send", json!({ "ok": ok, "payload": msg_val }));
                            auto_continues += 1;
                            last_continue = Some(Instant::now());
                            let reason = if silent_stall {
                                format!("静默闲置 {} 秒自动唤醒", idle_continue.as_secs())
                            } else {
                                format!("闲置 {} 秒后判定可继续", idle_continue.as_secs())
                            };
                            logx::info(
                                "SESSION",
                                &format!(
                                    "Idle {:.0}s: {} -> auto-continue #{} (ok={})",
                                    idle.as_secs_f64(),
                                    if silent_stall { "no assistant text (silent stall)" } else { "classifier said continue" },
                                    auto_continues,
                                    ok
                                ),
                            );
                            emit(UiEvent::AutoContinue {
                                count: auto_continues,
                                text: "继续".to_string(),
                                reason,
                            });
                        }
                        Some(false) => {
                            // The reply needs the human (question, missing credentials, hard blocker,
                            // or the task is already done), so there is nothing to continue.
                            logx::info(
                                "SESSION",
                                &format!(
                                    "Idle {:.0}s: classifier said the reply cannot be continued -> stopping session; last message: {}",
                                    idle.as_secs_f64(),
                                    if last_msg.is_empty() { "<none>" } else { &last_msg }
                                ),
                            );
                            // Surface the model's final line so the user can see WHY it stopped.
                            let stopped = if last_msg.is_empty() {
                                "无法继续，已停止".to_string()
                            } else {
                                format!("无法继续：{}", last_msg)
                            };
                            emit(UiEvent::Finished(stopped));
                            explicit_finish_emitted = true;
                            break;
                        }
                        None => {
                            // Classifier unavailable (network/API error): stay conservative and let
                            // the idle_stop deadline decide instead of guessing.
                            last_continue = Some(Instant::now());
                            logx::warn(
                                "SESSION",
                                "Idle watchdog: classifier unavailable, skipping auto-continue",
                            );
                        }
                    }
                }
            }
            _ = stats_tick.tick() => {
                rtc.request_stats();
                let st = rtc.stats();
                recorder.record_event(
                    "rtc.stats",
                    json!({
                        "rtt_ms": st.rtt_ms,
                        "frames_sent": st.frames_sent,
                        "bytes_sent": st.bytes_sent,
                        "packets_sent": st.packets_sent,
                    }),
                );
                shared_state.update_live_metrics_for(&conv_id, Some(st.rtt_ms), None);
                emit(UiEvent::Stats {
                    rtt_ms: st.rtt_ms,
                    frames_sent: st.frames_sent,
                    bytes_sent: st.bytes_sent,
                });
            }
            steer_opt = steer_rx.recv() => {
                if let Some(cmd) = steer_opt {
                    if let Some(ac) = cmd.auto_continue {
                        auto_continue_enabled = ac;
                        logx::info(
                            "SESSION",
                            &format!("Updated live auto_continue={}", auto_continue_enabled),
                        );
                    }
                    let trimmed = cmd.text.trim();
                    if !trimmed.is_empty() {
                        match cmd.record {
                            Some(true) => {
                                let meta = build_meta(
                                    trimmed.to_string(),
                                    session_id.clone(),
                                    Some(active_acct_label.clone()),
                                );
                                match SessionRecorder::start(&recordings_base_dir, meta) {
                                    Ok(new_rec) => {
                                        let new_dir = new_rec.dir().to_string_lossy().to_string();
                                        new_rec.record_event(
                                            "session.start",
                                            json!({
                                                "rotated": true,
                                                "trigger": "chat_send",
                                                "session_id": session_id,
                                                "account": active_acct_label,
                                                "model": cfg.model,
                                                "reasoning": cfg.reasoning,
                                                "fps": cfg.fps,
                                                "frame_size": [cfg.width, cfg.height],
                                                "screen_geometry": [src_ox, src_oy, src_w, src_h],
                                                "window_title": effective_window_title,
                                                "prompt": trimmed,
                                                "enable_mic": cfg.enable_mic,
                                            }),
                                        );
                                        let shared_cb = shared_state.clone();
                                        let conv_cb = conv_id.clone();
                                        recorder.rotate_async_with_callback(
                                            Some(new_rec),
                                            json!({
                                                "rotated": true,
                                                "trigger": "chat_send",
                                                "session_id": session_id,
                                                "next_recording_dir": new_dir,
                                            }),
                                            move |old_dir| {
                                                push_recording_chat_notice(&shared_cb, &conv_cb, &old_dir);
                                            },
                                        );
                                        force_kf.store(true, Ordering::SeqCst);
                                        summary.debug_record_dir = Some(new_dir.clone());
                                        shared_state.set_recording_status_for(&conv_id, Some(new_dir.clone()));
                                        logx::info("REC", &format!("Rotated live recording -> {}", new_dir));
                                    }
                                    Err(e) => {
                                        logx::warn("REC", &format!("Failed rotating live recording: {}", e));
                                    }
                                }
                            }
                            Some(false) if !cfg.debug_mode && recorder.is_active() => {
                                let shared_cb = shared_state.clone();
                                let conv_cb = conv_id.clone();
                                recorder.rotate_async_with_callback(
                                    None,
                                    json!({
                                        "stopped_by_chat_toggle": true,
                                        "session_id": session_id,
                                    }),
                                    move |old_dir| {
                                        push_recording_chat_notice(&shared_cb, &conv_cb, &old_dir);
                                    },
                                );
                                shared_state.set_recording_status_for(&conv_id, None);
                                logx::info("REC", "Stopped temporary chat recording (record toggle off)");
                            }
                            _ => {}
                        }
                        let chunks = split_utf8_chunks(trimmed, MAX_PROMPT_CHUNK_BYTES);
                        let mut all_ok = true;
                        for (idx, chunk) in chunks.iter().enumerate() {
                            let msg_val = json!({
                                "type": "input.text.append",
                                "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
                                "source": "typed",
                                "text": chunk,
                            });
                            let msg = msg_val.to_string();
                            let ok = rtc.send_json(&msg);
                            all_ok &= ok;
                            recorder.record_event("rtc.send", json!({ "ok": ok, "payload": msg_val }));
                            if chunks.len() > 1 {
                                logx::info(
                                    "STEER",
                                    &format!(
                                        "Sent steering part {}/{} ({} bytes, ok={})",
                                        idx + 1,
                                        chunks.len(),
                                        chunk.len(),
                                        ok
                                    ),
                                );
                            }
                        }
                        logx::info(
                            "STEER",
                            &format!(
                                "Sent steering text ({} bytes in {} part(s), ok={})",
                                trimmed.len(),
                                chunks.len(),
                                all_ok
                            ),
                        );
                        let preview: String = trimmed.chars().take(120).collect();
                        emit(UiEvent::ActionUpdate(format!("Sent: {}", preview)));
                    }
                }
            }
            ev_opt = tokio::time::timeout(Duration::from_millis(120), rtc_rx.recv()) => {
                match ev_opt {
                    Ok(Some(RtcEvent::DataMessage(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            recorder.record_event("rtc.recv", v.clone());
                            // Any inbound model traffic counts as activity for the watchdog.
                            last_activity = Instant::now();
                            last_continue = None;
                            match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                "computer.commands" => {
                                    let ready = accumulator.ingest(&v);
                                    if !ready.is_empty() {
                                        let _ = cmd_tx.send(ready);
                                    }
                                }
                                "error" => {
                                    let em = v
                                        .get("error")
                                        .and_then(|e| e.get("message"))
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("Unknown error");
                                    logx::warn("RTC", &format!("Server error: {}", em));
                                    emit(UiEvent::ActionUpdate(format!("Err: {}", em)));
                                }
                                "computer.inspect.started" => {
                                    logx::info("RTC", "computer.inspect.started");
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Some(RtcEvent::DataChannelClosed)) | Ok(None) => {
                        logx::info("RTC", "DataChannel closed");
                        unexpected_disconnect = true;
                        break;
                    }
                    Err(_) => {}
                }
            }
        }
    }

    drop(cmd_tx);
    let _ = exec_thread.join();

    if let Some(ref save_path) = cfg.save_frame {
        match video.save_last_frame_png(save_path) {
            Ok(_) => logx::info("VIDEO", &format!("Saved snapshot -> {}", save_path)),
            Err(e) => logx::warn("VIDEO", &format!("Failed saving snapshot: {}", e)),
        }
    }

    rtc.request_stats();
    if auto_reset_reason.is_none() {
        tokio::time::sleep(Duration::from_millis(260)).await;
    }
    let final_stats = rtc.stats();
    if let Some(mut m) = mic.take() {
        m.stop();
    }
    video.stop();

    summary.elapsed_s = t_start.elapsed().as_secs_f64();
    summary.frames_pushed = video.frames_pushed.load(Ordering::Relaxed);
    summary.keyframes_pushed = video.keyframes_pushed.load(Ordering::Relaxed);
    summary.pli_requests = video.pli_requests.load(Ordering::Relaxed);
    summary.rtc_stats = final_stats;
    summary.commands_executed = exec_count.load(Ordering::Relaxed);
    summary.finished = exec_finished.load(Ordering::Relaxed);

    if let Some(dir) = recorder.current_dir() {
        summary.debug_record_dir = Some(dir.to_string_lossy().to_string());
    }
    let finalized_dir = recorder.finalize_sync(json!({
        "session_id": summary.session_id,
        "elapsed_s": (summary.elapsed_s * 100.0).round() / 100.0,
        "frames_pushed": summary.frames_pushed,
        "keyframes_pushed": summary.keyframes_pushed,
        "pli_requests": summary.pli_requests,
        "rtc_frames_sent": summary.rtc_stats.frames_sent,
        "rtc_bytes_sent": summary.rtc_stats.bytes_sent,
        "rtc_rtt_ms": (summary.rtc_stats.rtt_ms * 10.0).round() / 10.0,
        "commands_executed": summary.commands_executed,
        "finished": summary.finished,
        "error": summary.error,
    }));
    if shared_state.is_current_session_run(&conv_id, run_gen) {
        shared_state.set_recording_status_for(&conv_id, None);
        shared_state.clear_latest_frame_for(&conv_id);
    }
    if let Some(dir) = finalized_dir {
        push_recording_chat_notice(&shared_state, &conv_id, &dir);
    }

    // Explicitly drop the session input lock before emitting AutoReset/Finished so a seamlessly
    // restarted session starts from a clean lock & capture state.
    drop(_session_input_lock);

    let still_current = shared_state.is_current_session_run(&conv_id, run_gen);
    let rtc_closed_unexpectedly = (unexpected_disconnect || rtc.shared().closed.load(Ordering::Relaxed))
        && !stop_flag.load(Ordering::Relaxed)
        && !summary.finished
        && !explicit_finish_emitted
        && auto_reset_reason.is_none();

    if let Some(reason) = auto_reset_reason.filter(|_| !stop_flag.load(Ordering::Relaxed)) {
        if still_current {
            shared_state.set_live_status_for(&conv_id, "Connecting", None, None);
        }
        emit(UiEvent::AutoReset {
            reason,
            precomputed_summary,
            reconnect_attempt: 0,
        });
    } else if rtc_closed_unexpectedly && auto_continue_enabled {
        let had_progress =
            summary.commands_executed > 0 || note_seq.load(Ordering::Relaxed) > 0;
        let next_attempt = next_disconnect_reconnect_attempt(cfg.reconnect_attempt, had_progress);
        if next_attempt <= MAX_DISCONNECT_RECONNECTS {
            let backoff_secs = disconnect_reconnect_backoff_secs(next_attempt);
            let notice = format!(
                "检测到 WebRTC 连接意外断开（DataChannel closed），已开启自动继续，{} 秒后自动重连续跑（第 {}/{} 次）…",
                backoff_secs, next_attempt, MAX_DISCONNECT_RECONNECTS
            );
            logx::warn("SESSION", &notice);
            shared_state.push_agent_message_for(&conv_id, "system", notice.clone());
            if still_current {
                shared_state.set_live_status_for(&conv_id, "Connecting", None, None);
            }
            let wait_deadline = Instant::now() + Duration::from_secs(backoff_secs);
            while Instant::now() < wait_deadline && !stop_flag.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if stop_flag.load(Ordering::Relaxed) {
                if shared_state.is_current_session_run(&conv_id, run_gen) {
                    shared_state.set_live_status_for(&conv_id, "Stopped", None, None);
                }
                emit(UiEvent::Finished("Stopped".to_string()));
            } else {
                let prior_snapshot: Vec<AgentChatMessage> = shared_state
                    .agent_history()
                    .into_iter()
                    .filter(|item| item.conversation_id == conv_id && item.role != "recording")
                    .collect();
                let reused = crate::net::classifier::reusable_previous_summary(&prior_snapshot);
                emit(UiEvent::AutoReset {
                    reason: notice,
                    precomputed_summary: reused,
                    reconnect_attempt: next_attempt,
                });
            }
        } else {
            let msg = format!(
                "连接已断开（WebRTC DataChannel closed，连续自动重连 {} 次仍无进展，已停止）",
                MAX_DISCONNECT_RECONNECTS
            );
            logx::warn("SESSION", &msg);
            if still_current {
                shared_state.set_live_status_for(&conv_id, "Disconnected", None, None);
            }
            emit(UiEvent::Finished(msg));
        }
    } else if explicit_finish_emitted {
        if still_current {
            shared_state.set_live_status_for(&conv_id, "Stopped", None, None);
        }
    } else if summary.finished {
        if still_current {
            shared_state.set_live_status_for(&conv_id, "Done", None, None);
        }
        emit(UiEvent::Finished("Done".to_string()));
    } else if stop_flag.load(Ordering::Relaxed) {
        if still_current {
            shared_state.set_live_status_for(&conv_id, "Stopped", None, None);
        }
        emit(UiEvent::Finished("Stopped".to_string()));
    } else {
        if still_current {
            shared_state.set_live_status_for(&conv_id, "Disconnected", None, None);
        }
        emit(UiEvent::Finished(
            "连接已断开（WebRTC DataChannel closed）".to_string(),
        ));
    }
    summary
}

fn next_disconnect_reconnect_attempt(prev_attempt: u32, had_progress: bool) -> u32 {
    if had_progress {
        1
    } else {
        prev_attempt.saturating_add(1)
    }
}

fn disconnect_reconnect_backoff_secs(attempt: u32) -> u64 {
    (attempt.clamp(1, 5) as u64) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_disconnect_reconnect_attempt_and_backoff() {
        // First disconnect after real progress starts at attempt 1 with 2s backoff.
        assert_eq!(next_disconnect_reconnect_attempt(0, true), 1);
        assert_eq!(next_disconnect_reconnect_attempt(2, true), 1);
        // Consecutive disconnects with zero progress escalate up to MAX_DISCONNECT_RECONNECTS + 1.
        assert_eq!(next_disconnect_reconnect_attempt(0, false), 1);
        assert_eq!(next_disconnect_reconnect_attempt(1, false), 2);
        assert_eq!(next_disconnect_reconnect_attempt(2, false), 3);
        assert_eq!(next_disconnect_reconnect_attempt(3, false), 4);
        assert!(next_disconnect_reconnect_attempt(3, false) > MAX_DISCONNECT_RECONNECTS);
        assert_eq!(disconnect_reconnect_backoff_secs(1), 2);
        assert_eq!(disconnect_reconnect_backoff_secs(2), 4);
        assert_eq!(disconnect_reconnect_backoff_secs(3), 6);
    }

    #[test]
    fn test_split_utf8_chunks_respects_boundaries_and_limit() {
        let short = "开始钓鱼";
        let (first, rest) = prepare_prompt_chunks(short);
        assert_eq!(first, short);
        assert!(rest.is_empty());

        let long = (0..120)
            .map(|i| format!("第{}行：按住左键瞄准鱼影后等待右下角变色再收杆\n", i))
            .collect::<String>();
        assert!(long.len() > 2048);
        let (first, rest) = prepare_prompt_chunks(&long);
        assert!(!rest.is_empty());
        assert!(first.len() < 1900);
        for c in &rest {
            assert!(c.len() < 1900);
        }
    }
}
