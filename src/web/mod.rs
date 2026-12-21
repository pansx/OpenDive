//! Zero-dependency embedded local HTTP/1.1 Management Panel server (`127.0.0.1`).
//! Provides CPA-style credential import, multi-account pool management, live quota checks,
//! OAuth refresh, runtime settings, and redacted log inspection.

use crate::core::accounts::{check_wham_usage, refresh_oauth_token, AppSettings, SharedAppState};
use crate::core::logx;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PANEL_HTML: &str = include_str!("panel.html");
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub async fn start_panel_server(
    state: Arc<SharedAppState>,
    preferred_port: u16,
) -> Result<String, String> {
    let listener = match TcpListener::bind(("127.0.0.1", preferred_port)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("Failed binding local management server: {}", e))?,
    };
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading listener address: {}", e))?
        .port();
    let url = format!("http://127.0.0.1:{}", port);
    if let Ok(mut g) = state.panel_url.lock() {
        *g = Some(url.clone());
    }
    logx::info("WEB", &format!("Management panel listening at {}", url));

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

    Ok(url)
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
    host: Option<String>,
    origin: Option<String>,
    range: Option<String>,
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
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut content_len = 0usize;
    let mut host = None;
    let mut origin = None;
    let mut range = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "content-length" => content_len = val.parse::<usize>().unwrap_or(0),
                "host" => host = Some(val.to_string()),
                "origin" => origin = Some(val.to_string()),
                "range" => range = Some(val.to_string()),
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
        host,
        origin,
        range,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn allowed_panel_request(host: Option<&str>, origin: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let name = match host.split_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        Some(_) => return false,
        None => host,
    };
    let scheme = if name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost") {
        "http"
    } else if name.to_ascii_lowercase().ends_with(".ts.net")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        "https"
    } else {
        return false;
    };
    origin.is_none_or(|value| value.eq_ignore_ascii_case(&format!("{scheme}://{host}")))
}

#[cfg(test)]
mod origin_tests {
    use super::allowed_panel_request;

