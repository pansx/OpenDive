//! Cheap-model "can we keep going?" classifier for the idle watchdog.
//!
//! Skydive frequently ends a turn with a short status line such as
//! "这关还差力量 S，星琼尚未领完" and then waits for the user instead of continuing the
//! task. Re-sending the whole conversation to the expensive Skydive session just to decide
//! whether to say "继续" is wasteful, so this asks the cheapest available model
//! (`gpt-5.6-luna`) a single YES/NO question about the last assistant message.
//!
//! The Codex backend only supports streaming responses (`stream: true`, `store: false`),
//! so the SSE body is parsed here.

use crate::core::accounts::{AgentChatMessage, SharedAppState};
use crate::core::auth::CodexAuth;
use crate::core::cpa_relay::{self, RemoteCpaConfig};
use crate::core::logx;
use crate::net::signaling::build_http_client;
use serde_json::json;
use std::sync::Arc;
use std::time::Instant;

const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
/// Cheapest model exposed to Codex ChatGPT accounts (verified against the live endpoint).
const CLASSIFIER_MODEL: &str = "gpt-5.6-luna";
/// Account-pool model used to compactly summarize prior conversation history on session reset/resume.
pub const SUMMARY_MODEL: &str = "gpt-6.3-astra";
pub const SUMMARY_REASONING_EFFORT: &str = "low";
pub const SUMMARY_NOTICE_PREFIX: &str =
    "已自动重置会话（UI 保留全部历史，AI 仅携带以下 gpt-6.3-astra low 总结）：\n";
const SUMMARY_MAX_RECENT_TURNS: usize = 300;
const SUMMARY_MAX_OUTPUT_CHARS: usize = 480;

const SUMMARY_SYSTEM_PROMPT: &str = "\
你是桌面自动化 Agent（Skydive）的会话交接压缩器。\n\
请根据提供的历史对话记录，生成一段**极简、精准的中文交接提示词**，作为重置后新会话的第一条上下文。\n\
严格要求：\n\
1. 控制在 **260 字以内**（最多 4~5 条短句），绝不冗长、不寒暄、不使用大段 Markdown；\n\
2. 必须完整保留：核心任务目标与重要约束/Skill 要点、用户中途提出的纠偏或补充要求、已完成进度、当前卡点或下一步动作；\n\
3. 忽略低层鼠标坐标与重复的「继续」流水账；\n\
4. 直接输出可供新会话立即执行的纯文本总结。";

const SYSTEM_PROMPT: &str = "You classify a computer-use agent's last message. \
Answer with exactly one word: YES or NO.\n\
YES = the message reports progress or a remaining sub-goal, so the agent should keep \
acting on the same task without waiting for the human (e.g. \"this stage still needs \
power S\", \"the reward is not claimed yet\", \"let me continue\").\n\
NO = the message asks the human a question, requests missing information or credentials, \
reports a hard blocker/error needing human action, or the task is complete.\n\
Reply with only YES or NO.";

fn build_classifier_payload(trimmed: &str) -> (String, serde_json::Value) {
    // Keep the prompt small: only the tail of the message matters for classification.
    let tail: String = {
        let chars: Vec<char> = trimmed.chars().collect();
        let start = chars.len().saturating_sub(600);
        chars[start..].iter().collect()
    };
    let payload = json!({
        "model": CLASSIFIER_MODEL,
        "store": false,
        "stream": true,
        "instructions": SYSTEM_PROMPT,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("Message:\n{}", tail),
            }],
        }],
    });
    (tail, payload)
}

fn parse_sse_verdict(body: &str, tail: &str) -> Option<bool> {
    let mut answer = String::new();
    for line in body.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        match ev.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                    answer.push_str(d);
                }
            }
            "response.error" | "error" => {
                logx::warn("WATCHDOG", "Classifier stream reported an error event");
                return None;
            }
            _ => {}
        }
    }

    let verdict = answer.trim().to_ascii_uppercase();
    logx::info(
        "WATCHDOG",
        &format!(
            "Classifier verdict {:?} for message {:?}",
            verdict.chars().take(8).collect::<String>(),
            tail.chars().take(40).collect::<String>()
        ),
    );

    if verdict.starts_with("YES") {
        Some(true)
    } else if verdict.starts_with("NO") {
        Some(false)
    } else {
        None
    }
}

