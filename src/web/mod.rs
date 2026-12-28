//! Zero-dependency embedded local HTTP/1.1 Management Panel server (`127.0.0.1`).
//! Provides CPA-style credential import, multi-account pool management, live quota checks,
//! OAuth refresh, runtime settings, and redacted log inspection.

mod ws;

use crate::core::accounts::{check_wham_usage, refresh_oauth_token, AppSettings, SharedAppState};
use crate::core::cpa_relay::{self, RemoteCpaConfig};
use crate::core::logx;
use crate::core::target::{self, TargetBindMode};
use crate::core::vision::{self, Point, Roi};
use crate::media::capture::encode_bgr24_png_bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PANEL_HTML: &str = include_str!("panel.html");
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub async fn start_panel_server(
    state: Arc<SharedAppState>,
    bind_addr: &str,
    preferred_port: u16,
) -> Result<String, String> {
    let bind_host = if bind_addr.trim().is_empty() {
        "0.0.0.0"
    } else {
        bind_addr.trim()
    };
    let listener = match TcpListener::bind((bind_host, preferred_port)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind((bind_host, 0))
            .await
            .map_err(|e| format!("Failed binding management/CPA server on {}: {}", bind_host, e))?,
    };
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading listener address: {}", e))?
        .port();
    let local_url = format!("http://127.0.0.1:{}", port);
    if let Ok(mut g) = state.panel_url.lock() {
        *g = Some(local_url.clone());
    }
    logx::info(
        "WEB",
        &format!(
            "Management & CPA server listening at http://{}:{} (local {})",
            bind_host, port, local_url
        ),
    );

    let state_loop = state.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _addr)) => {
                    let st = state_loop.clone();
                    tokio::spawn(async move {
                        let _ = handle_connection(stream, st).await;
                    });
                }
                Err(e) => {
                    logx::warn("WEB", &format!("Accept error: {}", e));
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    });

    Ok(local_url)
}

pub fn open_in_browser(url: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

struct HttpRequest {
    method: String,
    path: String,
    query: String,
    host: Option<String>,
    origin: Option<String>,
    authorization: Option<String>,
    x_api_key: Option<String>,
    range: Option<String>,
    upgrade: Option<String>,
    sec_websocket_key: Option<String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, ()> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;

    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err(());
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.lines();
    let req_line = lines.next().ok_or(())?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or(())?.to_string();
    let raw_target = parts.next().ok_or(())?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };

    let mut content_len = 0usize;
    let mut host = None;
    let mut origin = None;
    let mut authorization = None;
    let mut x_api_key = None;
    let mut range = None;
    let mut upgrade = None;
    let mut sec_websocket_key = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "content-length" => content_len = val.parse::<usize>().unwrap_or(0),
                "host" => host = Some(val.to_string()),
                "origin" => origin = Some(val.to_string()),
                "authorization" => authorization = Some(val.to_string()),
                "x-api-key" => x_api_key = Some(val.to_string()),
                "range" => range = Some(val.to_string()),
                "upgrade" => upgrade = Some(val.to_string()),
                "sec-websocket-key" => sec_websocket_key = Some(val.to_string()),
                _ => {}
            }
        }
    }
    if content_len > MAX_BODY_BYTES {
        return Err(());
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_len);
    if buf.len() > body_start {
        body.extend_from_slice(&buf[body_start..]);
    }
    while body.len() < content_len {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            break;
        }
        let need = (content_len - body.len()).min(n);
        body.extend_from_slice(&chunk[..need]);
    }
    body.truncate(content_len);

    Ok(HttpRequest {
        method,
        path,
        query,
        host,
        origin,
        authorization,
        x_api_key,
        range,
        upgrade,
        sec_websocket_key,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn split_host_and_port(host: &str) -> Option<&str> {
    if let Some(rest) = host.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        if after.is_empty() {
            return Some(ip);
        }
        let port = after.strip_prefix(':')?;
        return port.parse::<u16>().ok().map(|_| ip);
    }
    match host.split_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => Some(name),
        Some(_) => None,
        None => Some(host),
    }
}

fn is_tailscale_ip(name: &str) -> bool {
    match name.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let o = v4.octets();
            // Tailscale CGNAT range: 100.64.0.0/10 (100.64.0.0 - 100.127.255.255)
            o[0] == 100 && (64..=127).contains(&o[1])
        }
        Ok(IpAddr::V6(v6)) => {
            let s = v6.segments();
            // Tailscale IPv6 ULA prefix: fd7a:115c:a1e0::/48
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
        Err(_) => false,
    }
}

fn is_loopback_host(name: &str) -> bool {
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match name.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

fn origin_matches_host(host: &str, origin: Option<&str>, allow_http: bool, allow_https: bool) -> bool {
    match origin {
        None => true,
        Some(value) => {
            (allow_http && value.eq_ignore_ascii_case(&format!("http://{host}")))
                || (allow_https && value.eq_ignore_ascii_case(&format!("https://{host}")))
        }
    }
}

fn allowed_panel_request(host: Option<&str>, origin: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let Some(name) = split_host_and_port(host) else {
        return false;
    };
    if is_loopback_host(name) {
        return origin_matches_host(host, origin, true, false);
    }
    let is_ts_dns = name.to_ascii_lowercase().ends_with(".ts.net")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if is_ts_dns || is_tailscale_ip(name) {
        return origin_matches_host(host, origin, true, true);
    }
    false
}

fn extract_api_key(req: &HttpRequest) -> Option<&str> {
    if let Some(ref auth) = req.authorization {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let k = rest.trim();
            if !k.is_empty() {
                return Some(k);
            }
        }
    }
    req.x_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_valid_cpa_api_key(req: &HttpRequest, state: &SharedAppState) -> bool {
    let Some(provided) = extract_api_key(req) else {
        return false;
    };
    let expected = state
        .store
        .lock()
        .map(|s| s.settings().cpa_api_key)
        .unwrap_or_default();
    cpa_relay::constant_time_eq(provided, expected.trim())
}

fn is_cpa_relay_endpoint(path: &str) -> bool {
    matches!(
        path,
        "/api/cpa/status"
            | "/api/cpa/skydive/offer"
            | "/api/cpa/codex/models"
            | "/api/cpa/codex/responses"
    )
}

#[cfg(test)]
mod origin_tests {
    use super::allowed_panel_request;

    #[test]
    fn panel_origin_must_match_host() {
        let valid = |host, origin| allowed_panel_request(Some(host), Some(origin));
        assert!(valid("localhost:17891", "http://localhost:17891"));
        assert!(valid("127.0.0.1:17891", "http://127.0.0.1:17891"));
        assert!(valid("pc.example.ts.net", "https://pc.example.ts.net"));
        assert!(valid("pc.example.ts.net:17891", "http://pc.example.ts.net:17891"));
        assert!(valid("100.64.0.10:17891", "http://100.64.0.10:17891"));
        assert!(valid("100.127.255.1:17891", "https://100.127.255.1:17891"));
        assert!(allowed_panel_request(Some("100.88.12.3:17891"), None));
        assert!(!valid("pc.example.ts.net", "https://other.example.ts.net"));
        assert!(!valid("127.0.0.1:17891", "https://pc.example.ts.net"));
        assert!(!valid("localhost:17891", "http://localhost:3000"));
        assert!(!allowed_panel_request(Some("example.com"), None));
        assert!(!allowed_panel_request(Some("100.63.0.1:17891"), None));
        assert!(!allowed_panel_request(Some("100.128.0.1:17891"), None));
    }
}

async fn write_response_with_headers(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
) {
    let mut header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    for (k, v) in extra_headers {
        header.push_str(k);
        header.push_str(": ");
        header.push_str(v);
        header.push_str("\r\n");
    }
    header.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    write_response_with_headers(stream, status, reason, content_type, &[], body).await;
}

async fn write_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        &bytes,
    )
    .await;
}

#[derive(Deserialize)]
struct ImportFileEntry {
    name: String,
    content: String,
}

#[derive(Deserialize)]
struct ImportPayload {
    raw: Option<String>,
    source: Option<String>,
    files: Option<Vec<ImportFileEntry>>,
}

#[derive(Deserialize)]
struct ScanPayload {
    custom_dir: Option<String>,
}

#[derive(Deserialize)]
struct TogglePayload {
    enabled: bool,
}

