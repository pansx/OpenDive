//! Multi-account CPA / Codex credential store, parser, OAuth refresh, live quota probe, and failover engine.
//!
//! Supported import formats:
//!   1. CLIProxyAPI (CPA) flat `codex-*.json` (`type: "codex"`, top-level `access_token`, `refresh_token`, `account_id`, `email`)
//!   2. Official Codex CLI nested `auth.json` (`tokens: { access_token, refresh_token, id_token, account_id }`)
//!   3. CPA `agent_identity` + `tokens` nested format
//!   4. JSON arrays (`[...]`), `{ "accounts": [...] }`, `{ "items": [...] }`, or NDJSON lines
//!   5. One-click scan of `~/.codex/auth.json`, `~/.cli-proxy-api/*.json`, or a custom directory

use crate::core::auth::{codex_auth_path, decode_jwt_claims, now_unix_secs, CodexAuth};
use crate::core::logx;
use crate::core::target::TargetManager;
use crate::core::vision::{DirectInputController, OcrWorkerPool};
use crate::media::capture::CapturedFrame;
use crate::net::signaling;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const OPENAI_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const WHAM_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const COOLDOWN_429_SECS: u64 = 15 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub model: String,
    pub reasoning: String,
    pub fps: u32,
    pub enable_mic: bool,
    /// "failover" | "round_robin" | "pinned"
    pub strategy: String,
    pub active_account_id: Option<String>,
    pub proxy_override: Option<String>,
    pub auto_refresh: bool,
    pub panel_port: u16,
    /// Bind address for the embedded CPA/panel HTTP server (default: "0.0.0.0").
    pub panel_bind: String,
    /// API key required by remote edge clients calling `/api/cpa/*` on this backend.
    pub cpa_api_key: String,
    /// Optional remote CPA backend base URL (e.g. `https://3090.xxx.ts.net` or `http://100.x.y.z:17891`).
    /// When set, this OpenDive instance operates as an edge frontend using the remote CPA pool.
    pub remote_cpa_url: Option<String>,
    /// API key sent to the remote CPA backend via `Authorization: Bearer <key>`.
    pub remote_cpa_api_key: Option<String>,
    pub debug_mode: bool,
    pub debug_dir: Option<String>,
    /// Auto-continue when the model goes idle mid-task (0 disables).
    pub idle_continue_secs: u64,
    /// Stop the session when it stays idle this long (0 disables).
    pub idle_stop_secs: u64,
}

impl AppSettings {
    pub fn generate_cpa_api_key() -> String {
        format!("odk_{}", Uuid::new_v4().simple())
    }