/// Returns `Some(true)` when the last assistant message looks like it should be continued,
/// `Some(false)` when it clearly needs the human, and `None` when the check itself failed
/// (network/API error) so the caller can fall back to plain idle timeouts.
pub async fn should_auto_continue(
    auth: &CodexAuth,
    last_message: &str,
    proxy_override: Option<&str>,
) -> Option<bool> {
    let trimmed = last_message.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (tail, payload) = build_classifier_payload(trimmed);

    let client = match build_http_client(proxy_override, 5.0, 25, false) {
        Ok(c) => c,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Classifier HTTP client failed: {}", e));
            return None;
        }
    };

    let mut req = client
        .post(RESPONSES_URL)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("User-Agent", "OpenDive/0.1 (Windows)")
        .json(&payload);
    req = req.header("Authorization", format!("Bearer {}", auth.access_token));
    if let Some(ref acct) = auth.account_id {
        req = req.header("ChatGPT-Account-ID", acct);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Classifier request failed: {}", e));
            return None;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        logx::warn(
            "WATCHDOG",
            &format!(
                "Classifier HTTP {}: {}",
                status.as_u16(),
                body.chars().take(200).collect::<String>()
            ),
        );
        return None;
    }

    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Classifier body read failed: {}", e));
            return None;
        }
    };

    parse_sse_verdict(&body, &tail)
}

/// Remote CPA backend variant of `should_auto_continue`: sends the classification request
/// through the configured remote CPA server so tokens never leave the backend.
pub async fn should_auto_continue_remote(
    remote: &RemoteCpaConfig,
    last_message: &str,
) -> Option<bool> {
    let trimmed = last_message.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (tail, payload) = build_classifier_payload(trimmed);
    let resp = match cpa_relay::remote_codex_responses_stream(remote, &payload, 25).await {
        Ok(r) => r,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Remote CPA classifier failed: {}", e));
            return None;
        }
    };
    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Remote CPA classifier body read failed: {}", e));
            return None;
        }
    };
    parse_sse_verdict(&body, &tail)
}

fn clamp_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

fn is_action_line(msg: &AgentChatMessage) -> bool {
    msg.role == "agent" && msg.text.starts_with("执行：")
}