#[derive(Deserialize)]
struct AgentMessagePayload {
    text: String,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    record: bool,
    #[serde(default)]
    auto_continue: Option<bool>,
}

#[derive(Deserialize, Default)]
struct AgentStopPayload {
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize, Default)]
struct AgentResetPayload {
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    record: bool,
    #[serde(default)]
    auto_continue: Option<bool>,
}

#[derive(Deserialize)]
struct AgentSessionPayload {
    conversation_id: String,
}

#[derive(Deserialize)]
struct ExtractSkillPayload {
    #[serde(default = "default_skill_model")]
    model: String,
}

fn default_skill_model() -> String {
    "gpt-6.3-astra".to_string()
}

#[derive(Deserialize)]
struct CpaOfferPayload {
    #[serde(default)]
    prompt: String,
    offer_sdp: String,
    #[serde(default = "default_cpa_model")]
    model: String,
    #[serde(default = "default_cpa_reasoning")]
    reasoning: String,
}

fn default_cpa_model() -> String {
    "sd-fast".to_string()
}

fn default_cpa_reasoning() -> String {
    "low".to_string()
}

#[derive(Deserialize, Default)]
struct TestRemoteCpaPayload {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
}

async fn handle_connection(mut stream: TcpStream, state: Arc<SharedAppState>) -> Result<(), ()> {
    let req = read_http_request(&mut stream).await?;

    if is_cpa_relay_endpoint(&req.path) {
        // CPA relay endpoints accept any host (Tailscale / LAN) when authenticated by API key,
        // while still blocking cross-site browser origins.
        if let Some(host) = req.host.as_deref() {
            if !origin_matches_host(host, req.origin.as_deref(), true, true) {
                write_json(&mut stream, 403, &json!({ "error": "Forbidden cross-origin request" }))
                    .await;
                return Ok(());
            }
        }
        if !has_valid_cpa_api_key(&req, &state) {
            write_json(
                &mut stream,
                401,
                &json!({ "error": "Invalid or missing CPA API key (Authorization: Bearer <key>)" }),
            )
            .await;
            return Ok(());
        }
    } else {
        let key_bypass = req.origin.is_none() && has_valid_cpa_api_key(&req, &state);
        if !key_bypass && !allowed_panel_request(req.host.as_deref(), req.origin.as_deref()) {
            write_json(
                &mut stream,
                403,
                &json!({ "error": "Forbidden host/origin" }),
            )
            .await;
            return Ok(());
        }
    }

    if req.method == "GET" && req.path == "/ws" {
        let is_ws = req
            .upgrade
            .as_deref()
            .map(|u| u.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);
        if is_ws {
            if let Some(ref key) = req.sec_websocket_key {
                return ws::handle_websocket(stream, state, key).await;
            }
        }
        write_json(
            &mut stream,
            400,
            &json!({ "error": "Expected WebSocket Upgrade headers (Upgrade: websocket, Sec-WebSocket-Key)" }),
        )
        .await;
        return Ok(());
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/management.html") | ("GET", "/index.html") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                PANEL_HTML.as_bytes(),
            )
            .await;
        }
        ("POST", "/api/agent/message") => match serde_json::from_slice::<AgentMessagePayload>(&req.body) {
            Ok(p) if !p.text.trim().is_empty() && p.text.chars().count() <= 4000 => {
                let (conversation_id, attached_skills, prompt_chars) = state
                    .enqueue_web_command_with_skills(
                        p.conversation_id,
                        p.text.trim().to_string(),
                        &p.skills,
                        p.record,
                        p.auto_continue,
                    );
                write_json(
                    &mut stream,
                    202,
                    &json!({
                        "queued": true,
                        "conversation_id": conversation_id,
                        "record": p.record,
                        "auto_continue": p.auto_continue,
                        "attached_skills": attached_skills,
                        "prompt_chars": prompt_chars,
                    }),
                )
                .await;
            }
            Ok(_) => write_json(&mut stream, 400, &json!({ "error": "Message must contain 1 to 4000 characters" })).await,
            Err(e) => write_json(&mut stream, 400, &json!({ "error": format!("Invalid message: {}", e) })).await,
        },
        ("GET", "/api/vision/frame") => {
            let q = parse_query(&req.query);
            let fmt = q
                .get("format")
                .map(|f| f.to_ascii_lowercase())
                .unwrap_or_else(|| "png".to_string());
            let params = query_to_vision_params(&q);
            if fmt == "json" || fmt == "base64" {
                match exec_vision_frame(&state, &params).await {
                    Ok(v) => write_json(&mut stream, 200, &v).await,
                    Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
                }
            } else {
                let want_bmp = fmt == "bmp";
                match exec_vision_frame_binary(&state, &params, want_bmp).await {
                    Ok((bytes, content_type, meta_headers)) => {
                        write_response_with_headers(
                            &mut stream,
                            200,
                            "OK",
                            content_type,
                            &meta_headers,
                            &bytes,
                        )
                        .await;
                    }
                    Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
                }
            }
        }
        ("POST", "/api/vision/frame") => {
            let params: Value = if req.body.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}))
            };
            match exec_vision_frame(&state, &params).await {
                Ok(v) => write_json(&mut stream, 200, &v).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            }
        }
        ("GET", "/api/vision/pixel") => {
            let q = parse_query(&req.query);
            let params = query_to_vision_params(&q);
            match exec_vision_pixel(&state, &params).await {
                Ok(v) => write_json(&mut stream, 200, &v).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            }
        }
        ("POST", "/api/vision/pixel") => {
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(params) => match exec_vision_pixel(&state, &params).await {
                    Ok(v) => write_json(&mut stream, 200, &v).await,
                    Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
                },
                Err(e) => write_json(&mut stream, 400, &json!({ "error": format!("Invalid JSON: {}", e) })).await,
            }
        }
        ("POST", "/api/vision/find_color") => {
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(params) => match exec_vision_find_color(&state, &params).await {
                    Ok(v) => write_json(&mut stream, 200, &v).await,
                    Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
                },
                Err(e) => write_json(&mut stream, 400, &json!({ "error": format!("Invalid JSON: {}", e) })).await,
            }
        }
        ("POST", "/api/vision/ocr") => {
            let params: Value = if req.body.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json(&mut stream, 400, &json!({ "error": format!("Invalid JSON: {}", e) })).await;
                        return Ok(());
                    }
                }
            };
            match exec_vision_ocr(&state, &params).await {
                Ok(v) => write_json(&mut stream, 200, &v).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            }
        }
        ("POST", "/api/input/exec") => {
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(params) => match exec_input_commands(&state, &params).await {
                    Ok(v) => write_json(&mut stream, 200, &v).await,
                    Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
                },
                Err(e) => write_json(&mut stream, 400, &json!({ "error": format!("Invalid JSON: {}", e) })).await,
            }
        }
        ("POST", "/api/input/release") => {
            let params: Value = if req.body.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}))
            };
            match exec_input_release(&state, &params).await {
                Ok(v) => write_json(&mut stream, 200, &v).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            }
        }
        ("GET", "/api/input/state") => {
            let q = parse_query(&req.query);
            let params = query_to_vision_params(&q);
            match exec_input_state(&state, &params).await {
                Ok(v) => write_json(&mut stream, 200, &v).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            }
        }
        ("GET", "/api/windows") => match exec_windows_list().await {
            Ok(v) => write_json(&mut stream, 200, &v).await,
            Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
        },
        ("GET", "/api/target/status") => {
            let q = parse_query(&req.query);
            let cid = q.get("conversation_id").map(String::as_str);
            let v = exec_target_status(&state, cid);
            write_json(&mut stream, 200, &v).await;
        }
        ("GET", "/api/target/all") => {
            let v = state.target.all_statuses_json();
            write_json(&mut stream, 200, &json!({ "targets": v })).await;
        }
        ("POST", "/api/target/bind") => match serde_json::from_slice::<Value>(&req.body) {
            Ok(params) => match exec_target_bind(&state, &params).await {
                Ok(v) => write_json(&mut stream, 200, &v).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            },
            Err(e) => {
                write_json(&mut stream, 400, &json!({ "error": format!("Invalid JSON: {}", e) })).await
            }
        },
        ("POST", "/api/target/unbind") => {
            let params: Value = if req.body.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}))
            };
            let v = exec_target_unbind(&state, &params);
            write_json(&mut stream, 200, &v).await;
        }
        ("POST", "/api/target/lock") => {
            let params: Value = if req.body.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}))
            };
            let v = exec_target_lock(&state, &params);
            write_json(&mut stream, 200, &v).await;
        }
        ("GET", "/api/recordings") => {
            let payload = list_local_recordings(&state);
            write_json(&mut stream, 200, &payload).await;
        }
        ("POST", "/api/recordings/open-dir") => {
            let dir = state.recordings_base_dir(None);
            let _ = std::fs::create_dir_all(&dir);
            match reveal_in_explorer(&dir, false) {
                Ok(_) => write_json(&mut stream, 200, &json!({ "ok": true, "path": dir.to_string_lossy() })).await,
                Err(e) => write_json(&mut stream, 500, &json!({ "error": e })).await,
            }
        }
        ("POST", path) if path.starts_with("/api/recordings/") && path.ends_with("/reveal") => {
            let name = &path["/api/recordings/".len()..path.len() - "/reveal".len()];
            if !is_safe_recording_name(name) {
                write_json(&mut stream, 400, &json!({ "error": "Invalid recording name" })).await;
            } else {
                let dir = state.recordings_base_dir(None).join(name);
                if !dir.is_dir() {
                    write_json(&mut stream, 404, &json!({ "error": "Recording directory not found" })).await;
                } else {
                    let mp4 = dir.join("recording.mp4");
                    let target = if mp4.exists() { mp4 } else { dir.clone() };
                    let select = target.is_file();
                    match reveal_in_explorer(&target, select) {
                        Ok(_) => write_json(&mut stream, 200, &json!({ "ok": true, "path": target.to_string_lossy() })).await,
                        Err(e) => write_json(&mut stream, 500, &json!({ "error": e })).await,
                    }
                }
            }
        }
        ("GET", path) if path.starts_with("/api/recordings/") && path.ends_with("/mp4") => {
            let name = &path["/api/recordings/".len()..path.len() - "/mp4".len()];
            serve_recording_mp4(&mut stream, &state, name, req.range.as_deref()).await;
        }
        ("GET", "/api/agent/skills") => {
            write_json(&mut stream, 200, &json!({ "skills": state.list_skills() })).await;
        }
        ("POST", "/api/agent/new-session") => {
            let id = state.new_logical_session();
            write_json(&mut stream, 200, &json!({ "conversation_id": id })).await;
        }
        ("POST", "/api/agent/reset-session") => {
            let payload = serde_json::from_slice::<AgentResetPayload>(&req.body).unwrap_or_default();
            let cid = state.enqueue_web_reset_for(
                payload.conversation_id,
                payload.text,
                payload.record,
                payload.auto_continue,
            );
            write_json(
                &mut stream,
                202,
                &json!({ "queued": true, "reset": true, "conversation_id": cid }),
            )
            .await;
        }
        ("POST", "/api/agent/stop") => {
            let payload = serde_json::from_slice::<AgentStopPayload>(&req.body).unwrap_or_default();
            if payload.all {
                state.request_web_stop_for(None);
            } else if let Some(cid) = payload
                .conversation_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                state.request_web_stop_for(Some(cid));
            } else {
                state.request_web_stop();
            }
            write_json(&mut stream, 202, &json!({ "queued": true })).await;
        }
        ("GET", "/api/agent/models") => {
            match list_codex_models(&state).await {
                Ok(models) => write_json(&mut stream, 200, &json!({ "models": models })).await,
                Err(error) => write_json(&mut stream, 502, &json!({ "error": error })).await,
            }
        }
        ("POST", "/api/agent/extract-skill") => {
            let payload = serde_json::from_slice::<ExtractSkillPayload>(&req.body)
                .unwrap_or(ExtractSkillPayload { model: default_skill_model() });
            let id = state.logical_session_id.lock().unwrap().clone();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store, no-transform\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n").await.map_err(|_| ())?;
            send_event(&mut stream, json!({"type":"start","conversation_id":id})).await;
            let result = match extract_skill_direct(&state, &payload.model, &id, &mut stream).await {
                Ok((name, markdown)) => {
                    state.record_chat("agent", markdown, id, None);
                    json!({"type":"done","skill":name})
                }
                Err(error) => json!({"type":"error","error":error}),
            };
            send_event(&mut stream, result).await;
        }
        ("POST", "/api/agent/select-session") => match serde_json::from_slice::<AgentSessionPayload>(&req.body) {
            Ok(p) if state.select_logical_session(p.conversation_id.clone()) => {
                write_json(&mut stream, 200, &json!({ "conversation_id": p.conversation_id })).await;
            }
            _ => write_json(&mut stream, 404, &json!({ "error": "Session not found" })).await,
        },
        ("GET", "/api/agent/history") => {
            let current = state.current_conversation_id();
            let live = state.live_status_for(&current);
            let live_sessions = state.all_live_statuses();
            let target_status = state.target.status_json_for(&current);
            let session_targets = state.target.all_statuses_json();
            let messages = state.agent_history();
            let target_ids: Vec<String> = session_targets
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let sessions: Vec<String> = messages
                .iter()
                .map(|item| item.conversation_id.clone())
                .chain(live_sessions.keys().cloned())
                .chain(target_ids.into_iter())
                .chain(std::iter::once(current.clone()))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            write_json(
                &mut stream,
                200,
                &json!({
                    "messages": messages,
                    "live": live,
                    "live_sessions": live_sessions,
                    "target": target_status,
                    "session_targets": session_targets,
                    "conversation_id": current,
                    "sessions": sessions,
                }),
            )
            .await;
        }
        // ===== CPA Backend Relay Endpoints (API-Key Authenticated, Token Stays on Backend) =====
        ("GET", "/api/cpa/status") => {
            let v = cpa_relay::server_cpa_status(&state);
            write_json(&mut stream, 200, &v).await;
        }
        ("POST", "/api/cpa/skydive/offer") => {
            match serde_json::from_slice::<CpaOfferPayload>(&req.body) {
                Ok(p) if !p.offer_sdp.trim().is_empty() => {
                    match cpa_relay::server_exchange_offer_with_pool(
                        &state,
                        &p.prompt,
                        &p.offer_sdp,
                        &p.model,
                        &p.reasoning,
                    )
                    .await
                    {
                        Ok((ans, account)) => {
                            write_json(
                                &mut stream,
                                200,
                                &json!({
                                    "sdp": ans.sdp,
                                    "session_id": ans.session_id,
                                    "account": account,
                                }),
                            )
                            .await;
                        }
                        Err((code, msg)) => {
                            write_json(&mut stream, code, &json!({ "error": msg })).await;
                        }
                    }
                }
                Ok(_) => {
                    write_json(&mut stream, 400, &json!({ "error": "Missing offer_sdp" })).await;
                }
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        &json!({ "error": format!("Invalid CPA offer payload: {}", e) }),
                    )
                    .await;
                }
            }
        }
        ("GET", "/api/cpa/codex/models") => {
            match cpa_relay::server_list_codex_models_with_pool(&state).await {
                Ok(models) => write_json(&mut stream, 200, &json!({ "models": models })).await,
                Err((code, msg)) => write_json(&mut stream, code, &json!({ "error": msg })).await,
            }
        }
        ("POST", "/api/cpa/codex/responses") => {
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(payload) => {
                    match cpa_relay::server_codex_responses_with_pool(&state, &payload, 120).await {
                        Ok((mut upstream, _account)) => {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store, no-transform\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n";
                            if stream.write_all(head.as_bytes()).await.is_ok() {
                                while let Ok(Some(chunk)) = upstream.chunk().await {
                                    if stream.write_all(&chunk).await.is_err() {
                                        break;
                                    }
                                    let _ = stream.flush().await;
                                }
                            }
                        }
                        Err((code, msg)) => {
                            write_json(&mut stream, code, &json!({ "error": msg })).await;
                        }
                    }
                }
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        &json!({ "error": format!("Invalid Codex responses JSON: {}", e) }),
                    )
                    .await;
                }
            }
        }
        ("POST", "/api/cpa/test-remote") => {
            let p = serde_json::from_slice::<TestRemoteCpaPayload>(&req.body).unwrap_or_default();
            let cfg_opt = {
                let st = state.store.lock().unwrap().settings();
                let url = p
                    .url
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or(st.remote_cpa_url);
                let key = p
                    .api_key
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or(st.remote_cpa_api_key)
                    .unwrap_or_default();
                url.map(|u| RemoteCpaConfig::new(&u, key))
            };
            match cfg_opt {
                Some(cfg) => match cpa_relay::remote_cpa_status(&cfg).await {
                    Ok(status_val) => write_json(&mut stream, 200, &status_val).await,
                    Err(e) => write_json(&mut stream, 502, &json!({ "ok": false, "error": e })).await,
                },
                None => {
                    write_json(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": "请先填写远端 CPA 后端地址" }),
                    )
                    .await;
                }
            }
        }
        ("POST", "/api/cpa/regenerate-key") => {
            let res = state.store.lock().unwrap().regenerate_cpa_api_key();
            match res {
                Ok(key) => {
                    let settings = state.store.lock().unwrap().settings();
                    write_json(
                        &mut stream,
                        200,
                        &json!({ "cpa_api_key": key, "settings": settings }),
                    )
                    .await;
                }
                Err(e) => write_json(&mut stream, 500, &json!({ "error": e })).await,
            }
        }
        ("GET", "/api/overview") => {
            let payload = {
                let store = state.store.lock().unwrap();
                let settings = store.settings();
                let cpa_mode = if settings.remote_cpa_config().is_some() {
                    "remote"
                } else {
                    "local"
                };
                let current = state.current_conversation_id();
                let live = state.live_status_for(&current);
                let live_sessions = state.all_live_statuses();
                let panel_url = state.panel_url();
                let target_status = state.target.status_json_for(&current);
                let session_targets = state.target.all_statuses_json();
                json!({
                    "panel_url": panel_url,
                    "panel_bind": settings.panel_bind,
                    "cpa_mode": cpa_mode,
                    "data_dir": store.data_dir().to_string_lossy(),
                    "conversation_id": current,
                    "live": live,
                    "live_sessions": live_sessions,
                    "target": target_status,
                    "session_targets": session_targets,
                    "settings": settings,
                    "accounts": store.list_public(),
                })
            };
            write_json(&mut stream, 200, &payload).await;
        }
        ("POST", "/api/accounts/import") => {
            let parsed: Result<ImportPayload, _> = serde_json::from_slice(&req.body);
            match parsed {
                Ok(p) => {
                    let (total, accounts) = {
                        let mut total = crate::core::accounts::ImportSummary::default();
                        let mut store = state.store.lock().unwrap();
                        if let Some(files) = p.files {
                            for f in files {
                                let src = format!("file:{}", f.name);
                                let sub = store.import_raw_text(&f.content, &src);
                                total.imported += sub.imported;
                                total.updated += sub.updated;
                                total.skipped += sub.skipped;
                                for w in sub.warnings {
                                    total.warnings.push(format!("{}: {}", f.name, w));
                                }
                            }
                        }
                        if let Some(raw) = p.raw.filter(|s| !s.trim().is_empty()) {
                            let src = p.source.unwrap_or_else(|| "paste".to_string());
                            let sub = store.import_raw_text(&raw, &src);
                            total.imported += sub.imported;
                            total.updated += sub.updated;
                            total.skipped += sub.skipped;
                            total.warnings.extend(sub.warnings);
                        }
                        let accounts = store.list_public();
                        (total, accounts)
                    };
                    write_json(
                        &mut stream,
                        200,
                        &json!({ "summary": total, "accounts": accounts }),
                    )
                    .await;
                }
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        &json!({ "error": format!("Invalid request body: {}", e) }),
                    )
                    .await;
                }
            }
        }
        ("POST", "/api/accounts/scan") => {
            let payload: ScanPayload =
                serde_json::from_slice(&req.body).unwrap_or(ScanPayload { custom_dir: None });
            let (summary, accounts) = {
                let mut store = state.store.lock().unwrap();
                let s = store.scan_local_credentials(payload.custom_dir.as_deref());
                let a = store.list_public();
                (s, a)
            };
            write_json(
                &mut stream,
                200,
                &json!({ "summary": summary, "accounts": accounts }),
            )
            .await;
        }
        ("POST", "/api/accounts/check-all") => {
            let ids: Vec<String> = {
                let store = state.store.lock().unwrap();
                store
                    .list_public()
                    .into_iter()
                    .filter(|a| a.enabled)
                    .map(|a| a.id)
                    .collect()
            };
            let mut checked = 0usize;
            let mut errors = Vec::new();
            for id in ids {
                match check_single_account(&state, &id).await {
                    Ok(_) => checked += 1,
                    Err(e) => errors.push(format!("{}: {}", id, e)),
                }
            }
            let accounts = state.store.lock().unwrap().list_public();
            write_json(
                &mut stream,
                200,
                &json!({ "checked": checked, "errors": errors, "accounts": accounts }),
            )
            .await;
        }
        ("POST", "/api/settings") => match serde_json::from_slice::<AppSettings>(&req.body) {
            Ok(next) => {
                let res = state.store.lock().unwrap().update_settings(next);
                match res {
                    Ok(saved) => write_json(&mut stream, 200, &json!({ "settings": saved })).await,
                    Err(e) => write_json(&mut stream, 500, &json!({ "error": e })).await,
                }
            }
            Err(e) => {
                write_json(
                    &mut stream,
                    400,
                    &json!({ "error": format!("Invalid settings JSON: {}", e) }),
                )
                .await;
            }
        },
        ("GET", "/api/logs") => {
            let raw = std::fs::read_to_string(logx::log_path()).unwrap_or_default();
            let lines: Vec<&str> = raw.lines().rev().take(120).collect();
            let tail: String = lines.into_iter().rev().collect::<Vec<&str>>().join("\n");
            write_json(
                &mut stream,
                200,
                &json!({ "path": logx::log_path(), "tail": tail }),
            )
            .await;
        }
        (method, path) if path.starts_with("/api/accounts/") => {
            let rest = &path["/api/accounts/".len()..];
            let mut segs = rest.split('/');
            let id = segs.next().unwrap_or("");
            let action = segs.next();
            if id.is_empty() {
                write_json(&mut stream, 404, &json!({ "error": "Missing account id" })).await;
                return Ok(());
            }

            match (method, action) {
                ("DELETE", None) => {
                    let res = {
                        let mut store = state.store.lock().unwrap();
                        store.delete_account(id).map(|_| store.list_public())
                    };
                    match res {
                        Ok(accounts) => {
                            write_json(&mut stream, 200, &json!({ "accounts": accounts })).await
                        }
                        Err(e) => write_json(&mut stream, 404, &json!({ "error": e })).await,
                    }
                }
                ("POST", Some("activate")) => {
                    let res = {
                        let mut store = state.store.lock().unwrap();
                        store.set_active(id).map(|_| store.list_public())
                    };
                    match res {
                        Ok(accounts) => {
                            write_json(&mut stream, 200, &json!({ "accounts": accounts })).await
                        }
                        Err(e) => write_json(&mut stream, 404, &json!({ "error": e })).await,
                    }
                }
                ("POST", Some("toggle")) => {
                    match serde_json::from_slice::<TogglePayload>(&req.body) {
                        Ok(t) => {
                            let res = {
                                let mut store = state.store.lock().unwrap();
                                store
                                    .set_enabled(id, t.enabled)
                                    .map(|_| store.list_public())
                            };
                            match res {
                                Ok(accounts) => {
                                    write_json(&mut stream, 200, &json!({ "accounts": accounts }))
                                        .await
                                }
                                Err(e) => {
                                    write_json(&mut stream, 404, &json!({ "error": e })).await
                                }
                            }
                        }
                        Err(e) => {
                            write_json(&mut stream, 400, &json!({ "error": e.to_string() })).await;
                        }
                    }
                }
                ("POST", Some("refresh")) => match refresh_single_account(&state, id).await {
                    Ok(_) => {
                        let accounts = state.store.lock().unwrap().list_public();
                        write_json(&mut stream, 200, &json!({ "accounts": accounts })).await;
                    }
                    Err(e) => write_json(&mut stream, 400, &json!({ "error": e })).await,
                },
                ("POST", Some("check")) => match check_single_account(&state, id).await {
                    Ok(_) => {
                        let accounts = state.store.lock().unwrap().list_public();
                        write_json(&mut stream, 200, &json!({ "accounts": accounts })).await;
                    }
                    Err(e) => {
                        let accounts = state.store.lock().unwrap().list_public();
                        write_json(
                            &mut stream,
                            400,
                            &json!({ "error": e, "accounts": accounts }),
                        )
                        .await;
                    }
                },
                _ => {
                    write_json(&mut stream, 404, &json!({ "error": "Unknown route" })).await;
                }
            }
        }
        _ => {
            write_json(&mut stream, 404, &json!({ "error": "Not Found" })).await;
        }
    }

    Ok(())
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_to_vision_params(q: &HashMap<String, String>) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some(v) = q.get("fresh") {
        obj.insert(
            "fresh".to_string(),
            json!(matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")),
        );
    }
    if let Some(v) = q.get("coord_space") {
        obj.insert("coord_space".to_string(), json!(v));
    }
    if let Some(v) = q.get("width").and_then(|s| s.parse::<i32>().ok()) {
        obj.insert("width".to_string(), json!(v));
    }
    if let Some(v) = q.get("height").and_then(|s| s.parse::<i32>().ok()) {
        obj.insert("height".to_string(), json!(v));
    }
    if let Some(v) = q.get("x").and_then(|s| s.parse::<i32>().ok()) {
        obj.insert("x".to_string(), json!(v));
    }
    if let Some(v) = q.get("y").and_then(|s| s.parse::<i32>().ok()) {
        obj.insert("y".to_string(), json!(v));
    }
    if let Some(v) = q.get("save_path") {
        obj.insert("save_path".to_string(), json!(v));
    }
    if let Some(v) = q.get("conversation_id") {
        obj.insert("conversation_id".to_string(), json!(v));
    }
    if let Some(roi_s) = q.get("roi") {
        let nums: Vec<i32> = roi_s
            .split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .collect();
        if nums.len() == 4 {
            obj.insert(
                "roi".to_string(),
                json!({ "x": nums[0], "y": nums[1], "w": nums[2], "h": nums[3] }),
            );
        }
    }
    Value::Object(obj)
}