    pub fn remote_cpa_config(&self) -> Option<crate::core::cpa_relay::RemoteCpaConfig> {
        let url = self
            .remote_cpa_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let key = self
            .remote_cpa_api_key
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        Some(crate::core::cpa_relay::RemoteCpaConfig::new(url, key))
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            model: "sd-fast".to_string(),
            reasoning: "low".to_string(),
            fps: 8,
            enable_mic: true,
            strategy: "failover".to_string(),
            active_account_id: None,
            proxy_override: None,
            auto_refresh: true,
            panel_port: 17891,
            panel_bind: "0.0.0.0".to_string(),
            cpa_api_key: String::new(),
            remote_cpa_url: None,
            remote_cpa_api_key: None,
            debug_mode: false,
            debug_dir: None,
            idle_continue_secs: 15,
            idle_stop_secs: 60,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AccountQuota {
    pub allowed: bool,
    pub limit_reached: bool,
    pub primary_used_percent: Option<f64>,
    pub primary_reset_after_secs: Option<u64>,
    pub secondary_used_percent: Option<f64>,
    pub secondary_reset_after_secs: Option<u64>,
    pub checked_at_unix: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredAccount {
    pub id: String,
    pub label: String,
    pub email: Option<String>,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub exp_unix: Option<u64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub source: String,
    pub added_at_unix: u64,
    pub last_refresh_unix: Option<u64>,
    pub last_used_unix: Option<u64>,
    pub cooldown_until_unix: Option<u64>,
    pub last_error: Option<String>,
    pub quota: Option<AccountQuota>,
}

fn default_true() -> bool {
    true
}

impl StoredAccount {
    pub fn to_codex_auth(&self) -> CodexAuth {
        CodexAuth {
            access_token: self.access_token.clone(),
            account_id: self.account_id.clone(),
            plan_type: self.plan_type.clone(),
            exp_unix: self.exp_unix,
            email: self.email.clone(),
        }
    }

    pub fn display_name(&self) -> String {
        if let Some(ref e) = self.email {
            if !e.trim().is_empty() {
                return e.clone();
            }
        }
        if !self.label.trim().is_empty() {
            return self.label.clone();
        }
        self.account_id
            .as_deref()
            .map(|a| a.chars().take(12).collect())
            .unwrap_or_else(|| self.id.clone())
    }

    pub fn is_in_cooldown(&self, now: u64) -> bool {
        self.cooldown_until_unix.map(|t| t > now).unwrap_or(false)
    }

    pub fn is_expired(&self, now: u64) -> bool {
        self.exp_unix.map(|e| e <= now + 30).unwrap_or(false)
    }

    pub fn is_expiring_soon(&self, now: u64) -> bool {
        self.exp_unix
            .map(|e| e > now + 30 && e <= now + 3600)
            .unwrap_or(false)
    }

    pub fn status_tag(&self, now: u64) -> &'static str {
        if !self.enabled {
            return "disabled";
        }
        if self.is_in_cooldown(now) {
            return "cooldown";
        }
        if let Some(ref q) = self.quota {
            if q.limit_reached || !q.allowed {
                return "quota_full";
            }
        }
        if self.is_expired(now) {
            return "expired";
        }
        if self.is_expiring_soon(now) {
            return "expiring";
        }
        "ready"
    }

    pub fn to_public_view(&self, is_active: bool, now: u64) -> PublicAccountView {
        PublicAccountView {
            id: self.id.clone(),
            label: self.display_name(),
            email: self.email.clone(),
            account_id: self.account_id.clone(),
            plan_type: self.plan_type.clone(),
            token_preview: mask_token(&self.access_token),
            has_refresh_token: self
                .refresh_token
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false),
            exp_unix: self.exp_unix,
            enabled: self.enabled,
            source: self.source.clone(),
            added_at_unix: self.added_at_unix,
            last_refresh_unix: self.last_refresh_unix,
            last_used_unix: self.last_used_unix,
            cooldown_until_unix: self.cooldown_until_unix,
            last_error: self.last_error.clone(),
            quota: self.quota.clone(),
            is_active,
            status: self.status_tag(now).to_string(),
        }
    }
}

/// Sanitized account projection returned by the local Web API (NEVER includes plaintext tokens).
#[derive(Clone, Debug, Serialize)]
pub struct PublicAccountView {
    pub id: String,
    pub label: String,
    pub email: Option<String>,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub token_preview: String,
    pub has_refresh_token: bool,
    pub exp_unix: Option<u64>,
    pub enabled: bool,
    pub source: String,
    pub added_at_unix: u64,
    pub last_refresh_unix: Option<u64>,
    pub last_used_unix: Option<u64>,
    pub cooldown_until_unix: Option<u64>,
    pub last_error: Option<String>,
    pub quota: Option<AccountQuota>,
    pub is_active: bool,
    pub status: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LiveSessionStatus {
    pub state: String,
    pub active_account: Option<String>,
    pub session_id: Option<String>,
    pub rtt_ms: f64,
    pub last_action: Option<String>,
    pub recording: bool,
    pub recording_dir: Option<String>,
    pub last_recording_dir: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ImportSummary {
    pub imported: usize,
    pub updated: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedAccounts {
    accounts: Vec<StoredAccount>,
    #[serde(default)]
    rr_cursor: usize,
}

pub struct AccountStore {
    data_dir: PathBuf,
    accounts: Vec<StoredAccount>,
    rr_cursor: usize,
    settings: AppSettings,
}

#[derive(Clone, Debug)]
pub struct WebCommand {
    pub conversation_id: String,
    pub text: String,
    pub record: bool,
    pub auto_continue: Option<bool>,
    /// When `true`, tear down any currently active WebRTC session for this conversation
    /// WITHOUT clearing chat history, summarize prior history with `gpt-6.3-astra` (low),
    /// and start a fresh WebRTC session using that concise summary as the first prompt.
    pub reset: bool,
}

pub struct SharedAppState {
    pub store: Mutex<AccountStore>,
    pub live: Mutex<LiveSessionStatus>,
    pub live_sessions: Mutex<HashMap<String, LiveSessionStatus>>,
    pub panel_url: Mutex<Option<String>>,
    pub web_commands: Mutex<VecDeque<WebCommand>>,
    pub agent_chat: Mutex<VecDeque<AgentChatMessage>>,
    pub logical_session_id: Mutex<String>,
    pub active_conversation_id: Mutex<Option<String>>,
    pub agent_history_path: PathBuf,
    pub web_stop_requests: Mutex<VecDeque<Option<String>>>,
    pub skill_dir: PathBuf,
    pub latest_frame: Arc<Mutex<Option<Arc<CapturedFrame>>>>,
    pub latest_frames: Mutex<HashMap<String, Arc<Mutex<Option<Arc<CapturedFrame>>>>>>,
    pub ocr_pool: Arc<OcrWorkerPool>,
    pub target: Arc<TargetManager>,
    pub direct_input: Arc<DirectInputController>,
    next_session_run_gen: AtomicU64,
    active_session_run_gen: Mutex<HashMap<String, u64>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentChatMessage {
    pub id: u64,
    pub role: String,
    pub text: String,
    pub session_id: Option<String>,
    pub conversation_id: String,
    pub timestamp_ms: u128,
}

impl SharedAppState {
    pub fn load_or_init() -> Self {
        let mut store = AccountStore::load_or_init();
        store.bootstrap_default_codex_if_empty();
        let agent_history_path = store.data_dir().join("agent_sessions.json");
        let saved: Vec<AgentChatMessage> = fs::read_to_string(&agent_history_path)
            .ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
        let logical_session_id = saved.last().map(|message| message.conversation_id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let skill_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().and_then(Path::parent).map(Path::to_path_buf))
            .unwrap_or_else(|| store.data_dir().to_path_buf())
            .join("skills");
        let _ = fs::create_dir_all(&skill_dir);
        let ocr_pool = Arc::new(OcrWorkerPool::new(store.data_dir()));
        let target = Arc::new(TargetManager::new());
        let direct_input = Arc::new(DirectInputController::new(target.clone()));
        Self {
            store: Mutex::new(store),
            live: Mutex::new(LiveSessionStatus {
                state: "Idle".to_string(),
                ..Default::default()
            }),
            live_sessions: Mutex::new(HashMap::new()),
            panel_url: Mutex::new(None),
            web_commands: Mutex::new(VecDeque::new()),
            agent_chat: Mutex::new(saved.into_iter().collect()),
            logical_session_id: Mutex::new(logical_session_id),
            active_conversation_id: Mutex::new(None),
            agent_history_path,
            web_stop_requests: Mutex::new(VecDeque::new()),
            skill_dir,
            latest_frame: Arc::new(Mutex::new(None)),
            latest_frames: Mutex::new(HashMap::new()),
            ocr_pool,
            target,
            direct_input,
            next_session_run_gen: AtomicU64::new(1),
            active_session_run_gen: Mutex::new(HashMap::new()),
        }
    }

    /// Registers a new live execution generation for `conversation_id` so a dying older
    /// `run_session` cannot overwrite the replacement session's live status or frame slot.
    pub fn begin_session_run(&self, conversation_id: &str) -> u64 {
        let gen = self.next_session_run_gen.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.active_session_run_gen.lock() {
            map.insert(conversation_id.to_string(), gen);
        }
        gen
    }

    /// Returns `true` if `run_gen` is still the latest registered run for `conversation_id`.
    pub fn is_current_session_run(&self, conversation_id: &str, run_gen: u64) -> bool {
        self.active_session_run_gen
            .lock()
            .ok()
            .and_then(|map| map.get(conversation_id).copied())
            .map(|cur| cur == run_gen)
            .unwrap_or(true)
    }

    pub fn current_conversation_id(&self) -> String {
        self.logical_session_id
            .lock()
            .map(|id| id.clone())
            .unwrap_or_else(|_| crate::core::target::DEFAULT_SESSION_KEY.to_string())
    }

    pub fn latest_frame_slot_for(
        &self,
        conversation_id: &str,
    ) -> Arc<Mutex<Option<Arc<CapturedFrame>>>> {
        let key = if conversation_id.trim().is_empty() {
            self.current_conversation_id()
        } else {
            conversation_id.trim().to_string()
        };
        if let Ok(mut map) = self.latest_frames.lock() {
            return map
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(None)))
                .clone();
        }
        self.latest_frame.clone()
    }

    pub fn clear_latest_frame_for(&self, conversation_id: &str) {
        let slot = self.latest_frame_slot_for(conversation_id);
        if let Ok(mut g) = slot.lock() {
            *g = None;
        }
        if conversation_id == self.current_conversation_id() {
            if let Ok(mut g) = self.latest_frame.lock() {
                *g = None;
            }
        }
    }

    pub fn enqueue_web_command_for(
        &self,
        conversation_id: Option<String>,
        text: String,
        record: bool,
        auto_continue: Option<bool>,
    ) -> String {
        let cid = conversation_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.current_conversation_id());
        self.push_agent_message_for(&cid, "user", text.clone());
        if let Ok(mut queue) = self.web_commands.lock() {
            queue.push_back(WebCommand {
                conversation_id: cid.clone(),
                text,
                record,
                auto_continue,
                reset: false,
            });
        }
        cid
    }

    /// Queue a context-preserving session reset for `conversation_id`.
    /// Never clears persisted chat history; the next session summarizes prior history with
    /// `gpt-6.3-astra` (low) and uses that concise summary as its bootstrap prompt.
    pub fn enqueue_web_reset_for(
        &self,
        conversation_id: Option<String>,
        text: String,
        record: bool,
        auto_continue: Option<bool>,
    ) -> String {
        let cid = conversation_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.current_conversation_id());
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            self.push_agent_message_for(&cid, "user", trimmed.clone());
        }
        if let Ok(mut queue) = self.web_commands.lock() {
            queue.push_back(WebCommand {
                conversation_id: cid.clone(),
                text: trimmed,
                record,
                auto_continue,
                reset: true,
            });
        }
        cid
    }

