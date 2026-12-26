//! Frontend / Backend CPA Separation (Tailscale + API Key Relay).
//!
//! - **Backend (CPA Pool Server)**: listens on `0.0.0.0:<port>` by default, holds the multi-account
//!   Codex/CPA OAuth pool & refresh logic locally, and serves authenticated `/api/cpa/*` relay
//!   endpoints so plaintext tokens NEVER leave the backend host.
//! - **Frontend (Edge OpenDive)**: runs on the target desktop/edge machine (handles window binding,
//!   WGC capture, background hook input, vision/OCR, recordings, local session history, and direct
//!   WebRTC media to OpenAI), forwarding only lightweight signaling (`offer_sdp -> answer_sdp`) and
//!   Codex API requests (`models`, `responses`) to the configured remote CPA backend over Tailscale
//!   or LAN with `Authorization: Bearer <api_key>`.

use crate::core::accounts::{refresh_oauth_token, SharedAppState, StoredAccount};
use crate::core::auth::{self, CodexAuth};
use crate::core::logx;
use crate::net::signaling::{self, SignalingAnswer, SignalingError};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CODEX_MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models?client_version=0.177.4";
const CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCpaConfig {
    pub base_url: String,
    pub api_key: String,
}

impl RemoteCpaConfig {
    pub fn new(raw_url: &str, api_key: impl Into<String>) -> Self {
        let trimmed = raw_url.trim().trim_end_matches('/');
        let base_url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("http://{}", trimmed)
        };
        Self {
            base_url,
            api_key: api_key.into().trim().to_string(),
        }
    }

    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    pub fn display_host(&self) -> String {
        self.base_url
            .split("://")
            .nth(1)
            .unwrap_or(&self.base_url)
            .to_string()
    }
}

/// Constant-time string comparison to avoid leaking API key timing.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() || ab.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Build an HTTP client aimed at a Tailscale / LAN remote CPA backend.
/// Always bypasses local system HTTP proxies (`no_proxy`) so global proxies
/// (e.g. `127.0.0.1:7072`) never hijack Tailscale (`*.ts.net` / `100.64.0.0/10`) traffic.
fn build_remote_cpa_client(connect_secs: f32, total_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs_f32(connect_secs))
        .timeout(Duration::from_secs(total_secs))
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("Failed building remote CPA HTTP client: {}", e))
}

fn attach_api_key(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    let req = req.header("User-Agent", "OpenDive-Edge/0.1 (Windows)");
    if !api_key.is_empty() {
        req.header("Authorization", format!("Bearer {}", api_key))
            .header("X-API-Key", api_key)
    } else {
        req
    }
}

// ============================================================================
// Edge Frontend -> Remote CPA Backend Clients
// ============================================================================

/// Probe a remote CPA backend (`GET /api/cpa/status`) and return pool health + RTT.
pub async fn remote_cpa_status(remote: &RemoteCpaConfig) -> Result<Value, String> {
    let client = build_remote_cpa_client(5.0, 12)?;
    let url = remote.endpoint("/api/cpa/status");
    let t0 = Instant::now();
    let resp = attach_api_key(client.get(&url).header("Accept", "application/json"), &remote.api_key)
        .send()
        .await
        .map_err(|e| format!("无法连接远端 CPA 后端 {}: {}", remote.base_url, signaling::format_error_chain(&e)))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let rtt_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
    if !status.is_success() {
        let detail = signaling::extract_error_message(&body);
        return Err(format!(
            "远端 CPA 后端返回 HTTP {}: {}",
            status.as_u16(),
            if detail.is_empty() { "Unauthorized / Error".to_string() } else { detail }
        ));
    }
    let mut parsed: Value = serde_json::from_str(&body)
        .map_err(|e| format!("远端 CPA 状态响应格式错误: {}", e))?;
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("rtt_ms".to_string(), json!(rtt_ms));
        obj.insert("remote_url".to_string(), json!(remote.base_url));
    }
    Ok(parsed)
}