fn parse_roi_param(params: &Value) -> Option<Roi> {
    let r = params.get("roi")?;
    if let Some(obj) = r.as_object() {
        let x = obj.get("x")?.as_f64()?.round() as i32;
        let y = obj.get("y")?.as_f64()?.round() as i32;
        let w = obj.get("w").or_else(|| obj.get("width"))?.as_f64()?.round() as i32;
        let h = obj.get("h").or_else(|| obj.get("height"))?.as_f64()?.round() as i32;
        return Some(Roi { x, y, w, h });
    }
    if let Some(arr) = r.as_array() {
        if arr.len() == 4 {
            return Some(Roi {
                x: arr[0].as_f64()?.round() as i32,
                y: arr[1].as_f64()?.round() as i32,
                w: arr[2].as_f64()?.round() as i32,
                h: arr[3].as_f64()?.round() as i32,
            });
        }
    }
    None
}

fn resolve_conv_id(state: &Arc<SharedAppState>, params: &Value) -> String {
    params
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.current_conversation_id())
}

/// Zero-overhead top-down 24-bit BGR BMP encoder (< 0.2ms for 960x540 live preview).
fn encode_bgr24_bmp_bytes(bgr: &[u8], width: usize, height: usize, stride: usize) -> Vec<u8> {
    let row_bytes = width * 3;
    let bmp_stride = (row_bytes + 3) & !3;
    let pixel_bytes = bmp_stride * height;
    let file_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(file_size);

    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());

    // BITMAPINFOHEADER (40 bytes) — negative height indicates top-down DIB (no vertical flip)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(-(height as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&24u16.to_le_bytes()); // bpp
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let pad = bmp_stride - row_bytes;
    let zeros = [0u8; 3];
    for y in 0..height {
        let start = y * stride;
        let end = start + row_bytes;
        if end <= bgr.len() {
            out.extend_from_slice(&bgr[start..end]);
        } else {
            out.resize(out.len() + row_bytes, 0);
        }
        if pad > 0 {
            out.extend_from_slice(&zeros[..pad]);
        }
    }
    out
}