    pub fn enqueue_web_command_with_skills(
        &self,
        conversation_id: Option<String>,
        text: String,
        skills: &[String],
        record: bool,
        auto_continue: Option<bool>,
    ) -> (String, Vec<String>, usize) {
        let mut prefix = String::new();
        let mut attached = Vec::new();
        for skill in skills.iter().take(12) {
            match self.read_skill(skill) {
                Some(content) => {
                    prefix.push_str("\n\n<skill name=\"");
                    prefix.push_str(skill);
                    prefix.push_str("\">\n");
                    prefix.push_str(&content);
                    prefix.push_str("\n</skill>");
                    attached.push(skill.clone());
                }
                None => {
                    logx::warn(
                        "SKILL",
                        &format!(
                            "Requested skill '{}' not found in {}",
                            skill,
                            self.skill_dir.display()
                        ),
                    );
                }
            }
        }
        let prompt = if prefix.is_empty() {
            text
        } else {
            format!(
                "Use the following selected skills as additional instructions before handling the user's request.\n{}\n\nUser request:\n{}",
                prefix, text
            )
        };
        let prompt_chars = prompt.chars().count();
        if !attached.is_empty() {
            logx::info(
                "SKILL",
                &format!(
                    "Attached {} skill(s): {:?} (total prompt={} chars)",
                    attached.len(),
                    attached,
                    prompt_chars
                ),
            );
        }
        let cid = self.enqueue_web_command_for(conversation_id, prompt, record, auto_continue);
        (cid, attached, prompt_chars)
    }

    pub fn list_skills(&self) -> Vec<String> {
        fs::read_dir(&self.skill_dir).ok().into_iter().flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
            .filter_map(|entry| entry.path().file_stem().and_then(|name| name.to_str()).map(str::to_string))
            .collect()
    }

    pub fn read_skill(&self, name: &str) -> Option<String> {
        if name.is_empty() || name.chars().any(|c| c == '/' || c == '\\' || c == ':') { return None; }
        fs::read_to_string(self.skill_dir.join(format!("{}.md", name))).ok()
    }

    pub fn save_skill_markdown(&self, text: &str) -> Option<String> {
        let body = text.trim();
        let body = if let Some((_, rest)) = body.split_once("```markdown") {
            rest.split("```").next().unwrap_or(rest).trim()
        } else if body.starts_with("```") {
            body.split_once('\n').map(|(_, rest)| rest.split("```").next().unwrap_or(rest).trim()).unwrap_or(body)
        } else { body };
        if !body.starts_with("---") || !body.contains("name:") { return None; }
        let name = body.lines().find_map(|line| line.trim().strip_prefix("name:"))
            .map(|name| name.trim().trim_matches('"').trim_matches('\''))
            .filter(|name| !name.is_empty())
            .unwrap_or("extracted-skill");
        let slug: String = name.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else if c == '-' || c == '_' { c } else { '-' }).collect();
        let slug = slug.trim_matches('-');
        if slug.is_empty() { return None; }
        let _ = fs::create_dir_all(&self.skill_dir);
        fs::write(self.skill_dir.join(format!("{}.md", slug)), body).ok()?;
        Some(slug.to_string())
    }

    pub fn push_agent_message_for(&self, conversation_id: &str, role: &str, text: String) {
        let cid = if conversation_id.trim().is_empty() {
            self.current_conversation_id()
        } else {
            conversation_id.trim().to_string()
        };
        let session_id = self
            .live_sessions
            .lock()
            .ok()
            .and_then(|map| map.get(&cid).and_then(|s| s.session_id.clone()));
        self.record_chat(role, text, cid, session_id);
    }

    pub fn record_chat(&self, role: &str, text: String, conversation_id: String, session_id: Option<String>) {
        if let Ok(mut chat) = self.agent_chat.lock() {
            let id = chat.back().map(|item| item.id + 1).unwrap_or(1);
            chat.push_back(AgentChatMessage {
                id,
                role: role.to_string(),
                text,
                session_id,
                conversation_id,
                timestamp_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            });
            trim_agent_chat_per_session(&mut chat, 20_000, 50);
            let _ = fs::write(&self.agent_history_path, serde_json::to_vec(&*chat).unwrap_or_default());
        }
    }

    pub fn agent_history(&self) -> Vec<AgentChatMessage> {
        self.agent_chat.lock().map(|chat| chat.iter().cloned().collect()).unwrap_or_default()
    }

    pub fn bind_pending_agent_messages_for(&self, conversation_id: &str, session_id: &str) {
        if let Ok(mut chat) = self.agent_chat.lock() {
            for item in chat.iter_mut().rev() {
                if item.conversation_id != conversation_id {
                    continue;
                }
                if item.role != "user" || item.session_id.is_some() {
                    break;
                }
                item.session_id = Some(session_id.to_string());
            }
        }
    }

    pub fn new_logical_session(&self) -> String {
        let id = Uuid::new_v4().to_string();
        if let Ok(mut current) = self.logical_session_id.lock() {
            *current = id.clone();
        }
        id
    }

    pub fn select_logical_session(&self, id: String) -> bool {
        let exists = self.agent_history().iter().any(|message| message.conversation_id == id)
            || self.logical_session_id.lock().map(|current| *current == id).unwrap_or(false)
            || self.live_sessions.lock().map(|m| m.contains_key(&id)).unwrap_or(false)
            || self.target.current_for(&id).is_some();
        if exists {
            if let Ok(mut current) = self.logical_session_id.lock() {
                *current = id;
            }
        }
        exists
    }

    pub fn take_web_commands(&self) -> Vec<WebCommand> {
        self.web_commands
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn set_recording_status_for(&self, conversation_id: &str, active_dir: Option<String>) {
        if let Ok(mut map) = self.live_sessions.lock() {
            let g = map
                .entry(conversation_id.to_string())
                .or_insert_with(|| LiveSessionStatus {
                    state: "Idle".to_string(),
                    ..Default::default()
                });
            if let Some(ref dir) = active_dir {
                g.recording = true;
                g.recording_dir = Some(dir.clone());
                g.last_recording_dir = Some(dir.clone());
            } else {
                if let Some(prev) = g.recording_dir.take() {
                    g.last_recording_dir = Some(prev);
                }
                g.recording = false;
            }
            if conversation_id == self.current_conversation_id() {
                if let Ok(mut cur) = self.live.lock() {
                    *cur = g.clone();
                }
            }
        }
    }

    pub fn active_recording_dir(&self) -> Option<String> {
        let cur_id = self.current_conversation_id();
        if let Ok(map) = self.live_sessions.lock() {
            if let Some(dir) = map.get(&cur_id).and_then(|s| s.recording_dir.clone()) {
                return Some(dir);
            }
            for s in map.values() {
                if let Some(ref dir) = s.recording_dir {
                    return Some(dir.clone());
                }
            }
        }
        self.live.lock().ok().and_then(|g| g.recording_dir.clone())
    }

    pub fn recordings_base_dir(&self, override_dir: Option<&str>) -> PathBuf {
        if let Some(custom) = override_dir.map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(custom);
        }
        let store = self.store.lock().unwrap();
        if let Some(custom) = store
            .settings()
            .debug_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return PathBuf::from(custom);
        }
        store.data_dir().join("recordings")
    }

    pub fn request_web_stop(&self) {
        self.request_web_stop_for(Some(self.current_conversation_id()));
    }

    pub fn request_web_stop_for(&self, conversation_id: Option<String>) {
        if let Ok(mut q) = self.web_stop_requests.lock() {
            q.push_back(conversation_id);
        }
    }

    pub fn take_web_stop_requests(&self) -> Vec<Option<String>> {
        self.web_stop_requests
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn live_status_for(&self, conversation_id: &str) -> LiveSessionStatus {
        self.live_sessions
            .lock()
            .ok()
            .and_then(|map| map.get(conversation_id).cloned())
            .unwrap_or_else(|| LiveSessionStatus {
                state: "Idle".to_string(),
                ..Default::default()
            })
    }

    pub fn all_live_statuses(&self) -> HashMap<String, LiveSessionStatus> {
        self.live_sessions
            .lock()
            .map(|map| map.clone())
            .unwrap_or_default()
    }

    pub fn set_live_status_for(
        &self,
        conversation_id: &str,
        state: &str,
        acct: Option<String>,
        sid: Option<String>,
    ) {
        if let Ok(mut map) = self.live_sessions.lock() {
            let g = map
                .entry(conversation_id.to_string())
                .or_insert_with(|| LiveSessionStatus {
                    state: "Idle".to_string(),
                    ..Default::default()
                });
            g.state = state.to_string();
            if acct.is_some() {
                g.active_account = acct;
            }
            if sid.is_some() {
                g.session_id = sid;
            }
            if state == "Idle" || state == "Stopped" || state == "Done" || state == "Disconnected" {
                g.rtt_ms = 0.0;
            }
            if conversation_id == self.current_conversation_id() {
                if let Ok(mut cur) = self.live.lock() {
                    *cur = g.clone();
                }
            }
        }
    }

    pub fn update_live_metrics_for(
        &self,
        conversation_id: &str,
        rtt_ms: Option<f64>,
        action: Option<String>,
    ) {
        if let Ok(mut map) = self.live_sessions.lock() {
            let g = map
                .entry(conversation_id.to_string())
                .or_insert_with(|| LiveSessionStatus {
                    state: "Idle".to_string(),
                    ..Default::default()
                });
            if let Some(r) = rtt_ms {
                g.rtt_ms = r;
            }
            if let Some(a) = action {
                g.last_action = Some(a);
            }
            if conversation_id == self.current_conversation_id() {
                if let Ok(mut cur) = self.live.lock() {
                    *cur = g.clone();
                }
            }
        }
    }

    pub fn panel_url(&self) -> Option<String> {
        self.panel_url.lock().ok().and_then(|g| g.clone())
    }
}