/// Ask the remote CPA backend to perform Skydive SDP offer/answer signaling using its account pool.
pub async fn remote_exchange_offer(
    remote: &RemoteCpaConfig,
    prompt: &str,
    offer_sdp: &str,
    model: &str,
    reasoning: &str,
) -> Result<(SignalingAnswer, String), SignalingError> {
    let client = build_remote_cpa_client(6.0, 35).map_err(SignalingError::Other)?;
    let url = remote.endpoint("/api/cpa/skydive/offer");
    let payload = json!({
        "prompt": prompt,
        "offer_sdp": offer_sdp,
        "model": model,
        "reasoning": reasoning,
    });
    let t0 = Instant::now();
    let resp = attach_api_key(
        client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&payload),
        &remote.api_key,
    )
    .send()
    .await
    .map_err(|e| {
        SignalingError::Other(format!(
            "Remote CPA signaling failed ({}): {}",
            remote.base_url,
            signaling::format_error_chain(&e)
        ))
    })?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if status.is_success() {
        let parsed: Value = serde_json::from_str(&body).map_err(|e| {
            SignalingError::Other(format!("Invalid remote CPA signaling JSON: {}", e))
        })?;
        let sdp = parsed
            .get("sdp")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                SignalingError::Other("Remote CPA response missing sdp".to_string())
            })?
            .to_string();
        let session_id = parsed
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let acct = parsed
            .get("account")
            .and_then(Value::as_str)
            .unwrap_or("remote-cpa");
        let label = format!("remote:{}", acct);
        logx::info(
            "CPA",
            &format!(
                "Remote Skydive offer succeeded via {} (account={}, {} ms)",
                remote.display_host(),
                acct,
                t0.elapsed().as_millis()
            ),
        );
        return Ok((SignalingAnswer { sdp, session_id }, label));
    }

    let code = status.as_u16();
    let detail = signaling::extract_error_message(&body);
    let msg = format!(
        "Remote CPA ({}) HTTP {}: {}",
        remote.display_host(),
        code,
        if detail.is_empty() { "Relay failed".to_string() } else { detail }
    );
    match code {
        401 => Err(SignalingError::AuthExpired(msg)),
        429 => Err(SignalingError::RateLimited(msg)),
        _ => Err(SignalingError::Other(msg)),
    }
}

/// Request Codex model list via remote CPA backend (`GET /api/cpa/codex/models`).
pub async fn remote_list_codex_models(remote: &RemoteCpaConfig) -> Result<Vec<String>, String> {
    let client = build_remote_cpa_client(6.0, 30)?;
    let url = remote.endpoint("/api/cpa/codex/models");
    let resp = attach_api_key(client.get(&url).header("Accept", "application/json"), &remote.api_key)
        .send()
        .await
        .map_err(|e| format!("Remote CPA models request failed: {}", signaling::format_error_chain(&e)))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "Remote CPA models returned HTTP {}: {}",
            status.as_u16(),
            signaling::extract_error_message(&body)
        ));
    }
    let parsed: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid remote models JSON: {}", e))?;
    let models = parsed
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "Remote CPA models response missing 'models'".to_string())?;
    Ok(models
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect())
}

/// Request streaming Codex Responses SSE via remote CPA backend (`POST /api/cpa/codex/responses`).
pub async fn remote_codex_responses_stream(
    remote: &RemoteCpaConfig,
    payload: &Value,
    timeout_secs: u64,
) -> Result<reqwest::Response, String> {
    let client = build_remote_cpa_client(6.0, timeout_secs)?;
    let url = remote.endpoint("/api/cpa/codex/responses");
    let resp = attach_api_key(
        client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .json(payload),
        &remote.api_key,
    )
    .send()
    .await
    .map_err(|e| {
        format!(
            "Remote CPA responses request failed ({}): {}",
            remote.display_host(),
            signaling::format_error_chain(&e)
        )
    })?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!(
            "Remote CPA responses returned HTTP {}: {}",
            status.as_u16(),
            signaling::extract_error_message(&body)
        ));
    }
    Ok(resp)
}

// ============================================================================
// Backend CPA Pool Server Handlers (Token NEVER leaves this machine)
// ============================================================================