async fn exec_vision_frame_binary(
    state: &Arc<SharedAppState>,
    params: &Value,
    want_bmp: bool,
) -> Result<(Vec<u8>, &'static str, Vec<(&'static str, String)>), (u16, String)> {
    let cid = resolve_conv_id(state, params);
    let latest = state.latest_frame_slot_for(&cid);
    let bound_hwnd = state.target.current_for(&cid).map(|b| b.hwnd);
    let fresh = params.get("fresh").and_then(Value::as_bool).unwrap_or(false);
    let coord_space = params
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("frame")
        .to_string();
    let req_w = params.get("width").and_then(Value::as_i64).map(|v| v as i32);
    let req_h = params.get("height").and_then(Value::as_i64).map(|v| v as i32);
    let roi = parse_roi_param(params);
    let save_path = params
        .get("save_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    tokio::task::spawn_blocking(move || {
        let frame = vision::acquire_frame(&latest, bound_hwnd, fresh, &coord_space, req_w, req_h)
            .map_err(|e| (500u16, e))?;
        let (out_w, out_h, bytes) = if let Some(r) = roi {
            let (cropped, rect, stride) =
                vision::crop_bgr24(&frame, Some(r)).map_err(|e| (400u16, e))?;
            let encoded = if want_bmp {
                encode_bgr24_bmp_bytes(&cropped, rect.w as usize, rect.h as usize, stride)
            } else {
                encode_bgr24_png_bytes(&cropped, rect.w as usize, rect.h as usize, stride)
            };
            (rect.w, rect.h, encoded)
        } else {
            let encoded = if want_bmp {
                encode_bgr24_bmp_bytes(
                    &frame.bgr,
                    frame.width as usize,
                    frame.height as usize,
                    frame.stride,
                )
            } else {
                encode_bgr24_png_bytes(
                    &frame.bgr,
                    frame.width as usize,
                    frame.height as usize,
                    frame.stride,
                )
            };
            (frame.width, frame.height, encoded)
        };
        if let Some(path) = save_path {
            if let Some(parent) = std::path::Path::new(&path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            std::fs::write(&path, &bytes)
                .map_err(|e| (500u16, format!("Failed saving frame to {}: {}", path, e)))?;
        }
        let headers = vec![
            ("X-Frame-Width", out_w.to_string()),
            ("X-Frame-Height", out_h.to_string()),
            ("X-Screen-Width", frame.screen_w.to_string()),
            ("X-Screen-Height", frame.screen_h.to_string()),
            ("X-Frame-Source", frame.source.to_string()),
        ];
        let content_type = if want_bmp { "image/bmp" } else { "image/png" };
        Ok((bytes, content_type, headers))
    })
    .await
    .map_err(|e| (500u16, format!("Frame task failed: {}", e)))?
}