pub fn opendive_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("OPENDIVE_HOME") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("OpenDive");
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join(".opendive");
    }
    PathBuf::from(".opendive")
}

impl AccountStore {
    pub fn load_or_init() -> Self {
        Self::load_from_dir(opendive_data_dir())
    }

    pub fn load_from_dir(data_dir: PathBuf) -> Self {
        let accounts_path = data_dir.join("accounts.json");
        let settings_path = data_dir.join("settings.json");

        let persisted: PersistedAccounts = fs::read_to_string(&accounts_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut settings: AppSettings = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        if settings.panel_bind.trim().is_empty() {
            settings.panel_bind = "0.0.0.0".to_string();
        }
        let mut generated_key = false;
        if settings.cpa_api_key.trim().is_empty() {
            if let Ok(env_key) = std::env::var("OPENDIVE_CPA_API_KEY") {
                let trimmed = env_key.trim();
                if !trimmed.is_empty() {
                    settings.cpa_api_key = trimmed.to_string();
                }
            }
            if settings.cpa_api_key.trim().is_empty() {
                settings.cpa_api_key = AppSettings::generate_cpa_api_key();
                generated_key = true;
            }
        }

        let store = Self {
            data_dir,
            accounts: persisted.accounts,
            rr_cursor: persisted.rr_cursor,
            settings,
        };
        if generated_key {
            let _ = store.save_settings();
        }
        store
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn settings(&self) -> AppSettings {
        self.settings.clone()
    }

    pub fn apply_runtime_overrides(
        &mut self,
        panel_bind: Option<String>,
        cpa_api_key: Option<String>,
        remote_cpa_url: Option<String>,
        remote_cpa_api_key: Option<String>,
    ) {
        if let Some(b) = panel_bind.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            self.settings.panel_bind = b;
        }
        if let Some(k) = cpa_api_key.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            self.settings.cpa_api_key = k;
        }
        if let Some(u) = remote_cpa_url.map(|s| s.trim().trim_end_matches('/').to_string()) {
            self.settings.remote_cpa_url = if u.is_empty() { None } else { Some(u) };
        }
        if let Some(rk) = remote_cpa_api_key.map(|s| s.trim().to_string()) {
            self.settings.remote_cpa_api_key = if rk.is_empty() { None } else { Some(rk) };
        }
    }

    pub fn regenerate_cpa_api_key(&mut self) -> Result<String, String> {
        let key = AppSettings::generate_cpa_api_key();
        self.settings.cpa_api_key = key.clone();
        self.save_settings()?;
        Ok(key)
    }

    pub fn update_settings(&mut self, mut next: AppSettings) -> Result<AppSettings, String> {
        next.fps = next.fps.clamp(1, 30);
        if !matches!(
            next.reasoning.as_str(),
            "low" | "medium" | "high" | "minimal"
        ) {
            next.reasoning = "low".to_string();
        }
        if !matches!(
            next.strategy.as_str(),
            "failover" | "round_robin" | "pinned"
        ) {
            next.strategy = "failover".to_string();
        }
        if next.model.trim().is_empty() {
            next.model = "sd-fast".to_string();
        }
        next.proxy_override = next
            .proxy_override
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        next.debug_dir = next
            .debug_dir
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if next.panel_port == 0 {
            next.panel_port = self.settings.panel_port;
        }
        next.panel_bind = next.panel_bind.trim().to_string();
        if next.panel_bind.is_empty() {
            next.panel_bind = "0.0.0.0".to_string();
        }
        next.cpa_api_key = next.cpa_api_key.trim().to_string();
        if next.cpa_api_key.is_empty() {
            next.cpa_api_key = self.settings.cpa_api_key.clone();
        }
        next.remote_cpa_url = next
            .remote_cpa_url
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        next.remote_cpa_api_key = next
            .remote_cpa_api_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if next.active_account_id.is_none() {
            next.active_account_id = self.settings.active_account_id.clone();
        }
        self.settings = next;
        self.save_settings()?;
        Ok(self.settings.clone())
    }