/// Summarize local CPA pool health without ever exposing tokens.
pub fn server_cpa_status(state: &Arc<SharedAppState>) -> Value {
    let store = state.store.lock().unwrap();
    let settings = store.settings();
    let accounts = store.list_public();
    let total = accounts.len();
    let enabled = accounts.iter().filter(|a| a.enabled).count();
    let ready = accounts
        .iter()
        .filter(|a| a.enabled && matches!(a.status.as_str(), "ready" | "expiring"))
        .count();
    let cooldown = accounts.iter().filter(|a| a.status == "cooldown").count();
    let active_label = accounts
        .iter()
        .find(|a| a.is_active)
        .map(|a| a.label.clone());
    json!({
        "ok": true,
        "role": "cpa_backend",
        "strategy": settings.strategy,
        "auto_refresh": settings.auto_refresh,
        "total_accounts": total,
        "enabled_accounts": enabled,
        "ready_accounts": ready,
        "cooldown_accounts": cooldown,
        "active_account": active_label,
    })
}

/// Select local candidates (or `~/.codex/auth.json` fallback) and run Skydive SDP offer exchange
/// with proactive/reactive OAuth refresh and 429 cooldown failover.
pub async fn server_exchange_offer_with_pool(
    state: &Arc<SharedAppState>,
    prompt: &str,
    offer_sdp: &str,
    model: &str,
    reasoning: &str,
) -> Result<(SignalingAnswer, String), (u16, String)> {
    let (candidates, auto_refresh, proxy_override): (Vec<StoredAccount>, bool, Option<String>) = {
        let mut store = state.store.lock().unwrap();
        let st = store.settings();
        (store.select_candidates(), st.auto_refresh, st.proxy_override)
    };

    if candidates.is_empty() {
        let fb = auth::load_codex_auth().map_err(|e| (503u16, format!("Backend CPA pool empty: {}", e)))?;
        let ans = signaling::exchange_offer(
            &fb,
            prompt,
            offer_sdp,
            model,
            reasoning,
            proxy_override.as_deref(),
        )
        .await
        .map_err(signaling_err_to_http)?;
        let label = fb
            .email
            .clone()
            .or(fb.plan_type.clone())
            .unwrap_or_else(|| "codex-auth".to_string());
        return Ok((ans, label));
    }

    let mut last_err = (503u16, "No enabled CPA accounts available".to_string());
    for mut acct in candidates {
        let label = acct.display_name();
        let now = auth::now_unix_secs();

        if auto_refresh && (acct.access_token.is_empty() || acct.is_expired(now)) {
            if let Some(ref rt) = acct.refresh_token.clone() {
                match refresh_oauth_token(rt, proxy_override.as_deref()).await {
                    Ok((new_at, new_rt, new_id)) => {
                        if let Ok(mut store) = state.store.lock() {
                            if let Ok(updated) =
                                store.apply_refreshed_tokens(&acct.id, new_at, new_rt, new_id)
                            {
                                acct = updated;
                            }
                        }
                    }
                    Err(re) => {
                        logx::warn("CPA", &format!("Relay pre-refresh failed for {}: {}", label, re));
                        if let Ok(mut store) = state.store.lock() {
                            store.mark_error(&acct.id, &re);
                        }
                    }
                }
            }
        }

        if acct.access_token.is_empty() {
            last_err = (503, format!("Account {} has no usable access_token", label));
            continue;
        }

        match signaling::exchange_offer(
            &acct.to_codex_auth(),
            prompt,
            offer_sdp,
            model,
            reasoning,
            proxy_override.as_deref(),
        )
        .await
        {
            Ok(ans) => {
                if let Ok(mut store) = state.store.lock() {
                    store.mark_used(&acct.id);
                }
                logx::info("CPA", &format!("Relayed Skydive offer using account {}", label));
                return Ok((ans, label));
            }
            Err(SignalingError::AuthExpired(msg)) => {
                logx::warn("CPA", &format!("Relay account {} returned 401: {}", label, msg));
                if auto_refresh {
                    if let Some(ref rt) = acct.refresh_token.clone() {
                        if let Ok((new_at, new_rt, new_id)) =
                            refresh_oauth_token(rt, proxy_override.as_deref()).await
                        {
                            if let Ok(mut store) = state.store.lock() {
                                if let Ok(updated) =
                                    store.apply_refreshed_tokens(&acct.id, new_at, new_rt, new_id)
                                {
                                    acct = updated;
                                }
                            }
                            if let Ok(ans2) = signaling::exchange_offer(
                                &acct.to_codex_auth(),
                                prompt,
                                offer_sdp,
                                model,
                                reasoning,
                                proxy_override.as_deref(),
                            )
                            .await
                            {
                                if let Ok(mut store) = state.store.lock() {
                                    store.mark_used(&acct.id);
                                }
                                return Ok((ans2, label));
                            }
                        }
                    }
                }
                if let Ok(mut store) = state.store.lock() {
                    store.mark_error(&acct.id, &msg);
                }
                last_err = (401, msg);
            }
            Err(SignalingError::RateLimited(msg)) => {
                logx::warn("CPA", &format!("Relay account {} hit 429; failing over", label));
                if let Ok(mut store) = state.store.lock() {
                    store.mark_rate_limited(&acct.id, &msg);
                }
                last_err = (429, msg);
            }
            Err(SignalingError::Other(msg)) => {
                if let Ok(mut store) = state.store.lock() {
                    store.mark_error(&acct.id, &msg);
                }
                return Err((502, msg));
            }
        }
    }

    Err(last_err)
}