pub(crate) async fn exec_vision_frame(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let cid = resolve_conv_id(state, params);
    let latest = state.latest_frame_slot_for(&cid);
    let bound_hwnd = state.target.current_for(&cid).map(|b| b.hwnd);
    let recording = state.live_status_for(&cid).recording;
    let fresh = params.get("fresh").and_then(Value::as_bool).unwrap_or(false);
    let coord_space = params
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("frame")
        .to_string();
    let req_w = params.get("width").and_then(Value::as_i64).map(|v| v as i32);
    let req_h = params.get("height").and_then(Value::as_i64).map(|v| v as i32);
    let roi = parse_roi_param(params);
    let include_image = params
        .get("include_image")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let save_path = params
        .get("save_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    tokio::task::spawn_blocking(move || {
        let frame = vision::acquire_frame(&latest, bound_hwnd, fresh, &coord_space, req_w, req_h)
            .map_err(|e| (500u16, e))?;
        let (out_w, out_h, used_roi, png) = if let Some(r) = roi {
            let (cropped, rect, stride) =
                vision::crop_bgr24(&frame, Some(r)).map_err(|e| (400u16, e))?;
            let bytes = encode_bgr24_png_bytes(&cropped, rect.w as usize, rect.h as usize, stride);
            (rect.w, rect.h, Some(rect), bytes)
        } else {
            let bytes = encode_bgr24_png_bytes(
                &frame.bgr,
                frame.width as usize,
                frame.height as usize,
                frame.stride,
            );
            (frame.width, frame.height, None, bytes)
        };

        let mut saved_path: Option<String> = None;
        if let Some(path) = save_path {
            if let Some(parent) = std::path::Path::new(&path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            std::fs::write(&path, &png)
                .map_err(|e| (500u16, format!("Failed saving PNG to {}: {}", path, e)))?;
            saved_path = Some(path);
        }

        let png_base64 = if include_image {
            Some(vision::base64_encode(&png))
        } else {
            None
        };
        Ok(json!({
            "source": frame.source,
            "recording": recording,
            "width": out_w,
            "height": out_h,
            "frame_width": frame.width,
            "frame_height": frame.height,
            "screen_width": frame.screen_w,
            "screen_height": frame.screen_h,
            "roi": used_roi,
            "captured_at_ms": frame.captured_at_ms,
            "age_ms": frame.age_ms(),
            "png_bytes": png.len(),
            "saved_path": saved_path,
            "png_base64": png_base64,
        }))
    })
    .await
    .map_err(|e| (500u16, format!("Frame task failed: {}", e)))?
}