/// Builds a clean transcript of ONLY AI text replies and human user instructions (STRICTLY
/// excluding concrete `执行：...` mouse/keyboard operations and `recording` notices), taking
/// up to the most recent 300 turns (rolling forward from the latest reset summary if present,
/// while preserving the original first `user` instruction).
pub fn build_summary_input_transcript(messages: &[AgentChatMessage]) -> String {
    let mut first_user_idx: Option<usize> = None;
    let mut last_prior_summary_idx: Option<usize> = None;
    let mut dialog_indices: Vec<usize> = Vec::new();

    for (idx, m) in messages.iter().enumerate() {
        let txt = m.text.trim();
        if txt.is_empty() {
            continue;
        }
        match m.role.as_str() {
            "user" => {
                if first_user_idx.is_none() {
                    first_user_idx = Some(idx);
                } else {
                    dialog_indices.push(idx);
                }
            }
            "agent" => {
                // Strictly exclude concrete action records (`执行：...`); keep only AI text replies.
                if !is_action_line(m) {
                    dialog_indices.push(idx);
                }
            }
            "system" => {
                if txt.starts_with(SUMMARY_NOTICE_PREFIX) {
                    last_prior_summary_idx = Some(idx);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    if let Some(i) = first_user_idx {
        out.push(format!(
            "【原始任务指令】\n{}",
            clamp_chars(&messages[i].text, 1800)
        ));
    }
    if let Some(i) = last_prior_summary_idx {
        let prev = messages[i]
            .text
            .trim()
            .strip_prefix(SUMMARY_NOTICE_PREFIX)
            .unwrap_or(&messages[i].text);
        out.push(format!("【上一次自动重置总结】\n{}", clamp_chars(prev, 600)));
    }

    // Roll forward from the previous reset summary if present; take up to the most recent 300
    // AI text replies and user instructions (excluding all concrete operations).
    let after_idx = last_prior_summary_idx.map(|i| i + 1).unwrap_or(0);
    let recent_dialog: Vec<usize> = dialog_indices
        .into_iter()
        .filter(|&i| i >= after_idx)
        .rev()
        .take(SUMMARY_MAX_RECENT_TURNS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    if !recent_dialog.is_empty() {
        let mut lines = Vec::with_capacity(recent_dialog.len());
        let mut total_chars = 0usize;
        // Keep newest entries within a safe total character budget (~16k chars).
        for &idx in recent_dialog.iter().rev() {
            let m = &messages[idx];
            let speaker = if m.role == "user" { "User" } else { "Agent" };
            let line = format!("{}: {}", speaker, clamp_chars(&m.text, 280));
            let lc = line.chars().count() + 1;
            if total_chars + lc > 16_000 && !lines.is_empty() {
                break;
            }
            total_chars += lc;
            lines.push(line);
        }
        lines.reverse();
        out.push(format!("【最近对话（仅用户指令与 AI 文字回复）】\n{}", lines.join("\n")));
    }

    out.join("\n\n")
}

/// Deterministic, noise-free fallback resume prompt if `gpt-6.3-astra` summarization fails.
pub fn build_fallback_resume_prompt(
    prior_messages: &[AgentChatMessage],
    latest_user_text: &str,
) -> String {
    let mut parts = Vec::new();
    if let Some(first_user) = prior_messages.iter().find(|m| m.role == "user") {
        parts.push(format!("【原始目标】\n{}", clamp_chars(&first_user.text, 700)));
    }
    let extra_user_msgs: Vec<&AgentChatMessage> = prior_messages
        .iter()
        .filter(|m| m.role == "user")
        .skip(1)
        .collect();
    let extra_users: Vec<String> = extra_user_msgs
        .into_iter()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|m| format!("- {}", clamp_chars(&m.text, 160)))
        .collect();
    if !extra_users.is_empty() {
        parts.push(format!("【用户补充要求】\n{}", extra_users.join("\n")));
    }
    let notes: Vec<String> = prior_messages
        .iter()
        .filter(|m| m.role == "agent" && !is_action_line(m) && !m.text.trim().is_empty())
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|m| format!("- {}", clamp_chars(&m.text, 160)))
        .collect();
    if !notes.is_empty() {
        parts.push(format!("【最近进展】\n{}", notes.join("\n")));
    }
    let latest = latest_user_text.trim();
    if parts.is_empty() {
        return if latest.is_empty() {
            "请继续完成当前任务。".to_string()
        } else {
            latest.to_string()
        };
    }
    let tail_instr = if latest.is_empty() {
        "请基于以上前文继续完成当前任务。".to_string()
    } else {
        format!("用户最新指令：{}", latest)
    };
    format!(
        "请基于以下前文上下文继续当前任务：\n\n{}\n\n{}",
        parts.join("\n\n"),
        tail_instr
    )
}

fn build_summary_payload(transcript: &str) -> serde_json::Value {
    json!({
        "model": SUMMARY_MODEL,
        "reasoning": { "effort": SUMMARY_REASONING_EFFORT },
        "store": false,
        "stream": true,
        "instructions": SUMMARY_SYSTEM_PROMPT,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("以下是需要交接压缩的历史对话记录：\n\n{}", transcript),
            }],
        }],
    })
}

fn parse_sse_text(body: &str) -> Result<String, String> {
    let mut output = String::new();
    for line in body.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        match ev.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                    output.push_str(d);
                }
            }
            "response.incomplete" | "response.failed" | "error" => {
                let em = ev
                    .pointer("/response/error/message")
                    .or_else(|| ev.pointer("/error/message"))
                    .or_else(|| ev.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("summary model stream error");
                return Err(em.to_string());
            }
            _ => {}
        }
    }
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Err("summary model returned empty text".to_string());
    }
    Ok(clamp_chars(trimmed, SUMMARY_MAX_OUTPUT_CHARS))
}