fn signaling_err_to_http(e: SignalingError) -> (u16, String) {
    match e {
        SignalingError::AuthExpired(m) => (401, m),
        SignalingError::RateLimited(m) => (429, m),
        SignalingError::Other(m) => (502, m),
    }
}

/// Helper: pick candidate accounts from the local pool (with `~/.codex/auth.json` fallback)
/// and execute a Codex backend-api HTTP call with automatic OAuth refresh & 429 failover.
async fn pool_send_codex_request<F>(
    state: &Arc<SharedAppState>,
    timeout_secs: u64,
    build_req: F,
) -> Result<(reqwest::Response, String), (u16, String)>
where
    F: Fn(&reqwest::Client, &CodexAuth) -> reqwest::RequestBuilder,
{
    let (candidates, auto_refresh, proxy_override): (Vec<StoredAccount>, bool, Option<String>) = {
        let mut store = state.store.lock().unwrap();
        let st = store.settings();
        (store.select_candidates(), st.auto_refresh, st.proxy_override)
    };

    let routes = signaling::build_route_plan(proxy_override.as_deref());
    let px_url = routes.first().and_then(|r| r.1.clone());
    let client = signaling::build_http_client(px_url.as_deref(), 8.0, timeout_secs, false)
        .map_err(|e| (500u16, format!("API client error: {}", e)))?;

    if candidates.is_empty() {
        let fb = auth::load_codex_auth().map_err(|e| (503u16, format!("账号池没有可用账号: {}", e)))?;
        let resp = build_req(&client, &fb)
            .send()
            .await
            .map_err(|e| (502u16, format!("Codex API request failed: {}", signaling::format_error_chain(&e))))?;
        let status = resp.status();
        if status.is_success() {
            return Ok((resp, fb.email.unwrap_or_else(|| "codex-auth".to_string())));
        }
        let body = resp.text().await.unwrap_or_default();
        return Err((status.as_u16(), format!("HTTP {}: {}", status.as_u16(), signaling::extract_error_message(&body))));
    }

    let mut last_err = (503u16, "账号池没有可用账号".to_string());
    for mut acct in candidates {
        let label = acct.display_name();
        let now = auth::now_unix_secs();

        if auto_refresh && (acct.access_token.is_empty() || acct.is_expired(now)) {
            if let Some(ref rt) = acct.refresh_token.clone() {
                if let Ok((new_at, new_rt, new_id)) =
                    refresh_oauth_token(rt, proxy_override.as_deref()).await
                {
                    if let Ok(mut store) = state.store.lock() {
                        if let Ok(updated) =
                            store.apply_refreshed_tokens(&acct.id, new_at, new_rt, new_id)
                        {
                            acct = updated;
                        }
                    }
                }
            }
        }

        if acct.access_token.is_empty() {
            last_err = (503, format!("Account {} has empty access_token", label));
            continue;
        }

        match build_req(&client, &acct.to_codex_auth()).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    if let Ok(mut store) = state.store.lock() {
                        store.mark_used(&acct.id);
                    }
                    return Ok((resp, label));
                }
                let code = status.as_u16();
                let body = resp.text().await.unwrap_or_default();
                let detail = signaling::extract_error_message(&body);
                if code == 401 && auto_refresh {
                    if let Some(ref rt) = acct.refresh_token.clone() {
                        if let Ok((new_at, new_rt, new_id)) =
                            refresh_oauth_token(rt, proxy_override.as_deref()).await
                        {
                            if let Ok(mut store) = state.store.lock() {
                                if let Ok(updated) =
                                    store.apply_refreshed_tokens(&acct.id, new_at, new_rt, new_id)
                                {
                                    acct = updated;
                                }
                            }
                            if let Ok(resp2) = build_req(&client, &acct.to_codex_auth()).send().await {
                                if resp2.status().is_success() {
                                    if let Ok(mut store) = state.store.lock() {
                                        store.mark_used(&acct.id);
                                    }
                                    return Ok((resp2, label));
                                }
                            }
                        }
                    }
                    if let Ok(mut store) = state.store.lock() {
                        store.mark_error(&acct.id, &format!("HTTP 401: {}", detail));
                    }
                    last_err = (401, format!("HTTP 401: {}", detail));
                    continue;
                }
                if code == 429 {
                    if let Ok(mut store) = state.store.lock() {
                        store.mark_rate_limited(&acct.id, &format!("HTTP 429: {}", detail));
                    }
                    last_err = (429, format!("HTTP 429: {}", detail));
                    continue;
                }
                return Err((code, format!("HTTP {}: {}", code, detail)));
            }
            Err(e) => {
                last_err = (502, format!("Codex API network error: {}", signaling::format_error_chain(&e)));
            }
        }
    }

    Err(last_err)
}