    fn save_accounts(&self) -> Result<(), String> {
        fs::create_dir_all(&self.data_dir).map_err(|e| {
            format!(
                "Failed creating data dir {}: {}",
                self.data_dir.display(),
                e
            )
        })?;
        let payload = PersistedAccounts {
            accounts: self.accounts.clone(),
            rr_cursor: self.rr_cursor,
        };
        let json_str = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("Serialize accounts failed: {}", e))?;
        fs::write(self.data_dir.join("accounts.json"), json_str)
            .map_err(|e| format!("Write accounts.json failed: {}", e))
    }

    fn save_settings(&self) -> Result<(), String> {
        fs::create_dir_all(&self.data_dir).map_err(|e| {
            format!(
                "Failed creating data dir {}: {}",
                self.data_dir.display(),
                e
            )
        })?;
        let json_str = serde_json::to_string_pretty(&self.settings)
            .map_err(|e| format!("Serialize settings failed: {}", e))?;
        fs::write(self.data_dir.join("settings.json"), json_str)
            .map_err(|e| format!("Write settings.json failed: {}", e))
    }

    /// On first launch with an empty pool, silently bootstrap from `~/.codex/auth.json` if present.
    pub fn bootstrap_default_codex_if_empty(&mut self) {
        if !self.accounts.is_empty() {
            return;
        }
        if let Ok(path) = codex_auth_path() {
            if let Ok(raw) = fs::read_to_string(&path) {
                let res = self.import_raw_text(&raw, "codex-auth");
                if res.imported > 0 {
                    logx::info(
                        "ACCT",
                        &format!(
                            "Auto-imported default Codex account from {}",
                            path.display()
                        ),
                    );
                }
            }
        }
    }

    pub fn list_public(&self) -> Vec<PublicAccountView> {
        let now = now_unix_secs();
        let active_id = self.effective_active_id();
        self.accounts
            .iter()
            .map(|a| a.to_public_view(active_id.as_deref() == Some(a.id.as_str()), now))
            .collect()
    }

    pub fn get_account(&self, id: &str) -> Option<StoredAccount> {
        self.accounts.iter().find(|a| a.id == id).cloned()
    }

    pub fn effective_active_id(&self) -> Option<String> {
        if let Some(ref id) = self.settings.active_account_id {
            if self.accounts.iter().any(|a| a.id == *id) {
                return Some(id.clone());
            }
        }
        self.accounts
            .iter()
            .find(|a| a.enabled)
            .or_else(|| self.accounts.first())
            .map(|a| a.id.clone())
    }

    pub fn set_active(&mut self, id: &str) -> Result<(), String> {
        if !self.accounts.iter().any(|a| a.id == id) {
            return Err("Account not found".to_string());
        }
        self.settings.active_account_id = Some(id.to_string());
        self.save_settings()
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let acct = self
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| "Account not found".to_string())?;
        acct.enabled = enabled;
        if enabled {
            acct.cooldown_until_unix = None;
        }
        self.save_accounts()
    }

    pub fn delete_account(&mut self, id: &str) -> Result<(), String> {
        let before = self.accounts.len();
        self.accounts.retain(|a| a.id != id);
        if self.accounts.len() == before {
            return Err("Account not found".to_string());
        }
        if self.settings.active_account_id.as_deref() == Some(id) {
            self.settings.active_account_id = self.accounts.first().map(|a| a.id.clone());
            let _ = self.save_settings();
        }
        self.save_accounts()
    }

    /// Returns candidate accounts ordered by the configured routing strategy (`failover`, `round_robin`, `pinned`).
    pub fn select_candidates(&mut self) -> Vec<StoredAccount> {
        let now = now_unix_secs();
        let enabled: Vec<StoredAccount> = self
            .accounts
            .iter()
            .filter(|a| a.enabled)
            .cloned()
            .collect();
        if enabled.is_empty() {
            return Vec::new();
        }

        let healthy: Vec<StoredAccount> = enabled
            .iter()
            .filter(|a| {
                !a.is_in_cooldown(now)
                    && a.quota
                        .as_ref()
                        .map(|q| q.allowed && !q.limit_reached)
                        .unwrap_or(true)
            })
            .cloned()
            .collect();

        let pool = if healthy.is_empty() { enabled } else { healthy };

        match self.settings.strategy.as_str() {
            "pinned" => {
                if let Some(ref aid) = self.settings.active_account_id {
                    if let Some(found) = self.accounts.iter().find(|a| a.id == *aid && a.enabled) {
                        return vec![found.clone()];
                    }
                }
                pool.into_iter().take(1).collect()
            }
            "round_robin" => {
                let n = pool.len();
                let start = self.rr_cursor % n;
                self.rr_cursor = (start + 1) % n;
                let _ = self.save_accounts();
                let mut ordered = Vec::with_capacity(n);
                for i in 0..n {
                    ordered.push(pool[(start + i) % n].clone());
                }
                ordered
            }
            _ => {
                // "failover": active account first, then remaining healthy accounts
                let mut ordered = Vec::with_capacity(pool.len());
                if let Some(ref aid) = self.settings.active_account_id {
                    if let Some(pos) = pool.iter().position(|a| a.id == *aid) {
                        ordered.push(pool[pos].clone());
                    }
                }
                for a in pool {
                    if !ordered.iter().any(|x| x.id == a.id) {
                        ordered.push(a);
                    }
                }
                ordered
            }
        }
    }

    pub fn mark_used(&mut self, id: &str) {
        let now = now_unix_secs();
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) {
            a.last_used_unix = Some(now);
            a.last_error = None;
            let _ = self.save_accounts();
        }
    }

    pub fn mark_rate_limited(&mut self, id: &str, msg: &str) {
        let now = now_unix_secs();
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) {
            a.cooldown_until_unix = Some(now + COOLDOWN_429_SECS);
            a.last_error = Some(msg.to_string());
            let _ = self.save_accounts();
        }
    }

    pub fn mark_error(&mut self, id: &str, msg: &str) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.id == id) {
            a.last_error = Some(msg.to_string());
            let _ = self.save_accounts();
        }
    }

    pub fn apply_refreshed_tokens(
        &mut self,
        id: &str,
        access_token: String,
        new_refresh_token: Option<String>,
        new_id_token: Option<String>,
    ) -> Result<StoredAccount, String> {
        let now = now_unix_secs();
        let acct = self
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| "Account not found".to_string())?;
        let at_claims = decode_jwt_claims(&access_token);
        let id_claims = new_id_token
            .as_deref()
            .map(decode_jwt_claims)
            .unwrap_or_default();

        acct.access_token = access_token;
        if let Some(rt) = new_refresh_token.filter(|s| !s.trim().is_empty()) {
            acct.refresh_token = Some(rt);
        }
        if let Some(idt) = new_id_token.filter(|s| !s.trim().is_empty()) {
            acct.id_token = Some(idt);
        }
        acct.exp_unix = at_claims.exp_unix.or(acct.exp_unix);
        acct.plan_type = at_claims
            .plan_type
            .or(id_claims.plan_type)
            .or_else(|| acct.plan_type.clone());
        acct.email = id_claims
            .email
            .or(at_claims.email)
            .or_else(|| acct.email.clone());
        acct.account_id = at_claims
            .account_id
            .or(id_claims.account_id)
            .or_else(|| acct.account_id.clone());
        acct.last_refresh_unix = Some(now);
        acct.cooldown_until_unix = None;
        acct.last_error = None;
        let cloned = acct.clone();
        self.save_accounts()?;
        Ok(cloned)
    }

    pub fn apply_quota(
        &mut self,
        id: &str,
        quota: AccountQuota,
        plan_type: Option<String>,
        email: Option<String>,
        account_id: Option<String>,
    ) -> Result<(), String> {
        let acct = self
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| "Account not found".to_string())?;
        if let Some(p) = plan_type.filter(|s| !s.trim().is_empty()) {
            acct.plan_type = Some(p);
        }
        if let Some(e) = email.filter(|s| !s.trim().is_empty()) {
            acct.email = Some(e);
        }
        if let Some(aid) = account_id.filter(|s| !s.trim().is_empty()) {
            acct.account_id = Some(aid);
        }
        acct.quota = Some(quota);
        acct.last_error = None;
        self.save_accounts()
    }

    pub fn import_raw_text(&mut self, raw: &str, source_hint: &str) -> ImportSummary {
        let (parsed, warnings, skipped) = parse_cpa_or_codex_text(raw, source_hint);
        let mut summary = ImportSummary {
            imported: 0,
            updated: 0,
            skipped,
            warnings,
        };
        for cand in parsed {
            if self.upsert_account(cand) {
                summary.updated += 1;
            } else {
                summary.imported += 1;
            }
        }
        if summary.imported > 0 || summary.updated > 0 {
            if self.settings.active_account_id.is_none() {
                self.settings.active_account_id = self.accounts.first().map(|a| a.id.clone());
                let _ = self.save_settings();
            }
            let _ = self.save_accounts();
        }
        summary
    }

    /// Scans `~/.codex/auth.json`, `~/.cli-proxy-api/*.json`, and an optional custom directory.
    pub fn scan_local_credentials(&mut self, custom_dir: Option<&str>) -> ImportSummary {
        let mut total = ImportSummary::default();
        let mut files: Vec<(PathBuf, String)> = Vec::new();

        if let Ok(codex_p) = codex_auth_path() {
            if codex_p.exists() {
                files.push((codex_p, "codex-auth".to_string()));
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let cpa_dir = PathBuf::from(&profile).join(".cli-proxy-api");
            collect_json_files(&cpa_dir, "cpa-dir", &mut files);
        }
        if let Some(dir) = custom_dir.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let p = PathBuf::from(dir);
            if p.is_file() {
                files.push((p, "custom-file".to_string()));
            } else if p.is_dir() {
                collect_json_files(&p, "custom-dir", &mut files);
            } else {
                total
                    .warnings
                    .push(format!("Path does not exist: {}", p.display()));
            }
        }

        for (path, src) in files {
            match fs::read_to_string(&path) {
                Ok(raw) => {
                    let hint = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| format!("{}:{}", src, n))
                        .unwrap_or(src);
                    let sub = self.import_raw_text(&raw, &hint);
                    total.imported += sub.imported;
                    total.updated += sub.updated;
                    total.skipped += sub.skipped;
                    for w in sub.warnings {
                        total.warnings.push(format!(
                            "{}: {}",
                            path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                            w
                        ));
                    }
                }
                Err(e) => {
                    total.skipped += 1;
                    total
                        .warnings
                        .push(format!("Failed reading {}: {}", path.display(), e));
                }
            }
        }
        total
    }

    /// Returns `true` if an existing account was updated, `false` if newly inserted.
    fn upsert_account(&mut self, mut incoming: StoredAccount) -> bool {
        let existing_idx = self.accounts.iter().position(|a| {
            match (&a.account_id, &incoming.account_id) {
                (Some(a1), Some(a2)) if !a1.is_empty() && !a2.is_empty() => {
                    return a1 == a2;
                }
                _ => {}
            }
            if let (Some(e1), Some(e2)) = (&a.email, &incoming.email) {
                if !e1.is_empty() && e1.eq_ignore_ascii_case(e2) {
                    return true;
                }
            }
            !a.access_token.is_empty() && a.access_token == incoming.access_token
        });

        if let Some(idx) = existing_idx {
            let ex = &mut self.accounts[idx];
            if !incoming.access_token.is_empty() {
                ex.access_token = incoming.access_token;
            }
            if incoming
                .refresh_token
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
            {
                ex.refresh_token = incoming.refresh_token;
            }
            if incoming
                .id_token
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
            {
                ex.id_token = incoming.id_token;
            }
            if incoming.email.is_some() {
                ex.email = incoming.email;
            }
            if incoming.account_id.is_some() {
                ex.account_id = incoming.account_id;
            }
            if incoming.plan_type.is_some() {
                ex.plan_type = incoming.plan_type;
            }
            if incoming.exp_unix.is_some() {
                ex.exp_unix = incoming.exp_unix;
            }
            if !incoming.label.is_empty() {
                ex.label = incoming.label;
            }
            ex.source = incoming.source;
            ex.cooldown_until_unix = None;
            ex.last_error = None;
            true
        } else {
            if incoming.id.is_empty() {
                incoming.id = format!("acc_{}", &Uuid::new_v4().simple().to_string()[..10]);
            }
            self.accounts.push(incoming);
            false
        }
    }
}