    #[test]
    fn panel_origin_must_match_host() {
        let valid = |host, origin| allowed_panel_request(Some(host), Some(origin));
        assert!(valid("localhost:17891", "http://localhost:17891"));
        assert!(valid("pc.example.ts.net", "https://pc.example.ts.net"));
        assert!(!valid("pc.example.ts.net", "https://other.example.ts.net"));
        assert!(!valid("127.0.0.1:17891", "https://pc.example.ts.net"));
        assert!(!valid("localhost:17891", "http://localhost:3000"));
        assert!(!allowed_panel_request(Some("example.com"), None));
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    let header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Connection: close\r\n\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn write_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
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
    skills: Vec<String>,
    #[serde(default)]
    record: bool,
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

async fn handle_connection(mut stream: TcpStream, state: Arc<SharedAppState>) -> Result<(), ()> {
    let req = read_http_request(&mut stream).await?;

    if !allowed_panel_request(req.host.as_deref(), req.origin.as_deref()) {
        write_json(
            &mut stream,
            403,
            &json!({ "error": "Forbidden host/origin" }),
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
                let (attached_skills, prompt_chars) =
                    state.enqueue_web_command_with_skills(p.text.trim().to_string(), &p.skills, p.record);
                write_json(
                    &mut stream,
                    202,
                    &json!({
                        "queued": true,
                        "record": p.record,
                        "attached_skills": attached_skills,
                        "prompt_chars": prompt_chars,
                    }),
                )
                .await;
            }
            Ok(_) => write_json(&mut stream, 400, &json!({ "error": "Message must contain 1 to 4000 characters" })).await,
            Err(e) => write_json(&mut stream, 400, &json!({ "error": format!("Invalid message: {}", e) })).await,
        },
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
        ("POST", "/api/agent/stop") => {
            state.request_web_stop();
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
            let live = state.live.lock().unwrap().clone();
            let current = state.logical_session_id.lock().map(|id| id.clone()).unwrap_or_default();
            let messages = state.agent_history();
            let sessions: Vec<String> = messages.iter().map(|item| item.conversation_id.clone())
                .chain(std::iter::once(current.clone())).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            write_json(&mut stream, 200, &json!({ "messages": messages, "live": live, "conversation_id": current, "sessions": sessions })).await;
        }
        ("GET", "/api/overview") => {
            let payload = {
                let store = state.store.lock().unwrap();
                let live = state.live.lock().unwrap().clone();
                let panel_url = state.panel_url();
                json!({
                    "panel_url": panel_url,
                    "data_dir": store.data_dir().to_string_lossy(),
                    "live": live,
                    "settings": store.settings(),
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

fn list_local_recordings(state: &Arc<SharedAppState>) -> Value {
    let base_dir = state.recordings_base_dir(None);
    let active_dir = state
        .live
        .lock()
        .ok()
        .and_then(|g| g.recording_dir.clone());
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

fn active_codex_auth(state: &Arc<SharedAppState>) -> Result<(crate::core::auth::CodexAuth, Option<String>), String> {
    let store = state.store.lock().map_err(|_| "Account store unavailable".to_string())?;
    let id = store.effective_active_id().ok_or_else(|| "账号池没有可用账号".to_string())?;
    let account = store.get_account(&id).ok_or_else(|| "当前账号不存在".to_string())?;
    if !account.enabled {
        return Err("当前默认账号已停用".to_string());
    }
    Ok((account.to_codex_auth(), store.settings().proxy_override))
}

async fn list_codex_models(state: &Arc<SharedAppState>) -> Result<Vec<String>, String> {
    let (auth, proxy) = active_codex_auth(state)?;
    let client = crate::net::signaling::build_http_client(proxy.as_deref(), 10.0, 30, false)
        .map_err(|error| format!("API client error: {}", error))?;
    let response = client.get("https://chatgpt.com/backend-api/codex/models?client_version=0.177.4")
        .header("Authorization", format!("Bearer {}", auth.access_token))
        .header("User-Agent", "OpenDive/0.1 (Windows)")
        .header("Accept", "application/json")
        .header("ChatGPT-Account-ID", auth.account_id.as_deref().unwrap_or(""))
        .send().await.map_err(|error| format!("Model list request failed: {}", error))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("Codex model list returned HTTP {}: {}", status.as_u16(), body.chars().take(500).collect::<String>()));
    }
    let value: Value = serde_json::from_str(&body).map_err(|error| format!("Invalid model list response: {}", error))?;
    let models = value.get("models").and_then(Value::as_array).ok_or_else(|| "Codex model list is missing models".to_string())?;
    Ok(models.iter().filter_map(|model| model.get("slug").and_then(Value::as_str).map(str::to_string)).collect())
}

async fn send_event(stream: &mut TcpStream, data: Value) {
    let _ = stream.write_all(format!("data: {data}\n\n").as_bytes()).await;
}

async fn extract_skill_direct(state: &Arc<SharedAppState>, model: &str, conversation_id: &str, stream: &mut TcpStream) -> Result<(String, String), String> {
    const URL: &str = "https://chatgpt.com/backend-api/codex/responses";
    let messages: Vec<_> = state.agent_history().into_iter()
        .filter(|message| message.conversation_id == conversation_id && message.role != "recording")
        .collect();
    if messages.is_empty() {
        return Err("当前 session 还没有对话内容".to_string());
    }
    let (auth, proxy) = active_codex_auth(state)?;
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
    let client = crate::net::signaling::build_http_client(proxy.as_deref(), 10.0, 120, false)
        .map_err(|error| format!("API client error: {}", error))?;
    let mut request = client.post(URL)
        .header("Authorization", format!("Bearer {}", auth.access_token))
        .header("Accept", "text/event-stream")
        .header("User-Agent", "OpenDive/0.1 (Windows)")
        .json(&payload);
    if let Some(account_id) = auth.account_id.as_deref() {
        request = request.header("ChatGPT-Account-ID", account_id);
    }
    let response = request.send().await.map_err(|error| format!("Skill API request failed: {}", error))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = body.chars().take(700).collect::<String>();
        return Err(format!("{} API returned HTTP {}: {}", model, status.as_u16(), detail));
    }
    send_event(stream, json!({"type":"ready"})).await;
    let mut response = response;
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