/// Fetch Codex models using the local backend account pool.
pub async fn server_list_codex_models_with_pool(
    state: &Arc<SharedAppState>,
) -> Result<Vec<String>, (u16, String)> {
    let (resp, _label) = pool_send_codex_request(state, 30, |client, auth| {
        let mut r = client
            .get(CODEX_MODELS_URL)
            .header("Authorization", format!("Bearer {}", auth.access_token))
            .header("User-Agent", "OpenDive/0.1 (Windows)")
            .header("Accept", "application/json");
        if let Some(ref acct_id) = auth.account_id {
            r = r.header("ChatGPT-Account-ID", acct_id);
        }
        r
    })
    .await?;

    let body = resp.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&body)
        .map_err(|e| (502u16, format!("Invalid model list response: {}", e)))?;
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| (502u16, "Codex model list is missing models".to_string()))?;
    Ok(models
        .iter()
        .filter_map(|m| m.get("slug").and_then(Value::as_str).map(str::to_string))
        .collect())
}

/// Forward a streaming Codex Responses request using the local backend account pool.
pub async fn server_codex_responses_with_pool(
    state: &Arc<SharedAppState>,
    payload: &Value,
    timeout_secs: u64,
) -> Result<(reqwest::Response, String), (u16, String)> {
    pool_send_codex_request(state, timeout_secs, |client, auth| {
        let mut r = client
            .post(CODEX_RESPONSES_URL)
            .header("Authorization", format!("Bearer {}", auth.access_token))
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .header("User-Agent", "OpenDive/0.1 (Windows)")
            .json(payload);
        if let Some(ref acct_id) = auth.account_id {
            r = r.header("ChatGPT-Account-ID", acct_id);
        }
        r
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_config_normalizes_url() {
        let cfg = RemoteCpaConfig::new(" https://3090.tailnet.ts.net/ ", " odk_abc123 ");
        assert_eq!(cfg.base_url, "https://3090.tailnet.ts.net");
        assert_eq!(cfg.api_key, "odk_abc123");
        assert_eq!(
            cfg.endpoint("/api/cpa/status"),
            "https://3090.tailnet.ts.net/api/cpa/status"
        );

        let bare = RemoteCpaConfig::new("100.64.0.10:17891/", "odk_1");
        assert_eq!(bare.base_url, "http://100.64.0.10:17891");
    }

    #[test]
    fn constant_time_eq_checks_exact_non_empty() {
        assert!(constant_time_eq("odk_1234", "odk_1234"));
        assert!(!constant_time_eq("odk_1234", "odk_1235"));
        assert!(!constant_time_eq("odk_1234", "odk_123"));
        assert!(!constant_time_eq("", ""));
    }
}