fn collect_json_files(dir: &Path, src: &str, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("json"))
                .unwrap_or(false)
        {
            out.push((p, src.to_string()));
        }
    }
}

/// Parses single JSON, JSON arrays, wrapper objects (`accounts`/`items`), or NDJSON into `StoredAccount`s.
pub fn parse_cpa_or_codex_text(
    raw: &str,
    source_hint: &str,
) -> (Vec<StoredAccount>, Vec<String>, usize) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (Vec::new(), vec!["Empty input".to_string()], 0);
    }

    let mut values: Vec<Value> = Vec::new();
    let mut warnings = Vec::new();
    let mut skipped = 0usize;

    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        expand_json_value(v, &mut values);
    } else {
        // Fallback: NDJSON (one JSON object per line)
        for (line_no, line) in trimmed.lines().enumerate() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(l) {
                Ok(v) => expand_json_value(v, &mut values),
                Err(e) => {
                    skipped += 1;
                    warnings.push(format!("Line {} invalid JSON: {}", line_no + 1, e));
                }
            }
        }
    }

    if values.is_empty() {
        if warnings.is_empty() {
            warnings.push("Invalid JSON payload".to_string());
        }
        return (Vec::new(), warnings, skipped.max(1));
    }

    let mut parsed = Vec::new();
    for val in values {
        match parse_single_credential(&val, source_hint) {
            Ok(acc) => parsed.push(acc),
            Err(reason) => {
                skipped += 1;
                warnings.push(reason);
            }
        }
    }

    (parsed, warnings, skipped)
}

fn expand_json_value(v: Value, out: &mut Vec<Value>) {
    match v {
        Value::Array(arr) => {
            for item in arr {
                expand_json_value(item, out);
            }
        }
        Value::Object(ref map) => {
            if let Some(Value::Array(arr)) = map.get("accounts").or_else(|| map.get("items")) {
                for item in arr {
                    out.push(item.clone());
                }
            } else {
                out.push(v);
            }
        }
        _ => {}
    }
}

fn parse_single_credential(v: &Value, source_hint: &str) -> Result<StoredAccount, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "Credential entry is not a JSON object".to_string())?;

    // Ignore non-Codex CPA credential files (e.g. claude / gemini / antigravity)
    if let Some(ty) = obj.get("type").and_then(|x| x.as_str()) {
        let low = ty.trim().to_ascii_lowercase();
        if !matches!(
            low.as_str(),
            "" | "codex" | "openai" | "chatgpt" | "skydive"
        ) {
            return Err(format!("Skipped non-Codex provider (type={})", ty));
        }
    }

    let tokens_obj = obj.get("tokens").and_then(|x| x.as_object());
    let agent_obj = obj.get("agent_identity").and_then(|x| x.as_object());

    let pick_str = |key: &str| -> Option<String> {
        tokens_obj
            .and_then(|m| m.get(key))
            .or_else(|| obj.get(key))
            .or_else(|| agent_obj.and_then(|m| m.get(key)))
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let access_token = pick_str("access_token").unwrap_or_default();
    let refresh_token = pick_str("refresh_token");
    let id_token = pick_str("id_token");

    if access_token.is_empty() && refresh_token.is_none() {
        if obj.get("session_token").is_some() {
            return Err(
                "Only session_token found without access_token/refresh_token; export Codex OAuth tokens first."
                    .to_string(),
            );
        }
        return Err("Missing access_token and refresh_token".to_string());
    }

    let at_claims = if !access_token.is_empty() {
        decode_jwt_claims(&access_token)
    } else {
        Default::default()
    };
    let id_claims = id_token
        .as_deref()
        .map(decode_jwt_claims)
        .unwrap_or_default();

    let email = pick_str("email").or(id_claims.email).or(at_claims.email);
    let account_id = pick_str("account_id")
        .or_else(|| pick_str("chatgpt_account_id"))
        .or(at_claims.account_id)
        .or(id_claims.account_id);
    let plan_type = pick_str("plan_type")
        .or(at_claims.plan_type)
        .or(id_claims.plan_type);
    let exp_unix = at_claims.exp_unix;

    let label = pick_str("label")
        .or_else(|| pick_str("name"))
        .or_else(|| email.clone())
        .or_else(|| {
            account_id
                .as_deref()
                .map(|a| format!("codex-{}", &a[..a.len().min(8)]))
        })
        .unwrap_or_else(|| source_hint.to_string());

    Ok(StoredAccount {
        id: format!("acc_{}", &Uuid::new_v4().simple().to_string()[..10]),
        label,
        email,
        account_id,
        plan_type,
        access_token,
        refresh_token,
        id_token,
        exp_unix,
        enabled: true,
        source: source_hint.to_string(),
        added_at_unix: now_unix_secs(),
        last_refresh_unix: None,
        last_used_unix: None,
        cooldown_until_unix: None,
        last_error: None,
        quota: None,
    })
}