/// Returns the previous reset summary directly when neither the user nor Skydive sent any new
/// spoken/text dialogue after that summary (e.g., 300 pure `执行：...` mouse/keyboard operations),
/// avoiding wasted GPT tokens and latency.
pub fn reusable_previous_summary(messages: &[AgentChatMessage]) -> Option<String> {
    let (last_idx, prev_summary) = messages.iter().enumerate().rev().find_map(|(idx, m)| {
        if m.role != "system" {
            return None;
        }
        let body = m.text.trim().strip_prefix(SUMMARY_NOTICE_PREFIX)?.trim();
        if body.is_empty() {
            return None;
        }
        Some((idx, body.to_string()))
    })?;

    let has_new_dialogue = messages[last_idx + 1..].iter().any(|m| {
        let txt = m.text.trim();
        if txt.is_empty() {
            return false;
        }
        match m.role.as_str() {
            "user" => true,
            "agent" => !is_action_line(m),
            _ => false,
        }
    });

    if has_new_dialogue {
        None
    } else {
        Some(prev_summary)
    }
}

/// Summarizes prior conversation history using `gpt-6.3-astra` (`reasoning.effort = "low"`)
/// via the local account pool or configured remote CPA backend.
pub async fn summarize_history_with_pool(
    shared: &Arc<SharedAppState>,
    prior_messages: &[AgentChatMessage],
) -> Result<String, String> {
    if let Some(reused) = reusable_previous_summary(prior_messages) {
        logx::info(
            "SUMMARY",
            &format!(
                "No new user/AI dialogue since last summary; reusing previous summary ({} chars, 0 API calls)",
                reused.chars().count()
            ),
        );
        return Ok(reused);
    }
    let transcript = build_summary_input_transcript(prior_messages);
    if transcript.trim().is_empty() {
        return Err("No prior messages to summarize".to_string());
    }
    let t0 = Instant::now();
    let payload = build_summary_payload(&transcript);
    let remote = shared.store.lock().unwrap().settings().remote_cpa_config();
    let resp = if let Some(cfg) = remote {
        cpa_relay::remote_codex_responses_stream(&cfg, &payload, 35).await?
    } else {
        cpa_relay::server_codex_responses_with_pool(shared, &payload, 35)
            .await
            .map_err(|(_, msg)| format!("{} summary error: {}", SUMMARY_MODEL, msg))?
            .0
    };
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading summary SSE body: {}", e))?;
    let summary = parse_sse_text(&body)?;
    logx::info(
        "SUMMARY",
        &format!(
            "Summarized {} prior msgs via {} ({}) -> {} chars in {} ms",
            prior_messages.len(),
            SUMMARY_MODEL,
            SUMMARY_REASONING_EFFORT,
            summary.chars().count(),
            t0.elapsed().as_millis()
        ),
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_answer() {
        // The classifier must tolerate the exact SSE framing the backend emits.
        let body = "data: {\"type\":\"response.created\"}\n\n\
                    data: {\"type\":\"response.output_text.delta\",\"delta\":\"YE\"}\n\n\
                    data: {\"type\":\"response.output_text.delta\",\"delta\":\"S\"}\n\n\
                    data: [DONE]\n\n";
        let mut answer = String::new();
        for line in body.lines() {
            let line = line.trim();
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            if ev.get("type").and_then(|t| t.as_str()) == Some("response.output_text.delta") {
                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                    answer.push_str(d);
                }
            }
        }
        assert_eq!(answer.trim().to_ascii_uppercase(), "YES");
    }

    #[test]
    fn empty_message_is_not_classified() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let auth = CodexAuth {
            access_token: "x".to_string(),
            account_id: None,
            plan_type: None,
            exp_unix: None,
            email: None,
        };
        // Must short-circuit before any network access.
        let got = rt.block_on(should_auto_continue(&auth, "   ", None));
        assert_eq!(got, None);
    }

    #[test]
    fn classifier_uses_cheapest_model() {
        assert_eq!(CLASSIFIER_MODEL, "gpt-5.6-luna");
        assert!(SYSTEM_PROMPT.contains("YES"));
    }

    #[test]
    fn summary_payload_uses_gpt63a_low_and_filters_action_spam() {
        let mut msgs = vec![
            AgentChatMessage {
                id: 1,
                role: "user".to_string(),
                text: "帮我获取星琼，优先打货币战争".to_string(),
                session_id: None,
                conversation_id: "c1".to_string(),
                timestamp_ms: 1,
            },
            AgentChatMessage {
                id: 2,
                role: "agent".to_string(),
                text: "已进入活动主界面".to_string(),
                session_id: None,
                conversation_id: "c1".to_string(),
                timestamp_ms: 2,
            },
        ];
        for i in 0..80 {
            msgs.push(AgentChatMessage {
                id: 3 + i,
                role: "agent".to_string(),
                text: format!("执行：click(leftx1@100,{i})"),
                session_id: None,
                conversation_id: "c1".to_string(),
                timestamp_ms: (3 + i) as u128,
            });
        }
        let transcript = build_summary_input_transcript(&msgs);
        assert!(transcript.contains("帮我获取星琼，优先打货币战争"));
        assert!(transcript.contains("已进入活动主界面"));
        // Concrete mouse/keyboard operations (`执行：...`) must be strictly excluded from summary input.
        assert!(!transcript.contains("click(leftx1@100,0)"));
        assert!(!transcript.contains("click(leftx1@100,79)"));
        assert!(!transcript.contains("执行："));

        let payload = build_summary_payload(&transcript);
        assert_eq!(payload["model"], "gpt-6.3-astra");
        assert_eq!(payload["reasoning"]["effort"], "low");
        assert_eq!(payload["stream"], true);

        let fallback = build_fallback_resume_prompt(&msgs, "继续");
        assert!(fallback.contains("帮我获取星琼，优先打货币战争"));
        assert!(fallback.contains("已进入活动主界面"));
        assert!(!fallback.contains("执行：click"));
    }

    #[test]
    fn reuses_previous_summary_when_no_new_dialogue_occurred() {
        let prev = "继续自动游玩《绝区零》，推进战斗并领取奖励。";
        let mut msgs = vec![
            AgentChatMessage {
                id: 1,
                role: "user".to_string(),
                text: "帮我自动打绝区零".to_string(),
                session_id: None,
                conversation_id: "c1".to_string(),
                timestamp_ms: 1,
            },
            AgentChatMessage {
                id: 2,
                role: "system".to_string(),
                text: format!("{}{}", SUMMARY_NOTICE_PREFIX, prev),
                session_id: None,
                conversation_id: "c1".to_string(),
                timestamp_ms: 2,
            },
        ];
        // No prior summary case
        assert_eq!(reusable_previous_summary(&msgs[..1]), None);

        // 300 concrete actions + auto-continue nudges, zero user/AI text -> reuse directly!
        for i in 0..300 {
            msgs.push(AgentChatMessage {
                id: 3 + i,
                role: "agent".to_string(),
                text: format!("执行：click(leftx1@640,{i})"),
                session_id: None,
                conversation_id: "c1".to_string(),
                timestamp_ms: (3 + i) as u128,
            });
        }
        msgs.push(AgentChatMessage {
            id: 400,
            role: "auto".to_string(),
            text: "继续（自动继续 #1 · 静默闲置 15 秒自动唤醒）".to_string(),
            session_id: None,
            conversation_id: "c1".to_string(),
            timestamp_ms: 400,
        });
        assert_eq!(reusable_previous_summary(&msgs).as_deref(), Some(prev));

        // Once Skydive speaks text -> must re-summarize!
        let mut with_ai = msgs.clone();
        with_ai.push(AgentChatMessage {
            id: 401,
            role: "agent".to_string(),
            text: "本关已通关，准备进入下一章".to_string(),
            session_id: None,
            conversation_id: "c1".to_string(),
            timestamp_ms: 401,
        });
        assert_eq!(reusable_previous_summary(&with_ai), None);

        // Once user speaks -> must re-summarize!
        let mut with_user = msgs;
        with_user.push(AgentChatMessage {
            id: 402,
            role: "user".to_string(),
            text: "改去打空洞零".to_string(),
            session_id: None,
            conversation_id: "c1".to_string(),
            timestamp_ms: 402,
        });
        assert_eq!(reusable_previous_summary(&with_user), None);
    }

    #[test]
    fn parse_sse_text_clamps_length() {
        let body = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"1. 目标：刷星琼\\n2. 下一步：点开始\"}\n\ndata: [DONE]\n\n";
        let got = parse_sse_text(body).expect("parse_sse_text");
        assert!(got.contains("刷星琼"));
        assert!(got.chars().count() <= SUMMARY_MAX_OUTPUT_CHARS);
    }
}
