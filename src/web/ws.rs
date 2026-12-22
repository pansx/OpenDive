//! Zero-dependency RFC 6455 low-latency WebSocket endpoint (`ws://127.0.0.1:17891/ws`).
//! Exposes vision (live frame / screenshot, pixel sampling, color search, PaddleOCR),
//! direct Win32 input execution, agent history/steer/stop, and optional real-time event push.

use crate::core::accounts::SharedAppState;
use crate::core::logx;
use crate::core::vision::base64_encode;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Minimal FIPS 180-4 SHA-1 implementation for RFC 6455 Sec-WebSocket-Accept handshake.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, &word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn compute_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key.trim());
    combined.push_str(WS_GUID);
    base64_encode(&sha1(combined.as_bytes()))
}

enum WsFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

async fn read_ws_frame(stream: &mut TcpStream) -> Result<Option<WsFrame>, ()> {
    let mut assembled = Vec::new();
    let mut initial_opcode: Option<u8> = None;

    loop {
        let mut hdr = [0u8; 2];
        match stream.read_exact(&mut hdr).await {
            Ok(_) => {}
            Err(_) => return Ok(None),
        }
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = (hdr[1] & 0x7F) as u64;

        let payload_len: usize = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.map_err(|_| ())?;
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.map_err(|_| ())?;
                u64::from_be_bytes(ext) as usize
            }
            _ => return Err(()),
        };
        if assembled.len().saturating_add(payload_len) > MAX_WS_MESSAGE_BYTES {
            return Err(());
        }

        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).await.map_err(|_| ())?;
            Some(m)
        } else {
            None
        };

        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            stream.read_exact(&mut payload).await.map_err(|_| ())?;
        }
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }

        match opcode {
            0x8 => return Ok(Some(WsFrame::Close)),
            0x9 => return Ok(Some(WsFrame::Ping(payload))),
            0xA => return Ok(Some(WsFrame::Pong)),
            0x1 | 0x2 => {
                initial_opcode = Some(opcode);
                assembled.extend_from_slice(&payload);
                if fin {
                    break;
                }
            }
            0x0 => {
                if initial_opcode.is_none() {
                    return Err(());
                }
                assembled.extend_from_slice(&payload);
                if fin {
                    break;
                }
            }
            _ => return Err(()),
        }
    }

    let text = String::from_utf8(assembled).map_err(|_| ())?;
    Ok(Some(WsFrame::Text(text)))
}

async fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<(), ()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        header.push(len as u8);
    } else if len <= 65535 {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&header).await.map_err(|_| ())?;
    if !payload.is_empty() {
        stream.write_all(payload).await.map_err(|_| ())?;
    }
    stream.flush().await.map_err(|_| ())
}

async fn send_ws_json(stream: &mut TcpStream, value: &Value) -> Result<(), ()> {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    write_ws_frame(stream, 0x1, text.as_bytes()).await
}