pub(crate) async fn exec_vision_pixel(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let mut points: Vec<Point> = Vec::new();
    if let Some(arr) = params.get("points").and_then(Value::as_array) {
        for item in arr.iter().take(256) {
            if let (Some(x), Some(y)) = (
                item.get("x").and_then(Value::as_f64),
                item.get("y").and_then(Value::as_f64),
            ) {
                points.push(Point {
                    x: x.round() as i32,
                    y: y.round() as i32,
                });
            } else if let Some(pair) = item.as_array() {
                if pair.len() == 2 {
                    if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                        points.push(Point {
                            x: x.round() as i32,
                            y: y.round() as i32,
                        });
                    }
                }
            }
        }
    } else if let (Some(x), Some(y)) = (
        params.get("x").and_then(Value::as_f64),
        params.get("y").and_then(Value::as_f64),
    ) {
        points.push(Point {
            x: x.round() as i32,
            y: y.round() as i32,
        });
    }
    if points.is_empty() {
        return Err((400, "Provide {x, y} or {points: [{x, y}, ...]}".to_string()));
    }

    let cid = resolve_conv_id(state, params);
    let latest = state.latest_frame_slot_for(&cid);
    let bound_hwnd = state.target.current_for(&cid).map(|b| b.hwnd);
    let fresh = params.get("fresh").and_then(Value::as_bool).unwrap_or(false);
    let coord_space = params
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("frame")
        .to_string();

    tokio::task::spawn_blocking(move || {
        let frame = vision::acquire_frame(&latest, bound_hwnd, fresh, &coord_space, None, None)
            .map_err(|e| (500u16, e))?;
        let sampled = vision::sample_pixels(&frame, &points);
        let first = sampled.first().cloned();
        Ok(json!({
            "source": frame.source,
            "width": frame.width,
            "height": frame.height,
            "screen_width": frame.screen_w,
            "screen_height": frame.screen_h,
            "captured_at_ms": frame.captured_at_ms,
            "pixel": first,
            "pixels": sampled,
        }))
    })
    .await
    .map_err(|e| (500u16, format!("Pixel task failed: {}", e)))?
}

pub(crate) async fn exec_vision_find_color(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let target = if let Some(hex) = params.get("color").and_then(Value::as_str) {
        vision::parse_hex_color(hex)
            .ok_or_else(|| (400u16, format!("Invalid hex color '{}'", hex)))?
    } else if let (Some(r), Some(g), Some(b)) = (
        params.get("r").and_then(Value::as_u64),
        params.get("g").and_then(Value::as_u64),
        params.get("b").and_then(Value::as_u64),
    ) {
        (r.min(255) as u8, g.min(255) as u8, b.min(255) as u8)
    } else {
        return Err((
            400,
            "Provide color: \"#RRGGBB\" or numeric {r, g, b}".to_string(),
        ));
    };

    let tolerance = params
        .get("tolerance")
        .and_then(Value::as_u64)
        .unwrap_or(16)
        .min(255) as u8;
    let step = params
        .get("step")
        .and_then(Value::as_i64)
        .unwrap_or(1)
        .clamp(1, 32) as i32;
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .min(200) as usize;
    let roi = parse_roi_param(params);
    let fresh = params.get("fresh").and_then(Value::as_bool).unwrap_or(false);
    let coord_space = params
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("frame")
        .to_string();
    let cid = resolve_conv_id(state, params);
    let latest = state.latest_frame_slot_for(&cid);
    let bound_hwnd = state.target.current_for(&cid).map(|b| b.hwnd);

    tokio::task::spawn_blocking(move || {
        let frame = vision::acquire_frame(&latest, bound_hwnd, fresh, &coord_space, None, None)
            .map_err(|e| (500u16, e))?;
        let mut res = vision::find_color_in_frame(&frame, target, tolerance, roi, step, limit);
        if let Some(obj) = res.as_object_mut() {
            obj.insert("source".to_string(), json!(frame.source));
            obj.insert("width".to_string(), json!(frame.width));
            obj.insert("height".to_string(), json!(frame.height));
            obj.insert("captured_at_ms".to_string(), json!(frame.captured_at_ms));
        }
        Ok(res)
    })
    .await
    .map_err(|e| (500u16, format!("Find color task failed: {}", e)))?
}

pub(crate) async fn exec_vision_ocr(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let cid = resolve_conv_id(state, params);
    let latest = state.latest_frame_slot_for(&cid);
    let bound_hwnd = state.target.current_for(&cid).map(|b| b.hwnd);
    let ocr_pool = state.ocr_pool.clone();
    let fresh = params.get("fresh").and_then(Value::as_bool).unwrap_or(false);
    let coord_space = params
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("frame")
        .to_string();
    let roi = parse_roi_param(params);
    let lang = params
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("ch")
        .to_string();
    let min_score = params
        .get("min_score")
        .and_then(Value::as_f64)
        .unwrap_or(0.5)
        .clamp(0.0, 1.0);
    let contains = params
        .get("contains")
        .and_then(Value::as_str)
        .map(str::to_string);
    let engine = params
        .get("engine")
        .and_then(Value::as_str)
        .map(str::to_string);
    let use_gpu = params
        .get("use_gpu")
        .or_else(|| params.get("gpu"))
        .and_then(Value::as_bool);
    let ocr_model = params
        .get("ocr_model")
        .or_else(|| params.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| Some("medium".to_string()));
    let image_path = params
        .get("image_path")
        .or_else(|| params.get("png_path"))
        .or_else(|| params.get("path"))
        .or_else(|| params.get("file"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let image_base64 = params
        .get("image_base64")
        .or_else(|| params.get("png_base64"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    tokio::task::spawn_blocking(move || {
        if image_path.is_some() || image_base64.is_some() {
            let mut out = ocr_pool
                .run_ocr_image(
                    image_path.as_deref(),
                    image_base64.as_deref(),
                    roi,
                    &lang,
                    min_score,
                    contains.as_deref(),
                    engine.as_deref(),
                    use_gpu,
                    ocr_model.as_deref(),
                )
                .map_err(|e| (502u16, e))?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "source".to_string(),
                    json!(if image_path.is_some() { "image_file" } else { "image_base64" }),
                );
                if let Some(ref p) = image_path {
                    obj.insert("image_path".to_string(), json!(p));
                }
                if let Some(r) = roi {
                    obj.insert("roi".to_string(), json!(r));
                }
            }
            return Ok(out);
        }

        let frame = vision::acquire_frame(&latest, bound_hwnd, fresh, &coord_space, None, None)
            .map_err(|e| (500u16, e))?;
        let (bgr, rect, stride) = if let Some(r) = roi {
            vision::crop_bgr24(&frame, Some(r)).map_err(|e| (400u16, e))?
        } else {
            (
                frame.bgr.clone(),
                Roi {
                    x: 0,
                    y: 0,
                    w: frame.width,
                    h: frame.height,
                },
                frame.stride,
            )
        };
        let mut out = ocr_pool
            .run_ocr(
                &bgr,
                rect.w,
                rect.h,
                stride,
                rect.x,
                rect.y,
                &lang,
                min_score,
                contains.as_deref(),
                engine.as_deref(),
                use_gpu,
                ocr_model.as_deref(),
            )
            .map_err(|e| (502u16, e))?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("source".to_string(), json!(frame.source));
            obj.insert("width".to_string(), json!(frame.width));
            obj.insert("height".to_string(), json!(frame.height));
            obj.insert("screen_width".to_string(), json!(frame.screen_w));
            obj.insert("screen_height".to_string(), json!(frame.screen_h));
            obj.insert("roi".to_string(), json!(rect));
            obj.insert("captured_at_ms".to_string(), json!(frame.captured_at_ms));
        }
        Ok(out)
    })
    .await
    .map_err(|e| (500u16, format!("OCR task failed: {}", e)))?
}

pub(crate) async fn exec_input_commands(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let commands: Vec<Value> = if let Some(arr) = params.get("commands").and_then(Value::as_array) {
        arr.clone()
    } else if let Some(cmd) = params.get("command").filter(|v| v.is_object()) {
        vec![cmd.clone()]
    } else if params.get("type").and_then(Value::as_str).is_some() {
        vec![params.clone()]
    } else {
        return Err((
            400,
            "Provide a command object with `type` (e.g. {\"type\":\"click\",\"x\":640,\"y\":360}) or {\"commands\": [...]}"
                .to_string(),
        ));
    };
    if commands.is_empty() || commands.len() > 200 {
        return Err((400, "commands must contain 1 to 200 entries".to_string()));
    }
    let coord_space = params
        .get("coord_space")
        .and_then(Value::as_str)
        .unwrap_or("frame")
        .to_string();
    let release_on_end = params
        .get("release_on_end")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cid = resolve_conv_id(state, params);
    let ctrl = state.direct_input.clone();

    tokio::task::spawn_blocking(move || {
        ctrl.exec_commands(&cid, &commands, &coord_space, release_on_end)
            .map_err(|e| (500u16, e))
    })
    .await
    .map_err(|e| (500u16, format!("Input exec task failed: {}", e)))?
}

pub(crate) async fn exec_input_release(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let cid = resolve_conv_id(state, params);
    let ctrl = state.direct_input.clone();
    tokio::task::spawn_blocking(move || ctrl.release_all(&cid).map_err(|e| (500u16, e)))
        .await
        .map_err(|e| (500u16, format!("Input release task failed: {}", e)))?
}

pub(crate) async fn exec_input_state(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let cid = resolve_conv_id(state, params);
    let ctrl = state.direct_input.clone();
    tokio::task::spawn_blocking(move || ctrl.state(&cid).map_err(|e| (500u16, e)))
        .await
        .map_err(|e| (500u16, format!("Input state task failed: {}", e)))?
}

pub(crate) async fn exec_windows_list() -> Result<Value, (u16, String)> {
    let windows = tokio::task::spawn_blocking(target::list_top_level_windows)
        .await
        .map_err(|e| (500u16, format!("Window enumeration failed: {}", e)))?;
    Ok(json!({ "windows": windows }))
}

pub(crate) fn exec_target_status(
    state: &Arc<SharedAppState>,
    conversation_id: Option<&str>,
) -> Value {
    let cid = conversation_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.current_conversation_id());
    state.target.status_json_for(&cid)
}