pub fn mask_token(tok: &str) -> String {
    let chars: Vec<char> = tok.chars().collect();
    if chars.len() <= 12 {
        return "***".to_string();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{}…{}", head, tail)
}

/// Refreshes a Codex OAuth credential via `https://auth.openai.com/oauth/token` (handles token rotation).
pub async fn refresh_oauth_token(
    refresh_token: &str,
    proxy_override: Option<&str>,
) -> Result<(String, Option<String>, Option<String>), String> {
    let body = json!({
        "client_id": CODEX_OAUTH_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
    });

    let routes = signaling::build_route_plan(proxy_override);
    let mut last_err = String::new();

    for (label, px_url, conn_s, tot_s, h1_only) in routes {
        let client = match signaling::build_http_client(px_url.as_deref(), conn_s, tot_s, h1_only) {
            Ok(c) => c,
            Err(e) => {
                last_err = e;
                continue;
            }
        };

        match client
            .post(OPENAI_OAUTH_TOKEN_URL)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    let parsed: Value = serde_json::from_str(&txt)
                        .map_err(|e| format!("Invalid OAuth refresh JSON: {}", e))?;
                    let at = parsed
                        .get("access_token")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "OAuth response missing access_token".to_string())?
                        .to_string();
                    let rt = parsed
                        .get("refresh_token")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let idt = parsed
                        .get("id_token")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    logx::info("ACCT", &format!("OAuth token refreshed via {}", label));
                    return Ok((at, rt, idt));
                }
                let code = status.as_u16();
                let detail = signaling::extract_error_message(&txt);
                if matches!(code, 400 | 401 | 403) {
                    return Err(format!(
                        "OAuth refresh rejected (HTTP {}): {}",
                        code, detail
                    ));
                }
                last_err = format!("OAuth refresh HTTP {}: {}", code, detail);
            }
            Err(e) => {
                last_err = format!("OAuth refresh network error ({}): {}", label, e);
            }
        }
    }

    Err(last_err)
}

#[derive(Debug)]
pub struct UsageCheckResult {
    pub quota: AccountQuota,
    pub plan_type: Option<String>,
    pub email: Option<String>,
    pub account_id: Option<String>,
}

/// Checks live ChatGPT/Codex subscription quota via `GET https://chatgpt.com/backend-api/wham/usage`.
pub async fn check_wham_usage(
    auth: &CodexAuth,
    proxy_override: Option<&str>,
) -> Result<UsageCheckResult, (u16, String)> {
    let routes = signaling::build_route_plan(proxy_override);
    let mut last_err = (0u16, String::new());

    for (label, px_url, conn_s, tot_s, h1_only) in routes {
        let client = match signaling::build_http_client(px_url.as_deref(), conn_s, tot_s, h1_only) {
            Ok(c) => c,
            Err(e) => {
                last_err = (0, e);
                continue;
            }
        };

        let mut req = client
            .get(WHAM_USAGE_URL)
            .header("Authorization", format!("Bearer {}", auth.access_token))
            .header("Accept", "application/json")
            .header("User-Agent", "OpenDive/0.1 (Windows)");
        if let Some(ref acct) = auth.account_id {
            req = req.header("ChatGPT-Account-ID", acct);
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let code = status.as_u16();
                let txt = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    let v: Value = serde_json::from_str(&txt)
                        .map_err(|e| (code, format!("Invalid usage JSON: {}", e)))?;
                    let rl = v.get("rate_limit");
                    let allowed = rl
                        .and_then(|r| r.get("allowed"))
                        .and_then(|b| b.as_bool())
                        .unwrap_or(true);
                    let limit_reached = rl
                        .and_then(|r| r.get("limit_reached"))
                        .and_then(|b| b.as_bool())
                        .unwrap_or(false);
                    let primary = rl.and_then(|r| r.get("primary_window"));
                    let secondary = rl.and_then(|r| r.get("secondary_window"));

                    let quota = AccountQuota {
                        allowed,
                        limit_reached,
                        primary_used_percent: primary
                            .and_then(|w| w.get("used_percent"))
                            .and_then(|n| n.as_f64()),
                        primary_reset_after_secs: primary
                            .and_then(|w| w.get("reset_after_seconds"))
                            .and_then(|n| n.as_u64()),
                        secondary_used_percent: secondary
                            .and_then(|w| w.get("used_percent"))
                            .and_then(|n| n.as_f64()),
                        secondary_reset_after_secs: secondary
                            .and_then(|w| w.get("reset_after_seconds"))
                            .and_then(|n| n.as_u64()),
                        checked_at_unix: now_unix_secs(),
                    };

                    return Ok(UsageCheckResult {
                        quota,
                        plan_type: v
                            .get("plan_type")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string()),
                        email: v
                            .get("email")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string()),
                        account_id: v
                            .get("account_id")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string()),
                    });
                }
                let detail = signaling::extract_error_message(&txt);
                if matches!(code, 400 | 401 | 403 | 404 | 429) {
                    return Err((code, format!("HTTP {}: {}", code, detail)));
                }
                last_err = (code, format!("HTTP {}: {}", code, detail));
            }
            Err(e) => {
                last_err = (0, format!("Network error ({}): {}", label, e));
            }
        }
    }

    Err(last_err)
}