pub async fn handle_websocket(
    mut stream: TcpStream,
    state: Arc<SharedAppState>,
    client_key: &str,
) -> Result<(), ()> {
    let _ = stream.set_nodelay(true);
    let accept = compute_accept_key(client_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    stream.write_all(handshake.as_bytes()).await.map_err(|_| ())?;
    stream.flush().await.map_err(|_| ())?;
    logx::info("WS", "Supervisor WebSocket client connected");

    let mut subscribed = false;
    let mut last_seen_msg_id: u64 = state
        .agent_history()
        .last()
        .map(|m| m.id)
        .unwrap_or(0);
    let mut last_live_state: String = state
        .live
        .lock()
        .ok()
        .map(|g| g.state.clone())
        .unwrap_or_default();

    let mut sub_tick = tokio::time::interval(Duration::from_millis(180));
    sub_tick.tick().await;

    loop {
        tokio::select! {
            frame_res = read_ws_frame(&mut stream) => {
                match frame_res {
                    Ok(Some(WsFrame::Text(txt))) => {
                        let t0 = Instant::now();
                        let parsed: Result<Value, _> = serde_json::from_str(&txt);
                        let req = match parsed {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = send_ws_json(&mut stream, &json!({
                                    "ok": false,
                                    "error": format!("Invalid JSON: {}", e),
                                })).await;
                                continue;
                            }
                        };
                        let id = req.get("id").cloned();
                        let op = req.get("op").and_then(Value::as_str).unwrap_or("").to_string();
                        let params = req.get("params").unwrap_or(&req);

                        if op == "subscribe" {
                            subscribed = true;
                            if let Some(since) = params.get("since_id").and_then(Value::as_u64) {
                                last_seen_msg_id = since;
                            } else {
                                last_seen_msg_id = state.agent_history().last().map(|m| m.id).unwrap_or(0);
                            }
                            let _ = send_ws_json(&mut stream, &json!({
                                "id": id,
                                "op": "subscribe",
                                "ok": true,
                                "data": { "subscribed": true, "since_id": last_seen_msg_id }
                            })).await;
                            continue;
                        }
                        if op == "unsubscribe" {
                            subscribed = false;
                            let _ = send_ws_json(&mut stream, &json!({
                                "id": id,
                                "op": "unsubscribe",
                                "ok": true,
                                "data": { "subscribed": false }
                            })).await;
                            continue;
                        }

                        let outcome = dispatch_ws_op(&state, &op, params).await;
                        let elapsed_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                        let resp = match outcome {
                            Ok(data) => json!({
                                "id": id,
                                "op": op,
                                "ok": true,
                                "elapsed_ms": elapsed_ms,
                                "data": data,
                            }),
                            Err(err) => json!({
                                "id": id,
                                "op": op,
                                "ok": false,
                                "elapsed_ms": elapsed_ms,
                                "error": err,
                            }),
                        };
                        if send_ws_json(&mut stream, &resp).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(WsFrame::Ping(data))) => {
                        if write_ws_frame(&mut stream, 0xA, &data).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(WsFrame::Pong)) => {}
                    Ok(Some(WsFrame::Close)) => {
                        let _ = write_ws_frame(&mut stream, 0x8, &[]).await;
                        break;
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            _ = sub_tick.tick(), if subscribed => {
                let messages = state.agent_history();
                let mut pushed_any = false;
                for m in messages {
                    if m.id > last_seen_msg_id {
                        last_seen_msg_id = m.id;
                        pushed_any = true;
                        if send_ws_json(&mut stream, &json!({
                            "event": "agent.message",
                            "data": m,
                        })).await.is_err() {
                            return Ok(());
                        }
                    }
                }
                let live_snapshot = state.live.lock().ok().map(|g| g.clone());
                if let Some(live) = live_snapshot {
                    if live.state != last_live_state || pushed_any {
                        if live.state != last_live_state {
                            last_live_state = live.state.clone();
                            if send_ws_json(&mut stream, &json!({
                                "event": "live.status",
                                "data": live,
                            })).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }

    logx::info("WS", "Supervisor WebSocket client disconnected");
    Ok(())
}

async fn dispatch_ws_op(
    state: &Arc<SharedAppState>,
    op: &str,
    params: &Value,
) -> Result<Value, String> {
    match op {
        "ping" => Ok(json!({ "pong": true })),
        "vision.frame" => super::exec_vision_frame(state, params)
            .await
            .map_err(|(_, e)| e),
        "vision.pixel" => super::exec_vision_pixel(state, params)
            .await
            .map_err(|(_, e)| e),
        "vision.find_color" => super::exec_vision_find_color(state, params)
            .await
            .map_err(|(_, e)| e),
        "vision.ocr" => super::exec_vision_ocr(state, params)
            .await
            .map_err(|(_, e)| e),
        "input.exec" => super::exec_input_commands(state, params)
            .await
            .map_err(|(_, e)| e),
        "input.release" => super::exec_input_release(state, params)
            .await
            .map_err(|(_, e)| e),
        "input.state" => super::exec_input_state(state, params)
            .await
            .map_err(|(_, e)| e),
        "windows.list" => super::exec_windows_list()
            .await
            .map_err(|(_, e)| e),
        "target.status" => Ok(super::exec_target_status(
            state,
            params.get("conversation_id").and_then(Value::as_str),
        )),
        "target.all" => Ok(json!({ "targets": state.target.all_statuses_json() })),
        "target.bind" => super::exec_target_bind(state, params)
            .await
            .map_err(|(_, e)| e),
        "target.unbind" => Ok(super::exec_target_unbind(state, params)),
        "target.lock" => Ok(super::exec_target_lock(state, params)),
        "agent.history" => {
            let current = state.current_conversation_id();
            let live = state.live_status_for(&current);
            let live_sessions = state.all_live_statuses();
            let target_status = state.target.status_json_for(&current);
            let session_targets = state.target.all_statuses_json();
            let since_id = params.get("since_id").and_then(Value::as_u64).unwrap_or(0);
            let conv_filter = params
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let all = state.agent_history();
            let sessions: Vec<String> = all
                .iter()
                .map(|item| item.conversation_id.clone())
                .chain(std::iter::once(current.clone()))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            let messages: Vec<_> = all
                .into_iter()
                .filter(|m| m.id > since_id)
                .filter(|m| {
                    conv_filter
                        .as_deref()
                        .map(|cid| m.conversation_id == cid)
                        .unwrap_or(true)
                })
                .collect();
            Ok(json!({
                "conversation_id": current,
                "sessions": sessions,
                "live": live,
                "live_sessions": live_sessions,
                "target": target_status,
                "session_targets": session_targets,
                "messages": messages,
            }))
        }
        "agent.message" => {
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() || text.chars().count() > 4000 {
                return Err("Message must contain 1 to 4000 characters".to_string());
            }
            let conversation_id = params
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let skills: Vec<String> = params
                .get("skills")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let record = params
                .get("record")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let auto_continue = params.get("auto_continue").and_then(Value::as_bool);
            let (cid, attached_skills, prompt_chars) = state.enqueue_web_command_with_skills(
                conversation_id,
                text.to_string(),
                &skills,
                record,
                auto_continue,
            );
            Ok(json!({
                "queued": true,
                "conversation_id": cid,
                "record": record,
                "auto_continue": auto_continue,
                "attached_skills": attached_skills,
                "prompt_chars": prompt_chars,
            }))
        }
        "agent.stop" => {
            if params.get("all").and_then(Value::as_bool) == Some(true) {
                state.request_web_stop_for(None);
            } else if let Some(cid) = params
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                state.request_web_stop_for(Some(cid.to_string()));
            } else {
                state.request_web_stop();
            }
            Ok(json!({ "queued": true }))
        }
        "agent.new_session" => {
            let id = state.new_logical_session();
            Ok(json!({ "conversation_id": id }))
        }
        "agent.select_session" => {
            let cid = params
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if state.select_logical_session(cid.to_string()) {
                Ok(json!({ "conversation_id": cid }))
            } else {
                Err("Session not found".to_string())
            }
        }
        "agent.skills" => Ok(json!({ "skills": state.list_skills() })),
        "recordings.list" => Ok(super::list_local_recordings(state)),
        "overview" => {
            let store = state.store.lock().unwrap();
            let current = state.current_conversation_id();
            let live = state.live_status_for(&current);
            let live_sessions = state.all_live_statuses();
            let target_status = state.target.status_json_for(&current);
            let session_targets = state.target.all_statuses_json();
            Ok(json!({
                "panel_url": state.panel_url(),
                "data_dir": store.data_dir().to_string_lossy(),
                "conversation_id": current,
                "live": live,
                "live_sessions": live_sessions,
                "target": target_status,
                "session_targets": session_targets,
                "settings": store.settings(),
                "accounts": store.list_public(),
            }))
        }
        _ => Err(format!("Unknown op: {}", op)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rfc6455_accept_key_vector() {
        // Official RFC 6455 Section 1.3 test vector
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