fn parse_hwnd_value(v: &Value) -> Option<usize> {
    if let Some(n) = v.as_u64() {
        return Some(n as usize);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            return usize::from_str_radix(hex, 16).ok();
        }
        return trimmed.parse::<usize>().ok();
    }
    None
}

pub(crate) async fn exec_target_bind(
    state: &Arc<SharedAppState>,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let cid = resolve_conv_id(state, params);
    let mode = match params.get("mode").and_then(Value::as_str) {
        Some(raw) => TargetBindMode::from_str_opt(raw).ok_or_else(|| {
            (
                400u16,
                format!(
                    "Invalid mode '{}'; expected 'auto', 'desktop', 'wgc_msg', or 'native_hook'",
                    raw
                ),
            )
        })?,
        None => TargetBindMode::Auto,
    };

    if mode == TargetBindMode::Desktop {
        return Ok(exec_target_unbind(state, params));
    }

    let hwnd_opt = params.get("hwnd").and_then(parse_hwnd_value);
    let title_opt = params
        .get("title")
        .or_else(|| params.get("query"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if hwnd_opt.is_none() && title_opt.is_none() {
        return Err((
            400u16,
            "Provide `hwnd` (integer or hex string) or `title` substring to bind".to_string(),
        ));
    }

    let lock_input = params
        .get("lock_input")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let state_bg = state.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(hwnd) = hwnd_opt {
            state_bg
                .target
                .bind_for_with_lock(&cid, hwnd, mode, lock_input)
                .map_err(|e| (400u16, e))?;
        } else if let Some(title) = title_opt {
            state_bg
                .target
                .bind_by_title_for(&cid, &title, mode)
                .map_err(|e| (404u16, e))?;
            if lock_input {
                state_bg.target.set_preview_lock_for(&cid, true);
            }
        }
        state_bg.clear_latest_frame_for(&cid);
        Ok(state_bg.target.status_json_for(&cid))
    })
    .await
    .map_err(|e| (500u16, format!("Target bind task failed: {}", e)))?
}