/// Trims `chat` per `conversation_id` so one long-running session with hundreds of action updates
/// never evicts other sessions or erases its own initial `user` message (sidebar title).
/// Retains up to `max_sessions` most-recently-active conversations and `max_per_session` messages each.
fn trim_agent_chat_per_session(
    chat: &mut VecDeque<AgentChatMessage>,
    max_per_session: usize,
    max_sessions: usize,
) {
    if chat.is_empty() {
        return;
    }
    let max_per = max_per_session.max(2);
    let max_sess = max_sessions.max(1);

    // 1. Determine the most recently active `max_sess` conversations by last message index.
    let mut last_seen: HashMap<String, usize> = HashMap::new();
    for (idx, msg) in chat.iter().enumerate() {
        last_seen.insert(msg.conversation_id.clone(), idx);
    }
    let allowed_sessions: std::collections::HashSet<String> = if last_seen.len() > max_sess {
        let mut pairs: Vec<(String, usize)> = last_seen.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1));
        pairs.into_iter().take(max_sess).map(|(k, _)| k).collect()
    } else {
        last_seen.into_keys().collect()
    };

    // 2. For each kept conversation, always keep its first `user` message (for title) plus its
    //    most recent messages up to `max_per`.
    let mut first_user_idx: HashMap<String, usize> = HashMap::new();
    let mut per_session_indices: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, msg) in chat.iter().enumerate() {
        if !allowed_sessions.contains(&msg.conversation_id) {
            continue;
        }
        if msg.role == "user" {
            first_user_idx
                .entry(msg.conversation_id.clone())
                .or_insert(idx);
        }
        per_session_indices
            .entry(msg.conversation_id.clone())
            .or_default()
            .push(idx);
    }

    let mut keep_flags = vec![false; chat.len()];
    for (cid, indices) in per_session_indices {
        if indices.len() <= max_per {
            for idx in indices {
                keep_flags[idx] = true;
            }
        } else {
            // Preserve the first `user` message (sidebar title + original goal), then prioritize
            // meaningful non-action messages (user instructions, Agent text summaries, system &
            // recording notices) over `执行：...` low-level action spam so long runs never forget context.
            let pinned = first_user_idx.get(&cid).copied();
            let mut remaining = max_per;
            if let Some(pidx) = pinned {
                keep_flags[pidx] = true;
                remaining = remaining.saturating_sub(1);
            }
            let mut important: Vec<usize> = Vec::new();
            let mut action_spam: Vec<usize> = Vec::new();
            for &idx in &indices {
                if Some(idx) == pinned {
                    continue;
                }
                let m = &chat[idx];
                let is_action_spam = m.role == "agent" && m.text.starts_with("执行：");
                if is_action_spam {
                    action_spam.push(idx);
                } else {
                    important.push(idx);
                }
            }
            // Reserve at least up to 1/3 of quota for the most recent action updates if needed,
            // while giving up to 2/3+ of quota (or all unused space) to real messages.
            let min_action_reserve = (remaining / 3).min(action_spam.len());
            let important_budget = remaining.saturating_sub(min_action_reserve);
            let mut kept_important = 0usize;
            for &idx in important.iter().rev().take(important_budget) {
                keep_flags[idx] = true;
                kept_important += 1;
            }
            let action_budget = remaining.saturating_sub(kept_important);
            for &idx in action_spam.iter().rev().take(action_budget) {
                keep_flags[idx] = true;
            }
        }
    }

    let mut i = 0usize;
    chat.retain(|_| {
        let k = keep_flags[i];
        i += 1;
        k
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cpa_flat_and_codex_nested_and_array() {
        let fake_jwt = "hdr.eyJleHAiOjQwMDAwMDAwMDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X3BsYW5fdHlwZSI6InBsdXMiLCJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0LTEyMyJ9LCJodHRwczovL2FwaS5vcGVuYWkuY29tL3Byb2ZpbGUiOnsiZW1haWwiOiJ0ZXN0QGV4YW1wbGUuY29tIn19.sig";

        // 1. CPA flat codex-*.json
        let cpa_flat = json!({
            "type": "codex",
            "email": "flat@example.com",
            "account_id": "acct-flat-1",
            "plan_type": "pro",
            "access_token": fake_jwt,
            "refresh_token": "rt_dummy_1"
        })
        .to_string();
        let (list1, warn1, skip1) = parse_cpa_or_codex_text(&cpa_flat, "cpa");
        assert_eq!(list1.len(), 1);
        assert_eq!(skip1, 0);
        assert!(warn1.is_empty());
        assert_eq!(list1[0].email.as_deref(), Some("flat@example.com"));
        assert_eq!(list1[0].plan_type.as_deref(), Some("pro"));
        assert_eq!(list1[0].refresh_token.as_deref(), Some("rt_dummy_1"));

        // 2. Official Codex CLI nested auth.json
        let codex_nested = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": fake_jwt,
                "refresh_token": "rt_dummy_2",
                "account_id": "acct-nested-2"
            }
        })
        .to_string();
        let (list2, _, _) = parse_cpa_or_codex_text(&codex_nested, "codex");
        assert_eq!(list2.len(), 1);
        assert_eq!(list2[0].account_id.as_deref(), Some("acct-nested-2"));
        assert_eq!(list2[0].email.as_deref(), Some("test@example.com"));
        assert_eq!(list2[0].plan_type.as_deref(), Some("plus"));

        // 3. Array mixing Codex + non-Codex CPA file (claude should be skipped)
        let mixed = json!([
            { "type": "claude", "access_token": "sk-ant-123" },
            { "type": "codex", "access_token": fake_jwt, "account_id": "acct-3" }
        ])
        .to_string();
        let (list3, warn3, skip3) = parse_cpa_or_codex_text(&mixed, "batch");
        assert_eq!(list3.len(), 1);
        assert_eq!(skip3, 1);
        assert_eq!(warn3.len(), 1);
    }

    #[test]
    fn test_mask_token_never_leaks_full_value() {
        let masked = mask_token("eyJhbGciOiJSUzI1NiJ9.payload.signature1234");
        assert!(masked.starts_with("eyJhbG"));
        assert!(masked.ends_with("1234"));
        assert!(masked.contains('…'));
        assert!(!masked.contains("payload"));
    }

    #[test]
    fn test_cpa_api_key_generated_once_and_persisted() {
        let dir = std::env::temp_dir().join(format!("opendive_cpa_key_test_{}", Uuid::new_v4().simple()));
        let store1 = AccountStore::load_from_dir(dir.clone());
        let key1 = store1.settings().cpa_api_key;
        assert!(key1.starts_with("odk_"));
        assert_eq!(store1.settings().panel_bind, "0.0.0.0");

        // Reloading from the same directory must keep the exact same API key.
        let store2 = AccountStore::load_from_dir(dir.clone());
        assert_eq!(store2.settings().cpa_api_key, key1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_trim_agent_chat_per_session_preserves_other_sessions_and_titles() {
        let mut chat = VecDeque::new();
        let mut next_id = 1u64;
        let mut push = |cid: &str, role: &str, text: &str| {
            chat.push_back(AgentChatMessage {
                id: next_id,
                role: role.to_string(),
                text: text.to_string(),
                session_id: None,
                conversation_id: cid.to_string(),
                timestamp_ms: next_id as u128 * 1000,
            });
            next_id += 1;
        };

        push("conv-hsr", "user", "帮我刷星穹铁道星琼");
        push("conv-hsr", "agent", "自动战斗进行中");
        push("conv-zzz", "user", "帮我推绝区零剧情");
        push("conv-zzz", "user", "中途纠偏：记得先领活动奖励再推主线");
        push("conv-zzz", "agent", "已领取活动奖励，正在推进主线");
        for i in 0..400 {
            push("conv-zzz", "agent", &format!("执行：click(100,{i})"));
        }

        trim_agent_chat_per_session(&mut chat, 50, 30);

        let hsr: Vec<_> = chat.iter().filter(|m| m.conversation_id == "conv-hsr").collect();
        let zzz: Vec<_> = chat.iter().filter(|m| m.conversation_id == "conv-zzz").collect();
        // HSR session must NOT be evicted by ZZZ's 400 action messages.
        assert_eq!(hsr.len(), 2);
        assert_eq!(hsr[0].text, "帮我刷星穹铁道星琼");
        // ZZZ is capped at 50 messages, preserves ALL real user instructions & Agent text summaries
        // ahead of `执行：...` spam, and still keeps the most recent action updates.
        assert_eq!(zzz.len(), 50);
        assert_eq!(zzz[0].role, "user");
        assert_eq!(zzz[0].text, "帮我推绝区零剧情");
        assert!(zzz.iter().any(|m| m.text.contains("中途纠偏")));
        assert!(zzz.iter().any(|m| m.text.contains("已领取活动奖励")));
        assert_eq!(zzz.last().unwrap().text, "执行：click(100,399)");
    }
}