pub(crate) fn exec_target_lock(state: &Arc<SharedAppState>, params: &Value) -> Value {
    let cid = resolve_conv_id(state, params);
    let locked = params
        .get("locked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    state.target.set_preview_lock_for(&cid, locked)
}

pub(crate) fn exec_target_unbind(state: &Arc<SharedAppState>, params: &Value) -> Value {
    let cid = resolve_conv_id(state, params);
    state.target.unbind_for(&cid);
    state.clear_latest_frame_for(&cid);
    state.target.status_json_for(&cid)
}

fn reveal_in_explorer(path: &std::path::Path, select_file: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("explorer.exe");
    let raw = path.to_string_lossy();
    if select_file {
        cmd.raw_arg(format!("/select,\"{}\"", raw));
    } else {
        cmd.arg(path);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed launching Explorer: {}", e))
}

fn is_safe_recording_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(super) fn list_local_recordings(state: &Arc<SharedAppState>) -> Value {
    let base_dir = state.recordings_base_dir(None);
    let active_dir = state.active_recording_dir();
    let mut entries: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(&base_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if !is_safe_recording_name(&name) {
                return None;
            }
            if path.join("manifest.json").exists() || path.join("video.h264").exists() {
                Some((name, path))
            } else {
                None
            }
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.truncate(30);

    let items: Vec<Value> = entries
        .into_iter()
        .map(|(name, dir)| {
            let dir_str = dir.to_string_lossy().to_string();
            let mp4_path = dir.join("recording.mp4");
            let h264_path = dir.join("video.h264");
            let mp4_bytes = mp4_path.metadata().map(|m| m.len()).unwrap_or(0);
            let h264_bytes = h264_path.metadata().map(|m| m.len()).unwrap_or(0);
            let manifest: Option<Value> = std::fs::read_to_string(dir.join("manifest.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok());
            let prompt = manifest
                .as_ref()
                .and_then(|m| m["meta"]["prompt"].as_str())
                .unwrap_or("")
                .to_string();
            let video_frames = manifest
                .as_ref()
                .and_then(|m| m["media"]["video_frames"].as_u64())
                .unwrap_or(0);
            let started_unix_ms = manifest
                .as_ref()
                .and_then(|m| m["started_unix_ms"].as_u64());
            let ended_unix_ms = manifest
                .as_ref()
                .and_then(|m| m["ended_unix_ms"].as_u64());
            let active = active_dir.as_deref() == Some(dir_str.as_str());
            json!({
                "name": name,
                "dir": dir_str,
                "has_mp4": mp4_bytes > 0,
                "mp4_bytes": mp4_bytes,
                "has_h264": h264_bytes > 0,
                "h264_bytes": h264_bytes,
                "video_frames": video_frames,
                "prompt": prompt,
                "started_unix_ms": started_unix_ms,
                "ended_unix_ms": ended_unix_ms,
                "active": active,
            })
        })
        .collect();

    json!({
        "base_dir": base_dir.to_string_lossy(),
        "active_dir": active_dir,
        "recordings": items,
    })
}

async fn serve_recording_mp4(
    stream: &mut TcpStream,
    state: &Arc<SharedAppState>,
    name: &str,
    range_header: Option<&str>,
) {
    if !is_safe_recording_name(name) {
        write_json(stream, 400, &json!({ "error": "Invalid recording name" })).await;
        return;
    }
    let mp4_path = state.recordings_base_dir(None).join(name).join("recording.mp4");
    let mut file = match std::fs::File::open(&mp4_path) {
        Ok(f) => f,
        Err(_) => {
            write_json(stream, 404, &json!({ "error": "MP4 not found (may still be recording)" })).await;
            return;
        }
    };
    let total = match file.metadata() {
        Ok(m) if m.len() > 0 => m.len(),
        _ => {
            write_json(stream, 404, &json!({ "error": "MP4 empty" })).await;
            return;
        }
    };

    let (status, reason, start, end) = if let Some(rh) = range_header {
        if let Some(spec) = rh.strip_prefix("bytes=") {
            let first = spec.split(',').next().unwrap_or("").trim();
            if let Some((a, b)) = first.split_once('-') {
                let s = a.parse::<u64>().unwrap_or(0);
                let e = b
                    .parse::<u64>()
                    .ok()
                    .map(|v| v.min(total - 1))
                    .unwrap_or(total - 1);
                if s < total && s <= e {
                    (206u16, "Partial Content", s, e)
                } else {
                    (200u16, "OK", 0, total - 1)
                }
            } else {
                (200u16, "OK", 0, total - 1)
            }
        } else {
            (200u16, "OK", 0, total - 1)
        }
    } else {
        (200u16, "OK", 0, total - 1)
    };

    use std::io::{Read, Seek, SeekFrom};
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        write_json(stream, 500, &json!({ "error": "Seek failed" })).await;
        return;
    }

    let len = end - start + 1;
    let range_line = if status == 206 {
        format!("Content-Range: bytes {}-{}/{}\r\n", start, end, total)
    } else {
        String::new()
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: video/mp4\r\n\
         Accept-Ranges: bytes\r\n\
         {}\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        status, reason, range_line, len
    );
    if stream.write_all(header.as_bytes()).await.is_err() {
        return;
    }

    let mut remaining = len;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        match file.read(&mut buf[..to_read]) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                remaining -= n as u64;
            }
        }
    }
    let _ = stream.flush().await;
}

async fn list_codex_models(state: &Arc<SharedAppState>) -> Result<Vec<String>, String> {
    let remote = state.store.lock().unwrap().settings().remote_cpa_config();
    if let Some(cfg) = remote {
        return cpa_relay::remote_list_codex_models(&cfg).await;
    }
    cpa_relay::server_list_codex_models_with_pool(state)
        .await
        .map_err(|(_, msg)| msg)
}

async fn send_event(stream: &mut TcpStream, data: Value) {
    let _ = stream.write_all(format!("data: {data}\n\n").as_bytes()).await;
}

async fn extract_skill_direct(state: &Arc<SharedAppState>, model: &str, conversation_id: &str, stream: &mut TcpStream) -> Result<(String, String), String> {
    let messages: Vec<_> = state.agent_history().into_iter()
        .filter(|message| message.conversation_id == conversation_id && message.role != "recording")
        .collect();
    if messages.is_empty() {
        return Err("当前 session 还没有对话内容".to_string());
    }
    let transcript = messages.iter().rev().take(80).collect::<Vec<_>>().into_iter().rev()
        .map(|message| {
            let speaker = match message.role.as_str() {
                "user" | "auto" => "User",
                "system" => "System",
                _ => "Agent",
            };
            format!("{}: {}", speaker, message.text)
        })
        .collect::<Vec<_>>().join("\n");
    let instructions = "You extract a reusable OpenDive automation skill from a conversation transcript. Return only complete Markdown with YAML frontmatter fields name and description. Choose a short unique name suitable as a filename, preferably concise kebab-case English or short Chinese. Document reusable automation workflow, visual state checks, input actions, recovery, and verification. Exclude account credentials and personal data. Do not invent details. If evidence is insufficient, explain that in the Markdown.";
    let payload = json!({
        "model": model,
        "store": false,
        "stream": true,
        "instructions": instructions,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": format!("Session transcript:\n{}", transcript)}]
        }]
    });
    let remote = state.store.lock().unwrap().settings().remote_cpa_config();
    let mut response = if let Some(cfg) = remote {
        cpa_relay::remote_codex_responses_stream(&cfg, &payload, 120).await?
    } else {
        cpa_relay::server_codex_responses_with_pool(state, &payload, 120)
            .await
            .map_err(|(_, msg)| format!("{} API error: {}", model, msg))?
            .0
    };
    send_event(stream, json!({"type":"ready"})).await;
    let mut pending = Vec::new();
    let mut output = String::new();
    let mut completed = false;
    'chunks: while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        pending.extend_from_slice(&chunk);
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let bytes: Vec<_> = pending.drain(..=pos).collect();
            let line = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
            let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else { continue };
            if data == "[DONE]" { break 'chunks; }
            let event = serde_json::from_str::<Value>(data).map_err(|e| e.to_string())?;
            match event["type"].as_str() {
                Some("response.output_text.delta") => {
                    if let Some(delta) = event["delta"].as_str() {
                        output.push_str(delta);
                        send_event(stream, json!({"type":"delta","text":delta})).await;
                    }
                }
                Some("response.completed") => {
                    completed = true;
                    break 'chunks;
                }
                Some("response.incomplete" | "response.failed" | "error") => {
                    return Err(event["response"]["error"]["message"].as_str()
                        .or(event["message"].as_str()).unwrap_or("模型未完成生成").into());
                }
                _ => {}
            }
        }
    }
    if !completed { return Err("生成中断，未保存不完整的 Skill".into()); }
    if output.trim().is_empty() {
        return Err("模型返回了空内容".to_string());
    }
    let name = state.save_skill_markdown(&output)
        .ok_or_else(|| "模型结果不是带 name frontmatter 的 Markdown，未保存 Skill".to_string())?;
    Ok((name, output))
}

async fn refresh_single_account(state: &Arc<SharedAppState>, id: &str) -> Result<(), String> {
    let (rt, proxy_override) = {
        let store = state.store.lock().unwrap();
        let acct = store
            .get_account(id)
            .ok_or_else(|| "Account not found".to_string())?;
        let rt = acct
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "This account does not contain a refresh_token".to_string())?;
        (rt, store.settings().proxy_override)
    };

    match refresh_oauth_token(&rt, proxy_override.as_deref()).await {
        Ok((new_at, new_rt, new_id)) => {
            let mut store = state.store.lock().unwrap();
            store.apply_refreshed_tokens(id, new_at, new_rt, new_id)?;
            Ok(())
        }
        Err(e) => {
            if let Ok(mut store) = state.store.lock() {
                store.mark_error(id, &e);
            }
            Err(e)
        }
    }
}

async fn check_single_account(state: &Arc<SharedAppState>, id: &str) -> Result<(), String> {
    let (mut acct, auto_refresh, proxy_override) = {
        let store = state.store.lock().unwrap();
        let a = store
            .get_account(id)
            .ok_or_else(|| "Account not found".to_string())?;
        let st = store.settings();
        (a, st.auto_refresh, st.proxy_override)
    };

    if acct.access_token.is_empty() && auto_refresh && acct.refresh_token.is_some() {
        refresh_single_account(state, id).await?;
        acct = state
            .store
            .lock()
            .unwrap()
            .get_account(id)
            .ok_or_else(|| "Account not found".to_string())?;
    }

    match check_wham_usage(&acct.to_codex_auth(), proxy_override.as_deref()).await {
        Ok(res) => {
            let mut store = state.store.lock().unwrap();
            store.apply_quota(id, res.quota, res.plan_type, res.email, res.account_id)?;
            Ok(())
        }
        Err((401, msg)) if auto_refresh && acct.refresh_token.is_some() => {
            logx::info("ACCT", &format!("401 on usage check ({}), refreshing…", id));
            refresh_single_account(state, id).await?;
            let updated = state
                .store
                .lock()
                .unwrap()
                .get_account(id)
                .ok_or_else(|| "Account not found".to_string())?;
            match check_wham_usage(&updated.to_codex_auth(), proxy_override.as_deref()).await {
                Ok(res) => {
                    let mut store = state.store.lock().unwrap();
                    store.apply_quota(id, res.quota, res.plan_type, res.email, res.account_id)?;
                    Ok(())
                }
                Err((_, e2)) => {
                    if let Ok(mut store) = state.store.lock() {
                        store.mark_error(id, &e2);
                    }
                    Err(format!("{} (after refresh: {})", msg, e2))
                }
            }
        }
        Err((429, msg)) => {
            if let Ok(mut store) = state.store.lock() {
                store.mark_rate_limited(id, &msg);
            }
            Err(msg)
        }
        Err((_, msg)) => {
            if let Ok(mut store) = state.store.lock() {
                store.mark_error(id, &msg);
            }
            Err(msg)
        }
    }
}
